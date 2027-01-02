mod schema;
mod vision;
use crate::core::Failure;
use schema::{RETAIN, SCHEMA, spec};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, RwLock},
    time::Duration,
};

const INTERVAL_KEYS: [&str; 2] = [
    "YOUNG_ROUTER_RELAY_NEGATIVE_BALANCE_REFRESH_INTERVAL_MINUTES",
    "YOUNG_ROUTER_RELAY_SIGNED_IN_BALANCE_REFRESH_INTERVAL_MINUTES",
];
const REQUEST: &str = "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS";
const STREAM: &str = "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS";
const AUTO_STREAM_NON_STREAMING: &str = "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING";
pub(crate) const HEAVY_START: &str = "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS";
pub(crate) const HEAVY_BYTES: &str = "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES";
const HEAVY_BYTES_DEFAULT: f64 = 1024.0 * 1024.0;
pub(crate) const COMPACTION_START: &str = "YOUNG_ROUTER_CODEX_COMPACTION_START_TIMEOUT_SECONDS";
pub(crate) const STALL: &str = "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS";
pub(crate) const KEEPALIVE: &str = "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS";
pub(crate) const AUDIO_INPUT_UNSUPPORTED_MINUTES: &str =
    "YOUNG_ROUTER_AUDIO_INPUT_UNSUPPORTED_MINUTES";
pub(crate) const MASTER_KEY: &str = "YOUNG_ROUTER_MASTER_KEY";
pub(crate) const WEB_PASSWORD: &str = "YOUNG_ROUTER_WEB_PASSWORD";
pub(crate) const VISION_CONFIG: &str = "YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON";
const SEARCH: &str = "YOUNG_ROUTER_ALPHA_SEARCH_UNSUPPORTED_TTL_SECONDS";
const CONCURRENCY: &str = crate::concurrency::SETTING;
const INVALID: Failure = ("invalid_config", "Runtime settings are invalid");
const IO: Failure = ("persistence_error", "Cannot read or save runtime settings");
const CONFLICT: Failure = (
    "revision_conflict",
    "Runtime settings changed; reload before editing",
);
const LIMIT: usize = 16 * 1024 * 1024;
type Values = BTreeMap<&'static str, String>;
static DEFAULTS: LazyLock<Values> = LazyLock::new(|| {
    let mut values = SCHEMA
        .iter()
        .map(|s| (s.key.as_str(), s.default.clone()))
        .collect();
    vision::project(&mut values, &Values::new(), None, None).unwrap();
    values
});
pub struct Runtime {
    path: PathBuf,
    values: RwLock<Values>,
    heavy_replay_threshold: RwLock<f64>,
    pub notify: tokio::sync::Notify,
}
#[derive(Clone)]
pub struct Draft {
    baseline: String,
    values: Values,
    original: Values,
    vision_base: String,
}
fn read(path: &Path) -> Result<String, Failure> {
    match fs::read_to_string(path) {
        Ok(s) if s.len() <= LIMIT => Ok(s),
        Ok(_) => Err(INVALID),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(_) => Err(IO),
    }
}
fn setting_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.starts_with('#') || line.is_empty() {
        return None;
    }
    let (key, value) = line
        .strip_prefix("export ")
        .unwrap_or(line)
        .split_once('=')?;
    Some((key.trim(), value.trim()))
}
fn explicit_setting(raw: &str, key: &str) -> bool {
    raw.lines()
        .filter_map(setting_line)
        .any(|(candidate, _)| candidate == key && spec(candidate).is_ok())
}
pub(crate) fn parse_heavy_replay_threshold(raw: &str) -> f64 {
    let value = raw.trim();
    if value.is_empty() {
        return HEAVY_BYTES_DEFAULT;
    }
    value.parse::<f64>().unwrap_or(HEAVY_BYTES_DEFAULT)
}
fn effective_heavy_replay_threshold(raw: &str, values: &Values) -> f64 {
    if explicit_setting(raw, HEAVY_BYTES) {
        return values
            .get(HEAVY_BYTES)
            .map_or(HEAVY_BYTES_DEFAULT, |value| {
                parse_heavy_replay_threshold(value)
            });
    }
    environment(HEAVY_BYTES)
        .as_deref()
        .map_or(HEAVY_BYTES_DEFAULT, parse_heavy_replay_threshold)
}
fn retains_raw_heavy_environment(
    baseline: &str,
    current: &str,
    original: &str,
    raw_environment: Option<&str>,
) -> bool {
    current == original
        && !explicit_setting(baseline, HEAVY_BYTES)
        && raw_environment.is_some_and(|raw| {
            spec(HEAVY_BYTES).is_ok_and(|setting| setting.normalize(raw).is_err())
        })
}
fn environment(key: &str) -> Option<String> {
    // Never copy web credentials or provider JSON from process environment to disk.
    match key {
        STREAM => std::env::var(STREAM)
            .or_else(|_| std::env::var("YOUNG_ROUTER_FIRST_FRAME_TIMEOUT_SECONDS"))
            .ok(),
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_VISIBLE_PICTURES"
        | "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_VISIBLE_TOKENS" => {
            spec(key).ok()?.normalize(&std::env::var(key).ok()?).ok()
        }
        "YOUNG_ROUTER_CODEX_DESCENDANT_CLEANUP" => {
            let raw = std::env::var(key).ok()?;
            if raw.trim().eq_ignore_ascii_case("disabled") {
                return Some("0".into());
            }
            spec(key).ok()?.normalize(&raw).ok()
        }
        "YOUNG_ROUTER_ROUTE_TRACE_PREVIEW_CHARS"
        | "YOUNG_ROUTER_ALTERNATING_TOOL_LOOP_HINT_ENABLED"
        | "YOUNG_ROUTER_MODEL_PROBE_TIMEOUT_SECONDS"
        | "YOUNG_ROUTER_CONTEXT_PROBE_TIMEOUT_SECONDS"
        | "YOUNG_ROUTER_DEGRADATION_PROBE_TIMEOUT_SECONDS"
        | "YOUNG_ROUTER_LFD_TIMEOUT_SECONDS"
        | "YOUNG_ROUTER_SPEED_TEST_WINDOW_SECONDS"
        | "YOUNG_ROUTER_CODEX_COMPACTION_CAPABILITY_TTL_SECONDS"
        | "YOUNG_ROUTER_IMAGE_TOOL_UNSUPPORTED_TTL_SECONDS"
        | "YOUNG_ROUTER_WEB_SEARCH_UNSUPPORTED_TTL_SECONDS"
        | "YOUNG_ROUTER_REASONING_COMPAT_TTL_SECONDS"
        | "YOUNG_ROUTER_STREAM_CONTINUATION_MAX_ROUNDS"
        | "YOUNG_ROUTER_STREAM_CONTINUATION_ENABLED" => {
            let raw = std::env::var(key).ok()?;
            spec(key).ok()?.environment_value(&raw)
        }
        "LITELLM_USE_SYSTEM_PROXIES"
        | "YOUNG_ROUTER_RELAY_SESSION_LIMIT_BACKOFF_SECONDS"
        | "YOUNG_ROUTER_RELAY_LOGIN_BACKOFF_SECONDS"
        | "YOUNG_ROUTER_RELAY_SESSION_RECHECK_SECONDS"
        | "YOUNG_ROUTER_RECOVERY_POLICY_STREAM_IDLE_TIMEOUT"
        | REQUEST
        | SEARCH
        | CONCURRENCY
        | HEAVY_START
        | HEAVY_BYTES
        | COMPACTION_START
        | STALL
        | KEEPALIVE
        | AUTO_STREAM_NON_STREAMING
        | "YOUNG_ROUTER_WEBSOCKET_MAX_FRAME_BYTES"
        | "YOUNG_ROUTER_PROTOCOL_FALLBACK_TTL_SECONDS"
        | "YOUNG_ROUTER_CACHE_AWARE_ROUTING"
        | "YOUNG_ROUTER_CACHE_ANOMALY_GUARD_ENABLED"
        | "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY"
        | "YOUNG_ROUTER_STREAM_HEDGE_ENABLED"
        | "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS"
        | "YOUNG_ROUTER_RECOVERY_MAX_SECONDS"
        | "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS"
        | "YOUNG_ROUTER_SAME_DEPLOYMENT_RETRIES"
        | "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES"
        | "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS"
        | "YOUNG_ROUTER_HEAD_HEDGE_ABANDONED_FAILURES" => std::env::var(key).ok(),
        k if INTERVAL_KEYS.contains(&k) => std::env::var(k).ok(),
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH" => std::env::var(key).ok(),
        _ => None,
    }
}
fn parse_with_environment(
    raw: &str,
    strict: bool,
    include_environment: bool,
) -> Result<Values, Failure> {
    if raw.len() > LIMIT {
        return Err(INVALID);
    }
    let mut updates = Values::new();
    for line in raw.lines() {
        let Some((key, value)) = setting_line(line) else {
            if !line.trim().is_empty() && !line.trim().starts_with('#') {
                return Err(INVALID);
            }
            continue;
        };
        let Ok(entry) = spec(key) else {
            if strict {
                return Err(INVALID);
            }
            continue;
        };
        let text = if entry.kind != "string" && entry.kind != "json" {
            value.trim_matches(['\'', '"'])
        } else {
            value
        };
        if updates.insert(&entry.key, entry.decode(text)?).is_some() {
            return Err(INVALID);
        }
    }
    let mut values = DEFAULTS.clone();
    if !strict && include_environment {
        for entry in SCHEMA.iter() {
            let key = entry.key.as_str();
            if !updates.contains_key(key)
                && let Some(value) = environment(key)
            {
                if key == HEAVY_BYTES {
                    // The proxy reads this one from its environment as a
                    // floating-point byte budget, while the settings editor
                    // accepts only integral values.  Keep a non-integral
                    // process override for the stream budget without making
                    // it a file setting or failing startup.
                    if let Ok(normalized) = entry.normalize(&value) {
                        values.insert(key, normalized);
                    }
                } else {
                    values.insert(key, entry.normalize(&value)?);
                }
            }
        }
    }
    values.extend(updates.clone());
    vision::project(&mut values, &updates, None, None)?;
    Ok(values)
}

fn parse(raw: &str, strict: bool) -> Result<Values, Failure> {
    parse_with_environment(raw, strict, !strict)
}
impl Runtime {
    pub(crate) fn web_password(&self) -> String {
        std::env::var(WEB_PASSWORD)
            .unwrap_or_else(|_| self.get(WEB_PASSWORD).unwrap_or_default().trim().to_owned())
    }

    pub(crate) fn ensure_web_password(&self) -> Result<(), Failure> {
        if self.web_password().is_empty() && std::env::var_os(WEB_PASSWORD).is_none() {
            let mut draft = self.draft()?;
            draft.stage_secret(WEB_PASSWORD, &crate::config::token())?;
            self.apply(&draft)?;
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn open(root: &Path) -> Result<Self, Failure> {
        let path = std::env::var_os("YOUNG_ROUTER_RUNTIME_SETTINGS_FILE")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("runtime-settings.env"));
        let raw = read(&path)?;
        let values = parse(&raw, false)?;
        let heavy_replay_threshold = effective_heavy_replay_threshold(&raw, &values);
        sync_concurrency(&values);
        Ok(Self {
            path,
            values: RwLock::new(values),
            heavy_replay_threshold: RwLock::new(heavy_replay_threshold),
            notify: Default::default(),
        })
    }
    pub fn get(&self, key: &str) -> Option<String> {
        self.values.read().unwrap().get(key).cloned()
    }
    /// Read a setting only when it was explicitly provided by the runtime
    /// file or the process environment.  Several original recovery branches
    /// share one environment variable while choosing different defaults when
    /// it is unset; the schema default alone must not turn those branches
    /// into the variable's general default.
    pub(crate) fn explicit_get(&self, key: &str) -> Option<String> {
        let raw = read(&self.path).ok().unwrap_or_default();
        if explicit_setting(&raw, key) {
            return parse(&raw, false)
                .ok()
                .and_then(|values| values.get(key).cloned());
        }
        std::env::var(key).ok()
    }
    pub(crate) fn heavy_replay_threshold(&self) -> f64 {
        *self.heavy_replay_threshold.read().unwrap()
    }
    /// Read one setting from the current on-disk document.
    ///
    /// Cross-domain writers use this when the settings file is authoritative:
    /// an operator can change it between IPC frames, and the cached snapshot
    /// must not postpone the Codex document reconciliation until a reload.
    pub(crate) fn fresh_value(&self, key: &str) -> Option<String> {
        let raw = read(&self.path).ok()?;
        let values = parse(&raw, false).ok()?;
        values.get(key).map(|value| value.to_string())
    }
    /// Read the audio-refusal memory window with the original's source
    /// precedence: the settings file when it exists, otherwise the process
    /// environment. The file is read for each decision so external edits take
    /// effect immediately, matching the Python proxy's per-request loader.
    pub(crate) fn audio_input_unsupported_minutes(&self) -> u64 {
        let raw = if self.path.is_file() {
            read(&self.path).ok().and_then(|raw| {
                parse_with_environment(&raw, false, false)
                    .ok()
                    .and_then(|values| values.get(AUDIO_INPUT_UNSUPPORTED_MINUTES).cloned())
            })
        } else {
            std::env::var(AUDIO_INPUT_UNSUPPORTED_MINUTES).ok()
        };
        raw.and_then(|value| {
            spec(AUDIO_INPUT_UNSUPPORTED_MINUTES)
                .ok()?
                .normalize(&value)
                .ok()?
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(10)
    }
    pub(crate) fn directory(&self) -> &Path {
        self.path.parent().unwrap_or_else(|| Path::new("."))
    }
    pub(crate) fn count(&self, key: &str) -> usize {
        self.get(key).unwrap().parse().unwrap()
    }
    pub(crate) fn trace_preview_limit(&self) -> usize {
        self.count("YOUNG_ROUTER_ROUTE_TRACE_PREVIEW_CHARS")
    }
    pub(crate) fn seconds(&self, key: &str) -> f64 {
        self.get(key).unwrap().parse().unwrap()
    }
    pub fn interval(&self, index: usize) -> Duration {
        Duration::from_secs_f64(self.seconds(INTERVAL_KEYS[index]) * 60.)
    }
    pub(crate) fn timeout(&self, key: &str) -> Option<Duration> {
        let seconds = self.seconds(key);
        (seconds > 0.).then(|| Duration::from_secs_f64(seconds))
    }
    pub fn request_timeout(&self) -> Option<Duration> {
        self.timeout(REQUEST)
    }
    pub fn stream_start_timeout(&self) -> Option<Duration> {
        self.timeout(STREAM)
    }
    pub(crate) fn auto_stream_non_streaming(&self) -> bool {
        self.values.read().unwrap()[AUTO_STREAM_NON_STREAMING] == "1"
    }
    pub fn search_unsupported_ttl(&self) -> Duration {
        Duration::from_secs_f64(self.seconds(SEARCH))
    }
    pub fn draft(&self) -> Result<Draft, Failure> {
        let baseline = read(&self.path)?;
        let values = parse(&baseline, false)?;
        Ok(Draft {
            baseline,
            vision_base: values[vision::CONFIG].clone(),
            original: values.clone(),
            values,
        })
    }
    pub fn reload(&self) -> Result<(), Failure> {
        let raw = read(&self.path)?;
        let values = parse(&raw, false)?;
        let heavy_replay_threshold = effective_heavy_replay_threshold(&raw, &values);
        sync_concurrency(&values);
        *self.values.write().unwrap() = values;
        *self.heavy_replay_threshold.write().unwrap() = heavy_replay_threshold;
        self.notify.notify_one();
        Ok(())
    }
    pub fn apply(&self, draft: &Draft) -> Result<(), Failure> {
        if read(&self.path)? != draft.baseline {
            return Err(CONFLICT);
        }
        let mut lines: Vec<_> = draft
            .baseline
            .lines()
            .filter(|line| !setting_line(line).is_some_and(|(key, _)| spec(key).is_ok()))
            .map(str::to_owned)
            .collect();
        for entry in SCHEMA.iter() {
            let key = entry.key.as_str();
            let value = &draft.values[key];
            let retained_raw_environment = key == HEAVY_BYTES
                && retains_raw_heavy_environment(
                    &draft.baseline,
                    &draft.values[key],
                    &draft.original[key],
                    environment(key).as_deref(),
                );
            if vision::is_quick(key)
                || (value == &entry.default && environment(key).is_none())
                || retained_raw_environment
            {
                continue;
            }
            lines.push(format!("{key}={}", entry.encode(value)));
        }
        let text = lines.join("\n") + "\n";
        if text.len() > LIMIT {
            return Err(INVALID);
        }
        crate::config::save(&self.path, &text).map_err(|_| IO)?;
        sync_concurrency(&draft.values);
        let heavy_replay_threshold = effective_heavy_replay_threshold(&text, &draft.values);
        *self.values.write().unwrap() = draft.values.clone();
        *self.heavy_replay_threshold.write().unwrap() = heavy_replay_threshold;
        self.notify.notify_one();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_defaults_pass_setting_validation() {
        for entry in SCHEMA.iter() {
            assert!(entry.normalize(&entry.default).is_ok(), "{}", entry.key);
        }
    }

    #[test]
    fn heavy_replay_threshold_environment_parsing_matches_the_original() {
        assert_eq!(parse_heavy_replay_threshold(""), 1_048_576.0);
        assert_eq!(parse_heavy_replay_threshold("   "), 1_048_576.0);
        assert_eq!(parse_heavy_replay_threshold("not-a-number"), 1_048_576.0);
        assert_eq!(parse_heavy_replay_threshold(" 128.5 "), 128.5);
        assert_eq!(parse_heavy_replay_threshold("1e3"), 1000.0);
        assert_eq!(parse_heavy_replay_threshold("0"), 0.0);
        assert_eq!(parse_heavy_replay_threshold("-1"), -1.0);
        assert!(parse_heavy_replay_threshold("NaN").is_nan());
        assert!(parse_heavy_replay_threshold("inf").is_infinite());
    }

    #[test]
    fn persisted_heavy_replay_threshold_remains_strictly_integral() {
        assert!(parse(&format!("{HEAVY_BYTES}=128.5\n"), true).is_err());
        assert!(parse(&format!("{HEAVY_BYTES}=not-a-number\n"), true).is_err());
        assert_eq!(
            parse(&format!("{HEAVY_BYTES}=128\n"), true).unwrap()[HEAVY_BYTES],
            "128"
        );
    }

    #[test]
    fn unchanged_raw_environment_threshold_is_not_persisted_as_a_file_setting() {
        let default = "1048576";
        assert!(retains_raw_heavy_environment(
            "",
            default,
            default,
            Some("128.5")
        ));
        assert!(retains_raw_heavy_environment(
            "",
            default,
            default,
            Some("not-a-number")
        ));
        assert!(!retains_raw_heavy_environment(
            "",
            default,
            default,
            Some("128")
        ));
        assert!(!retains_raw_heavy_environment(
            "",
            "256",
            default,
            Some("128.5")
        ));
        assert!(!retains_raw_heavy_environment(
            &format!("{HEAVY_BYTES}=1048576\n"),
            default,
            default,
            Some("128.5")
        ));
    }

    #[test]
    fn audio_refusal_memory_reads_current_runtime_file_without_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime-settings.env");
        let runtime = Runtime::open(dir.path()).unwrap();
        fs::write(&path, format!("{AUDIO_INPUT_UNSUPPORTED_MINUTES}=2\n")).unwrap();
        assert_eq!(runtime.audio_input_unsupported_minutes(), 2);
        fs::write(&path, format!("{AUDIO_INPUT_UNSUPPORTED_MINUTES}=0\n")).unwrap();
        assert_eq!(runtime.audio_input_unsupported_minutes(), 0);
    }
}

fn sync_concurrency(values: &Values) {
    if let Some(limit) = values
        .get(CONCURRENCY)
        .and_then(|value| value.parse::<usize>().ok())
    {
        crate::concurrency::set_default_limit(limit);
    }
}
impl Draft {
    pub(crate) fn rebase_external(&mut self, path: &Path) -> Result<(), Failure> {
        let raw = read(path)?;
        let values = parse(&raw, false)?;
        self.vision_base = values[vision::CONFIG].clone();
        self.original = values;
        self.baseline = raw;
        Ok(())
    }
    pub fn dirty(&self) -> bool {
        self.values != self.original
    }
    pub(crate) fn secret_present(&self, target: &str) -> Result<bool, Failure> {
        let entry = spec(target)?;
        if !entry.secret {
            return Err(INVALID);
        }
        Ok(self.values[entry.key.as_str()] != entry.default)
    }
    pub(crate) fn secret_value(&self, target: &str) -> Result<String, Failure> {
        let entry = spec(target)?;
        if !entry.secret {
            return Err(INVALID);
        }
        Ok(self.values[entry.key.as_str()].clone())
    }
    pub(crate) fn stage_secret(&mut self, target: &str, value: &str) -> Result<(), Failure> {
        let entry = spec(target)?;
        if !entry.secret || value.contains('\0') {
            return Err(INVALID);
        }
        let normalized = entry.normalize(value)?;
        self.patch(&json!({
            "type": "set_setting",
            "payload": {"key": target, "value": normalized},
        }))
    }
    pub fn changed(&self, runtime: &Runtime) -> Result<bool, Failure> {
        Ok(read(&runtime.path)? != self.baseline)
    }
    fn replace(&mut self, values: Values) {
        self.vision_base = values[vision::CONFIG].clone();
        self.values = values;
    }
    pub fn patch(&mut self, action: &Value) -> Result<(), Failure> {
        let payload = action.get("payload").unwrap_or(action);
        let name = action
            .get("type")
            .or_else(|| action.get("name"))
            .and_then(Value::as_str)
            .ok_or(INVALID)?;
        let name = name
            .trim()
            .replace(['-', '.', '/'], "_")
            .to_ascii_lowercase();
        let mut updates = Values::new();
        let mut clear = None;
        match name.as_str() {
            "set" | "patch" | "replace" => {
                for (key, value) in payload
                    .get("values")
                    .unwrap_or(payload)
                    .as_object()
                    .ok_or(INVALID)?
                {
                    let entry = spec(key)?;
                    let text = value.as_str().ok_or(INVALID)?;
                    if text == RETAIN && entry.secret {
                        continue;
                    }
                    updates.insert(&entry.key, entry.normalize(text)?);
                }
            }
            "set_setting" | "setsetting" => {
                let entry = spec(payload["key"].as_str().ok_or(INVALID)?)?;
                let value = match &payload["value"] {
                    Value::String(s) if s == RETAIN && entry.secret => return Ok(()),
                    Value::String(s) => s.clone(),
                    Value::Bool(b) if entry.kind == "bool" => b.to_string(),
                    Value::Number(n) => n.to_string(),
                    _ => return Err(INVALID),
                };
                updates.insert(&entry.key, entry.normalize(&value)?);
            }
            "clear_setting" | "clearsetting" => {
                let entry = spec(payload["key"].as_str().ok_or(INVALID)?)?;
                clear = Some(entry.key.as_str());
                updates.insert(&entry.key, entry.default.clone());
            }
            "set_raw" | "setraw" => {
                let raw = payload
                    .get("raw_text")
                    .or_else(|| payload.get("text"))
                    .or_else(|| payload.get("settings_text"))
                    .and_then(Value::as_str)
                    .ok_or(INVALID)?;
                self.replace(parse(raw, true)?);
                return Ok(());
            }
            "restore_defaults" | "defaults" => {
                self.replace(DEFAULTS.clone());
                return Ok(());
            }
            "reset" | "cancel" | "reload" => {
                self.replace(self.original.clone());
                return Ok(());
            }
            _ => return Err(INVALID),
        }
        let mut values = self.values.clone();
        values.extend(updates.clone());
        let base = updates.get(vision::CONFIG).unwrap_or(&self.vision_base);
        vision::project(&mut values, &updates, Some(base), clear)?;
        self.vision_base = base.clone();
        self.values = values;
        Ok(())
    }
    pub fn export_values(&self) -> Value {
        Value::Object(
            SCHEMA
                .iter()
                .filter(|s| !s.secret)
                .map(|s| (s.key.clone(), self.values[s.key.as_str()].clone().into()))
                .collect(),
        )
    }
    pub fn snapshot(&self, revision: u64) -> Value {
        let mut values = serde_json::Map::new();
        let mut settings = Vec::with_capacity(SCHEMA.len());
        for entry in SCHEMA.iter() {
            let key = entry.key.as_str();
            let field = entry.field(&DEFAULTS[key], &self.values[key], &self.original[key]);
            values.insert(key.to_owned(), field["value"].clone());
            settings.push(field);
        }
        json!({"domain":"runtime","revision":revision,"settings":settings,"values":values,"raw_editor_available":false})
    }
}
