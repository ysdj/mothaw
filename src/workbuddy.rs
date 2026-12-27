//! Process-local bridge to the upstream WorkBuddy connector.
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const CN: &str = "workbuddy";
pub const GLOBAL: &str = "workbuddy-global";
pub const PROVIDERS: &[&str] = &[CN, GLOBAL];
pub const SERVICE_ACCOUNT_RECHECK_KEY: &str = "YOUNG_ROUTER_SERVICE_ACCOUNT_RECHECK_SECONDS";
const DEFAULT_SERVICE_ACCOUNT_RECHECK_SECONDS: f64 = 60.0;
const STATUS_TTL: Duration = Duration::from_secs(20);
const MODELS_TTL: Duration = Duration::from_secs(120);

type ObservationStore = BTreeMap<PathBuf, BTreeMap<String, Value>>;

fn observations() -> &'static Mutex<ObservationStore> {
    static OBSERVATIONS: OnceLock<Mutex<ObservationStore>> = OnceLock::new();
    OBSERVATIONS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn now_epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or_default()
}

fn string_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Bool(value)) => {
            if *value {
                "True".into()
            } else {
                "False".into()
            }
        }
        Some(value) => value.to_string(),
    }
}

fn observation_facts(record: Option<&Value>) -> Option<Value> {
    let record = record?.as_object()?;
    if record.is_empty() {
        return None;
    }
    Some(Value::Object(
        record
            .iter()
            .filter(|(key, _)| key.as_str() != "observed_at")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    ))
}

fn auth_kind(provider: &str) -> Option<&'static str> {
    match provider {
        CN => Some("workbuddy_login"),
        GLOBAL => Some("workbuddy_global_login"),
        _ => None,
    }
}

/// Record one live account answer in process memory.
///
/// Returns whether the facts a provider row draws changed.  Every live read
/// still restamps `observed_at`; only a new fact advances the shared revision.
pub(crate) fn remember_entry(config: &Path, provider: &str, entry: &Value) -> bool {
    let Some(kind) = auth_kind(provider) else {
        return false;
    };
    if !entry.is_object() {
        return false;
    }
    let state = string_value(entry.get("state"));
    if state.is_empty() {
        return false;
    }
    let mut store = observations()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let provider_records = store.entry(config.to_path_buf()).or_default();
    let previous = provider_records.get(provider).cloned();
    let stated_credits = entry.get("credits");
    let credits_are_stated = stated_credits.is_some_and(|credits| {
        credits.as_object().is_some_and(|credits| {
            credits.contains_key("total") || credits.get("unlimited") == Some(&Value::Bool(true))
        })
    });
    let credits = if credits_are_stated {
        stated_credits.cloned().unwrap_or_else(|| json!({}))
    } else {
        previous
            .as_ref()
            .and_then(|record| record.get("credits"))
            .filter(|credits| credits.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}))
    };
    let record = json!({
        "state": state,
        "nickname": string_value(entry.get("nickname")),
        "domain": string_value(entry.get("domain")),
        "signInSource": string_value(entry.get("signInSource")),
        "appProfile": string_value(entry.get("appProfile")),
        "credits": credits,
        "observed_at": now_epoch_seconds(),
    });
    let changed = observation_facts(previous.as_ref()) != observation_facts(Some(&record));
    provider_records.insert(provider.to_owned(), record);
    drop(store);
    let _ = crate::account_credits::observe_credits(
        config,
        provider,
        kind,
        &state,
        stated_credits,
        None,
    );
    changed
}

/// Record every account carried by one live status document.
pub(crate) fn remember_status(config: &Path, document: &Value) -> Vec<String> {
    let Some(providers) = document.get("providers").and_then(Value::as_object) else {
        return Vec::new();
    };
    providers
        .iter()
        .filter(|(provider, entry)| {
            PROVIDERS.contains(&provider.as_str())
                && entry.is_object()
                && remember_entry(config, provider, entry)
        })
        .map(|(provider, _)| provider.clone())
        .collect()
}

/// Record the account statement riding a live catalog answer.
pub(crate) fn remember_models(config: &Path, provider: &str, document: &Value) -> bool {
    document
        .get("status")
        .is_some_and(|status| remember_entry(config, provider, status))
}

pub(crate) fn observed(config: &Path, provider: &str) -> Option<Value> {
    observations()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(config)
        .and_then(|providers| providers.get(provider))
        .cloned()
}

pub(crate) fn observed_age_seconds(config: &Path, provider: &str) -> Option<f64> {
    let observed = observed(config, provider)?;
    let stamped = observed
        .get("observed_at")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())?;
    Some((now_epoch_seconds() - stamped).max(0.0))
}

pub(crate) fn projection_status(config: &Path, provider: &str) -> (&'static str, bool) {
    let observed = observed(config, provider);
    let state = observed
        .as_ref()
        .map(|record| string_value(record.get("state")))
        .unwrap_or_default();
    let normalized = state.trim().replace('-', "_");
    let status = match normalized.as_str() {
        "signed_in" => "signed_in",
        "signed_out" => "signed_out",
        "authorizing" => "authorizing",
        "expired" => "expired",
        "error" => "error",
        "unsupported" => "unsupported",
        _ if staged_available() => "signed_out",
        _ => "unsupported",
    };
    (status, state == "signed-in")
}

pub(crate) fn recheck_seconds(settings: &crate::runtime::Runtime) -> f64 {
    settings
        .fresh_value(SERVICE_ACCOUNT_RECHECK_KEY)
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(DEFAULT_SERVICE_ACCOUNT_RECHECK_SECONDS)
}

pub(crate) fn recent_status(
    config: &Path,
    provider: &str,
    settings: &crate::runtime::Runtime,
) -> Option<Value> {
    let window = recheck_seconds(settings);
    if window <= 0.0 {
        return None;
    }
    let observed = observed(config, provider)?;
    if string_value(observed.get("state")).is_empty() {
        return None;
    }
    let stamped = observed
        .get("observed_at")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())?;
    if now_epoch_seconds() - stamped >= window {
        return None;
    }
    Some(json!({
        "available": true,
        "providers": {provider: observed},
    }))
}

pub fn staged_available() -> bool {
    let bundle = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let stage = std::env::var_os("YOUNG_ROUTER_WORKBUDDY_DIR")
        .map(PathBuf::from)
        .or_else(|| bundle.as_deref().and_then(bundled_stage))
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("workbuddy/connect-workbuddy")
        });
    stage.join("package.json").is_file() && stage.join("lib/index.js").is_file()
}

fn catalog_entry_for_selector<'a>(
    entries: &[&'a serde_json::Map<String, Value>],
    selector: &str,
) -> Option<&'a serde_json::Map<String, Value>> {
    let id =
        |entry: &&serde_json::Map<String, Value>| string_value(entry.get("id")).trim().to_owned();
    if let Some(entry) = entries.iter().find(|entry| id(entry) == selector) {
        return Some(*entry);
    }
    let matches: Vec<_> = entries
        .iter()
        .filter(|entry| string_value(entry.get("publicName")).trim() == selector)
        .collect();
    if matches.len() == 1 {
        return Some(*matches[0]);
    }
    let label_and_id = selector.strip_suffix(')')?.rsplit_once(" (")?;
    let entry = entries
        .iter()
        .find(|entry| id(entry) == label_and_id.1.trim())?;
    (string_value(entry.get("publicName")).trim() == label_and_id.0.trim()).then_some(*entry)
}

/// Shape one account's live catalog as the rows a new provider imports.
pub(crate) fn imported_models(
    document: &Value,
    display: &str,
    selected: Option<&[String]>,
) -> Result<Vec<Value>, String> {
    let mut entries: Vec<_> = document
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|entry| !string_value(entry.get("id")).trim().is_empty())
        .collect();
    if let Some(selected) = selected {
        let mut wanted = std::collections::BTreeSet::new();
        for selector in selected {
            let entry = catalog_entry_for_selector(&entries, selector.trim())
                .ok_or_else(|| "The service catalog no longer lists a selected model".to_owned())?;
            wanted.insert(string_value(entry.get("id")).trim().to_owned());
        }
        entries.retain(|entry| wanted.contains(string_value(entry.get("id")).trim()));
    }
    if entries.is_empty() && selected.is_none() {
        return Err(format!("The {display} account reported no models"));
    }
    let mut taken = std::collections::BTreeSet::new();
    let mut models = Vec::new();
    for entry in entries {
        let model_id = string_value(entry.get("id")).trim().to_owned();
        let preferred = string_value(entry.get("publicName")).trim().to_owned();
        let base = if preferred.is_empty() {
            model_id.to_lowercase()
        } else {
            preferred.to_lowercase()
        };
        let mut name = base.clone();
        let mut suffix = 2usize;
        while !taken.insert(name.clone()) {
            name = format!("{base} ({suffix})");
            suffix += 1;
        }
        models.push(json!({
            "name": name,
            "upstream_model": model_id,
            "enabled": true,
            "order": 0,
        }));
    }
    Ok(models)
}

fn positive_catalog_int(value: &Value) -> Option<u64> {
    match value {
        Value::Array(values) => values.iter().filter_map(positive_catalog_int).max(),
        Value::Bool(_) | Value::Null => None,
        value => crate::providers::positive_int(value),
    }
}

/// The largest context window each catalog entry states.
pub(crate) fn model_windows(models: &Value) -> BTreeMap<String, u64> {
    let mut windows = BTreeMap::new();
    for entry in models.as_array().into_iter().flatten() {
        let id = string_value(entry.get("id")).trim().to_owned();
        if id.is_empty() {
            continue;
        }
        let window = [
            "maxInputTokens",
            "supportedContextWindows",
            "contextWindow",
            "context_window",
            "context_length",
            "defaultContextWindow",
            "max_input_tokens",
        ]
        .into_iter()
        .filter_map(|key| entry.get(key).and_then(positive_catalog_int))
        .max();
        if let Some(window) = window {
            windows.insert(id, window);
        }
    }
    windows
}

fn published_reasoning(entry: &Value) -> Option<Value> {
    let raw = entry.get("reasoning")?.as_object()?;
    let efforts = raw
        .get("supportedEfforts")
        .or_else(|| raw.get("supported_efforts"))
        .or_else(|| raw.get("supportedReasoningLevels"))?
        .as_array()?;
    let mut present = HashSet::new();
    for effort in efforts {
        let Some(effort) = effort.as_str() else {
            continue;
        };
        let mut spelling = effort.trim().to_lowercase();
        if spelling == "off" {
            spelling = "none".into();
        }
        if crate::model_contexts::REASONING_LEVELS.contains(&spelling.as_str()) {
            present.insert(spelling);
        }
    }
    let mut levels: Vec<String> = crate::model_contexts::REASONING_LEVELS
        .iter()
        .filter(|level| present.contains(**level))
        .map(|level| (*level).to_owned())
        .collect();
    let can_disable = raw
        .get("canDisableThinking")
        .or_else(|| raw.get("can_disable_thinking"))
        .and_then(Value::as_bool);
    match can_disable {
        Some(false) => levels.retain(|level| level != "none"),
        Some(true) if !levels.iter().any(|level| level == "none") => {
            levels.insert(0, "none".into());
        }
        _ => {}
    }
    if levels.is_empty() {
        return None;
    }
    let mut fact = serde_json::Map::new();
    fact.insert("reasoning".into(), true.into());
    fact.insert(
        "supported_reasoning_levels".into(),
        Value::Array(levels.iter().cloned().map(Value::String).collect()),
    );
    if let Some(default) = raw
        .get("defaultEffort")
        .or_else(|| raw.get("default_effort"))
        .and_then(Value::as_str)
    {
        let mut default = default.trim().to_lowercase();
        if default == "off" {
            default = "none".into();
        }
        if levels.contains(&default) {
            fact.insert("default_reasoning_level".into(), default.into());
        }
    }
    Some(Value::Object(fact))
}

/// Reasoning ladders one live catalog states per upstream model id.
pub(crate) fn model_reasoning(models: &Value) -> BTreeMap<String, Value> {
    let mut readings = BTreeMap::new();
    for entry in models.as_array().into_iter().flatten() {
        let id = string_value(entry.get("id")).trim().to_owned();
        if id.is_empty() {
            continue;
        }
        if let Some(fact) = published_reasoning(entry) {
            readings.insert(id, fact);
        }
    }
    readings
}

/// WorkBuddy publishes the gateway's full effort vocabulary when a catalog
/// entry names one effort.  The singular value is the default, not the only
/// tier the model accepts.
fn expand_workbuddy_reasoning(fact: Value) -> Value {
    let Some(levels) = fact["supported_reasoning_levels"].as_array() else {
        return fact;
    };
    let named = levels
        .iter()
        .filter_map(Value::as_str)
        .filter(|level| *level != "none")
        .count();
    if named != 1 {
        return fact;
    }
    let had_none = levels.iter().any(|level| level == "none");
    let mut levels: Vec<Value> = ["low", "medium", "high", "xhigh", "max"]
        .into_iter()
        .map(|level| Value::String(level.to_owned()))
        .collect();
    if had_none {
        levels.insert(0, Value::String("none".into()));
    }
    let mut fact = fact.as_object().cloned().unwrap_or_default();
    fact.insert("supported_reasoning_levels".into(), Value::Array(levels));
    Value::Object(fact)
}

/// Reasoning ladders WorkBuddy's live catalog states per upstream model id.
pub(crate) fn workbuddy_model_reasoning(models: &Value) -> BTreeMap<String, Value> {
    model_reasoning(models)
        .into_iter()
        .map(|(model, fact)| (model, expand_workbuddy_reasoning(fact)))
        .collect()
}

fn display_name(provider: &str) -> &'static str {
    match provider {
        GLOBAL => "WorkBuddy Global",
        _ => "WorkBuddy",
    }
}

fn bundled_worker(bundle: &Path) -> Option<PathBuf> {
    [
        bundle.join("workbuddy/worker.mjs"),
        bundle.join("../Resources/workbuddy/worker.mjs"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

fn bundled_stage(bundle: &Path) -> Option<PathBuf> {
    [
        bundle.join("workbuddy/connect-workbuddy"),
        bundle.join("../Resources/workbuddy/connect-workbuddy"),
    ]
    .into_iter()
    .find(|path| path.join("package.json").is_file() && path.join("lib/index.js").is_file())
}

fn bundled_node(bundle: &Path) -> Option<PathBuf> {
    let path = bundle.join("../Resources/runtime/bin/node");
    path.is_file().then_some(path)
}

#[derive(Clone)]
struct WorkerSettings {
    start_timeout: Duration,
    status_timeout: Duration,
    models_timeout: Duration,
    app_timeout: Duration,
    settled_after: Duration,
    restart_delays_ms: Vec<u64>,
}

impl Default for WorkerSettings {
    fn default() -> Self {
        Self {
            start_timeout: Duration::from_secs(45),
            status_timeout: Duration::from_secs(20),
            models_timeout: Duration::from_secs(90),
            app_timeout: Duration::from_secs(10),
            settled_after: Duration::from_secs(60),
            restart_delays_ms: vec![0, 500, 2_000, 5_000, 15_000],
        }
    }
}

struct WorkerContext {
    work_root: PathBuf,
    state_path: PathBuf,
    log_path: PathBuf,
    worker: PathBuf,
    entry: PathBuf,
    node: String,
    settings: WorkerSettings,
}

struct RunningWorker {
    child: Child,
    generation: u64,
    started_at: Instant,
}

struct Worker {
    child: Option<RunningWorker>,
    port: u16,
    token: String,
    released: bool,
    restart_step: usize,
    status_cache: Option<(Instant, Value)>,
    models_cache: HashMap<String, (Instant, Value)>,
}

pub struct Runtime {
    context: Arc<WorkerContext>,
    worker: Arc<Mutex<Worker>>,
    client: reqwest::Client,
    available: bool,
    #[cfg(test)]
    assume_ready: bool,
}
impl Runtime {
    #[cfg(test)]
    pub fn disabled() -> Self {
        Self {
            context: Arc::new(WorkerContext {
                work_root: PathBuf::new(),
                state_path: PathBuf::new(),
                log_path: PathBuf::new(),
                worker: PathBuf::new(),
                entry: PathBuf::new(),
                node: String::new(),
                settings: WorkerSettings::default(),
            }),
            worker: Arc::new(Mutex::new(Worker {
                child: None,
                port: 0,
                token: String::new(),
                released: true,
                restart_step: 0,
                status_cache: None,
                models_cache: HashMap::new(),
            })),
            client: reqwest::Client::new(),
            available: false,
            assume_ready: false,
        }
    }

    pub fn start(root: &Path) -> Result<Self> {
        let bundle = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let worker = std::env::var_os("YOUNG_ROUTER_WORKBUDDY_WORKER")
            .map(PathBuf::from)
            .or_else(|| bundle.as_deref().and_then(bundled_worker))
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/workbuddy/worker.mjs")
            });
        let stage = std::env::var_os("YOUNG_ROUTER_WORKBUDDY_DIR")
            .map(PathBuf::from)
            .or_else(|| bundle.as_deref().and_then(bundled_stage))
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("workbuddy/connect-workbuddy")
            });
        let node = std::env::var("YOUNG_ROUTER_WORKBUDDY_NODE")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                bundle
                    .as_deref()
                    .and_then(bundled_node)
                    .map(|path| path.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "node".into());
        let runtime = Self::open_with_paths(root, worker, stage, node, WorkerSettings::default())?;
        // The Rust gateway runs in this process rather than in a separate
        // proxy child, so its startup is the proxy launch that normally asks
        // the managed worker to come up.  A failed start remains recoverable
        // through later operations instead of preventing the app from opening.
        let _ = runtime.ensure_started();
        Ok(runtime)
    }

    fn open_with_paths(
        root: &Path,
        worker: PathBuf,
        stage: PathBuf,
        node: String,
        settings: WorkerSettings,
    ) -> Result<Self> {
        let work_root = root.join("workbuddy");
        let state_path = work_root.join("worker.json");
        let (remembered_port, remembered_token) = read_worker_state(&state_path);
        let token = if remembered_token.is_empty() {
            crate::config::token()
        } else {
            remembered_token
        };
        let available =
            stage.join("package.json").is_file() && stage.join("lib/index.js").is_file();
        let client = reqwest::Client::builder().no_proxy().build()?;
        let context = Arc::new(WorkerContext {
            log_path: work_root.join("worker.log"),
            state_path,
            entry: stage.join("lib/index.js"),
            work_root,
            worker,
            node,
            settings,
        });
        let runtime = Self {
            context,
            worker: Arc::new(Mutex::new(Worker {
                child: None,
                port: remembered_port,
                token,
                released: false,
                restart_step: 0,
                status_cache: None,
                models_cache: HashMap::new(),
            })),
            client,
            available,
            #[cfg(test)]
            assume_ready: false,
        };
        if remembered_port > 0 && available {
            runtime.publish_environment();
        }
        Ok(runtime)
    }

    pub fn environment(&self) -> Vec<(String, String)> {
        if !self.available {
            return vec![];
        }
        let worker = self.worker.lock().unwrap();
        proxy_environment(worker.port, &worker.token)
    }

    fn publish_environment(&self) {
        crate::config::bind_runtime_environment(self.environment());
    }

    pub fn ensure_started(&self) -> Result<bool> {
        if !self.available {
            return Ok(false);
        }
        #[cfg(test)]
        if self.assume_ready {
            return Ok(true);
        }
        let generation = {
            let mut worker = self.worker.lock().unwrap();
            if worker_is_healthy(&mut worker) {
                return Ok(true);
            }
            worker.restart_step = 0;
            self.start_worker_locked(&mut worker)?
        };
        self.publish_environment();
        if let Some(generation) = generation {
            self.watch(generation);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn stop(&self) {
        let mut worker = self.worker.lock().unwrap();
        stop_worker_locked(&mut worker);
        worker.restart_step = 0;
    }

    fn start_worker_locked(&self, worker: &mut Worker) -> Result<Option<u64>> {
        let remembered = worker.port;
        stop_worker_locked(worker);
        worker.released = false;
        std::fs::create_dir_all(&self.context.work_root)?;
        private_directory(&self.context.work_root)?;
        anyhow::ensure!(
            self.context.worker.is_file(),
            "WorkBuddy worker is missing: {}",
            self.context.worker.display()
        );
        let token = worker.token.clone();
        let mut launched = spawn_worker_from_context(&self.context, remembered, &token)?;
        if launched.is_none() {
            launched = spawn_worker_from_context(&self.context, 0, &token)?;
        }
        let Some((child, port)) = launched else {
            worker.port = remembered;
            if remembered > 0 {
                crate::config::bind_runtime_environment(proxy_environment(
                    remembered,
                    &worker.token,
                ));
            }
            return Ok(None);
        };
        let generation = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or_default()
            ^ (port as u64);
        worker.child = Some(RunningWorker {
            child,
            generation,
            started_at: Instant::now(),
        });
        worker.port = port;
        worker.status_cache = None;
        worker.models_cache.clear();
        if let Err(error) = persist_worker_state(
            &self.context.state_path,
            &self.context.work_root,
            port,
            &worker.token,
        ) {
            stop_worker_locked(worker);
            return Err(error);
        }
        Ok(Some(generation))
    }

    fn watch(&self, generation: u64) {
        let context = self.context.clone();
        let worker = self.worker.clone();
        let _ = thread::Builder::new()
            .name("young-router-workbuddy-supervisor".into())
            .spawn(move || supervise(context, worker, generation));
    }

    async fn request(&self, path: &str, timeout: Duration) -> Result<Value> {
        let (base, token) = {
            let worker = self.worker.lock().unwrap();
            anyhow::ensure!(worker.port > 0, "The WorkBuddy integration is unavailable");
            (
                format!("http://127.0.0.1:{}", worker.port),
                worker.token.clone(),
            )
        };
        let response = self
            .client
            .get(format!("{base}{path}"))
            .bearer_auth(token)
            .header("accept", "application/json")
            .header("accept-language", "zh-CN,zh;q=0.9,en;q=0.8")
            .header("user-agent", crate::gateway::browser_user_agent())
            .timeout(timeout)
            .send()
            .await?
            .error_for_status()?;
        Ok(response.json().await?)
    }

    pub async fn operation(&self, method: &str, params: &Value) -> Result<Value> {
        let requested = params.get("provider").and_then(Value::as_str);
        let provider = requested
            .map(|provider| provider.trim().to_ascii_lowercase())
            .unwrap_or_else(|| CN.to_owned());
        anyhow::ensure!(
            PROVIDERS.contains(&provider.as_str()),
            "unknown WorkBuddy provider"
        );
        let provider = provider.as_str();
        if !self.available {
            return Ok(match method {
                "workbuddy_status" => {
                    json!({"operation":method,"available":false,"detail":"integration_unstaged","providers":{}})
                }
                _ => {
                    json!({"operation":method,"provider":provider,"available":false,"detail":"integration_unstaged","models":[]})
                }
            });
        }
        let refresh = params["refresh"] == true;
        if method == "workbuddy_status" && !refresh {
            let cached = self
                .worker
                .lock()
                .unwrap()
                .status_cache
                .as_ref()
                .filter(|(stamped, _)| stamped.elapsed() < STATUS_TTL)
                .map(|(_, cached)| cached.clone());
            if let Some(mut cached) = cached {
                cached["operation"] = json!(method);
                return Ok(cached);
            }
        }
        if method == "workbuddy_models" && !refresh {
            let cached = self
                .worker
                .lock()
                .unwrap()
                .models_cache
                .get(provider)
                .filter(|(stamped, _)| stamped.elapsed() < MODELS_TTL)
                .map(|(_, cached)| cached.clone());
            if let Some(mut cached) = cached {
                cached["operation"] = json!(method);
                cached["provider"] = json!(provider);
                return Ok(cached);
            }
        }
        if !self.ensure_started()? {
            if method == "workbuddy_status" {
                return Ok(json!({
                    "operation": method,
                    "available": false,
                    "detail": "worker_unavailable",
                    "providers": {},
                }));
            }
            anyhow::bail!("The WorkBuddy integration is unavailable");
        }
        if method == "workbuddy_status" {
            let path = if refresh {
                "/control/status?refresh=1"
            } else {
                "/control/status"
            };
            let document = self
                .request(path, self.context.settings.status_timeout)
                .await?;
            let result = json!({
                "operation": method,
                "available": true,
                "detail": "",
                "providers": document
                    .get("providers")
                    .filter(|providers| providers.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            });
            let mut worker = self.worker.lock().unwrap();
            worker.status_cache = Some((Instant::now(), result.clone()));
            if refresh {
                worker.models_cache.clear();
            }
            return Ok(result);
        }
        if method == "workbuddy_models" {
            let path = format!(
                "/control/models?provider={provider}{}",
                if refresh { "&refresh=1" } else { "" }
            );
            let document = self
                .request(&path, self.context.settings.models_timeout)
                .await?;
            self.worker.lock().unwrap().status_cache = None;
            if document["available"] != true {
                self.worker.lock().unwrap().models_cache.remove(provider);
                let status = document
                    .get("status")
                    .filter(|status| status.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let detail = status["reason"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        document["detail"]
                            .as_str()
                            .filter(|value| !value.is_empty())
                    })
                    .unwrap_or("signed_out");
                return Ok(json!({
                    "operation": method,
                    "provider": provider,
                    "display_name": display_name(provider),
                    "available": false,
                    "detail": detail,
                    "models": [],
                    "status": status,
                }));
            }
            let entries: Vec<Value> = document["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .map(|entry| {
                    let mut entry = entry.clone();
                    let rate = crate::account_credits::model_rate(&Value::Object(entry.clone()));
                    if let Some(rate) = rate {
                        entry.insert("rate".into(), json!(rate));
                    }
                    Value::Object(entry)
                })
                .collect();
            let result = json!({
                "operation": method,
                "provider": provider,
                "display_name": display_name(provider),
                "available": true,
                "source": document["source"].as_str().unwrap_or_default(),
                "fetched_at_ms": document.get("fetchedAtMs").cloned().unwrap_or(Value::Null),
                "models": entries,
                "status": document
                    .get("status")
                    .filter(|status| status.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            });
            let mut worker = self.worker.lock().unwrap();
            if !result["models"].as_array().is_some_and(Vec::is_empty) {
                worker
                    .models_cache
                    .insert(provider.to_owned(), (Instant::now(), result.clone()));
            } else {
                worker.models_cache.remove(provider);
            }
            return Ok(result);
        }
        let path = if method == "workbuddy_login" {
            format!("/control/app?provider={provider}")
        } else {
            format!(
                "/control/models?provider={provider}{}",
                if refresh { "&refresh=1" } else { "" }
            )
        };
        let mut doc = self
            .request(&path, self.context.settings.app_timeout)
            .await?;
        doc["operation"] = json!(method);
        doc["provider"] = json!(provider);
        if method == "workbuddy_login" {
            doc["display_name"] = json!(display_name(provider));
            #[cfg(target_os = "macos")]
            let opened = doc["app_path"].as_str().is_some_and(|path| {
                std::process::Command::new("open")
                    .arg(path)
                    .status()
                    .is_ok_and(|status| status.success())
            });
            #[cfg(target_os = "windows")]
            let opened = doc["app_path"].as_str().is_some_and(|path| {
                std::process::Command::new("cmd")
                    .args(["/C", "start", "", path])
                    .status()
                    .is_ok_and(|status| status.success())
            });
            #[cfg(target_os = "linux")]
            let opened = false;
            doc["opened"] = json!(opened);
        }
        Ok(doc)
    }
}

fn proxy_environment(port: u16, token: &str) -> Vec<(String, String)> {
    if port == 0 {
        return vec![];
    }
    let base = format!("http://127.0.0.1:{port}");
    vec![
        (
            "YOUNG_ROUTER_WORKBUDDY_BASE".into(),
            format!("{base}/workbuddy/v1"),
        ),
        (
            "YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE".into(),
            format!("{base}/workbuddy-global/v1"),
        ),
        ("YOUNG_ROUTER_WORKBUDDY_KEY".into(), token.to_owned()),
        ("YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY".into(), token.to_owned()),
    ]
}

fn read_worker_state(path: &Path) -> (u16, String) {
    let document = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let port = document
        .as_ref()
        .and_then(|document| document.get("port"))
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port > 0)
        .unwrap_or(0);
    let token = document
        .as_ref()
        .and_then(|document| document.get("token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .unwrap_or_default()
        .to_owned();
    (port, token)
}

fn private_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let _ = path;
    Ok(())
}

fn private_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    let _ = path;
    Ok(())
}

fn persist_worker_state(path: &Path, root: &Path, port: u16, token: &str) -> Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(root)
        .map_err(|error| anyhow!("The WorkBuddy worker state could not be stored: {error}"))?;
    temporary
        .write_all(json!({"port":port,"token":token}).to_string().as_bytes())
        .map_err(|error| anyhow!("The WorkBuddy worker state could not be stored: {error}"))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| anyhow!("The WorkBuddy worker state could not be stored: {error}"))?;
    temporary
        .persist(path)
        .map_err(|error| anyhow!("The WorkBuddy worker state could not be stored: {error}"))?;
    private_file(path)
        .map_err(|error| anyhow!("The WorkBuddy worker state could not be stored: {error}"))?;
    Ok(())
}

fn read_ready(
    child: &mut Child,
    stdout: std::process::ChildStdout,
    timeout: Duration,
) -> Option<Value> {
    let (sender, receiver) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("young-router-workbuddy-ready".into())
        .spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line);
            let _ = sender.send(result.map(|_| line));
        });
    let deadline = Instant::now() + timeout;
    loop {
        match receiver.try_recv() {
            Ok(Ok(line)) => {
                let ready = serde_json::from_str::<Value>(line.trim()).ok()?;
                return (ready["ready"] == true).then_some(ready);
            }
            Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => return None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if child.try_wait().ok().flatten().is_some() {
            return receiver
                .recv_timeout(Duration::from_millis(50))
                .ok()
                .and_then(|result| result.ok())
                .and_then(|line| serde_json::from_str::<Value>(line.trim()).ok())
                .filter(|ready| ready["ready"] == true);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

fn worker_is_healthy(worker: &mut Worker) -> bool {
    worker.port > 0
        && worker
            .child
            .as_mut()
            .is_some_and(|running| running.child.try_wait().ok().flatten().is_none())
}

fn terminate_child(child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn stop_worker_locked(worker: &mut Worker) {
    worker.released = true;
    if let Some(mut running) = worker.child.take() {
        terminate_child(&mut running.child);
    }
    worker.port = 0;
    worker.status_cache = None;
    worker.models_cache.clear();
    crate::config::unbind_runtime_environment([
        "YOUNG_ROUTER_WORKBUDDY_BASE",
        "YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE",
        "YOUNG_ROUTER_WORKBUDDY_KEY",
        "YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY",
    ]);
}

fn wait_unless_released(worker: &Arc<Mutex<Worker>>, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    loop {
        if worker.lock().unwrap().released {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

fn supervise(context: Arc<WorkerContext>, worker: Arc<Mutex<Worker>>, mut generation: u64) {
    loop {
        let elapsed = loop {
            let mut state = worker.lock().unwrap();
            if state.released {
                return;
            }
            match state.child.as_mut() {
                Some(running) if running.generation == generation => {
                    match running.child.try_wait() {
                        Ok(None) => {}
                        Ok(Some(_)) | Err(_) => {
                            let elapsed = running.started_at.elapsed();
                            state.child = None;
                            break elapsed;
                        }
                    }
                }
                Some(_) => return,
                None => break Duration::ZERO,
            }
            drop(state);
            thread::sleep(Duration::from_millis(25));
        };
        let delay = {
            let mut state = worker.lock().unwrap();
            if state.released {
                return;
            }
            if elapsed >= context.settings.settled_after {
                state.restart_step = 0;
            } else {
                state.restart_step =
                    (state.restart_step + 1).min(context.settings.restart_delays_ms.len());
            }
            let step = state.restart_step;
            let Some(delay) = context.settings.restart_delays_ms.get(step).copied() else {
                return;
            };
            Duration::from_millis(delay)
        };
        if !wait_unless_released(&worker, delay) {
            return;
        }
        let next = {
            let mut state = worker.lock().unwrap();
            if state.released || state.child.is_some() {
                return;
            }
            match start_worker_from_context(&context, &mut state) {
                Ok(generation) => generation,
                Err(_) => None,
            }
        };
        if let Some(next) = next {
            generation = next;
        }
    }
}

fn start_worker_from_context(
    context: &Arc<WorkerContext>,
    state: &mut Worker,
) -> Result<Option<u64>> {
    let remembered = state.port;
    stop_worker_locked(state);
    state.released = false;
    std::fs::create_dir_all(&context.work_root)?;
    private_directory(&context.work_root)?;
    anyhow::ensure!(
        context.worker.is_file(),
        "WorkBuddy worker is missing: {}",
        context.worker.display()
    );
    let token = state.token.clone();
    let mut launched = spawn_worker_from_context(context, remembered, &token)?;
    if launched.is_none() {
        launched = spawn_worker_from_context(context, 0, &token)?;
    }
    let Some((child, port)) = launched else {
        state.port = remembered;
        if remembered > 0 {
            crate::config::bind_runtime_environment(proxy_environment(remembered, &state.token));
        }
        return Ok(None);
    };
    let generation = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or_default()
        ^ (port as u64);
    state.child = Some(RunningWorker {
        child,
        generation,
        started_at: Instant::now(),
    });
    state.port = port;
    state.status_cache = None;
    state.models_cache.clear();
    if let Err(error) =
        persist_worker_state(&context.state_path, &context.work_root, port, &state.token)
    {
        stop_worker_locked(state);
        return Err(error);
    }
    crate::config::bind_runtime_environment(proxy_environment(port, &state.token));
    Ok(Some(generation))
}

fn spawn_worker_from_context(
    context: &Arc<WorkerContext>,
    port: u16,
    token: &str,
) -> Result<Option<(Child, u16)>> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&context.log_path)
        .context("open WorkBuddy worker log")?;
    private_file(&context.log_path)?;
    let log_error = log.try_clone()?;
    let mut child = Command::new(&context.node)
        .arg(&context.worker)
        .args(["--port", &port.to_string(), "--token", token, "--root"])
        .arg(&context.work_root)
        .arg("--entry")
        .arg(&context.entry)
        .current_dir(&context.work_root)
        .env("YOUNG_ROUTER_WORKBUDDY_ROOT", &context.work_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log_error))
        .spawn()
        .map_err(|error| anyhow!("WorkBuddy worker could not start: {error}"))?;
    let Some(stdout) = child.stdout.take() else {
        terminate_child(&mut child);
        return Ok(None);
    };
    let Some(ready) = read_ready(&mut child, stdout, context.settings.start_timeout) else {
        terminate_child(&mut child);
        return Ok(None);
    };
    if ready["ready"] != true {
        terminate_child(&mut child);
        return Ok(None);
    }
    let Some(port) = ready["port"]
        .as_u64()
        .and_then(|value| u16::try_from(value).ok())
        .filter(|value| *value > 0)
    else {
        terminate_child(&mut child);
        return Ok(None);
    };
    drop(log);
    Ok(Some((child, port)))
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_runtime(base: &str, token: &str) -> Runtime {
        let port = reqwest::Url::parse(base)
            .ok()
            .and_then(|url| url.port_or_known_default())
            .unwrap_or(0);
        Runtime {
            context: Arc::new(WorkerContext {
                work_root: PathBuf::new(),
                state_path: PathBuf::new(),
                log_path: PathBuf::new(),
                worker: PathBuf::new(),
                entry: PathBuf::new(),
                node: String::new(),
                settings: WorkerSettings::default(),
            }),
            worker: Arc::new(Mutex::new(Worker {
                child: None,
                port,
                token: token.into(),
                released: false,
                restart_step: 0,
                status_cache: None,
                models_cache: HashMap::new(),
            })),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            available: true,
            assume_ready: true,
        }
    }

    fn fake_worker(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let runtime = root.join(".litellm-runtime");
        let stage = root.join("stage");
        let worker = root.join("fake_worker.py");
        std::fs::create_dir_all(stage.join("lib")).unwrap();
        std::fs::write(stage.join("package.json"), "{}").unwrap();
        std::fs::write(stage.join("lib/index.js"), "export {};\n").unwrap();
        std::fs::write(
            &worker,
            r#"
import json
import os
import signal
import socket
import sys
import threading
import time

arguments = sys.argv[1:]
options = dict(zip(arguments[0::2], arguments[1::2]))
port = int(options.get("--port") or 0)
root = options.get("--root") or "."
state_path = os.path.join(root, "starts.log")
with open(state_path, "a", encoding="utf-8") as handle:
    handle.write("start\n")
if os.path.exists(os.path.join(root, "hang")):
    time.sleep(3600)

listener = socket.socket()
listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
listener.bind(("127.0.0.1", port))
listener.listen(8)
bound = listener.getsockname()[1]

def serve():
    while True:
        connection, _ = listener.accept()
        try:
            request = connection.recv(65536)
            body = json.dumps({"ready": True, "request": request.splitlines()[:1]}).encode()
            connection.sendall(
                b"HTTP/1.1 200 OK\r\n"
                + b"Content-Type: application/json\r\n"
                + b"Content-Length: "
                + str(len(body)).encode()
                + b"\r\n\r\n"
                + body
            )
        except OSError:
            pass
        finally:
            connection.close()

threading.Thread(target=serve, daemon=True).start()
print(json.dumps({"ready": True, "port": bound}), flush=True)
signal.signal(signal.SIGTERM, lambda *_: os._exit(0))
lifetime_path = os.path.join(root, "die_after")
lifetime = float(open(lifetime_path).read()) if os.path.exists(lifetime_path) else float(os.environ.get("FAKE_WORKER_LIFETIME", "3600"))
time.sleep(lifetime)
"#,
        )
        .unwrap();
        (runtime, stage, worker)
    }

    fn subprocess_runtime(
        root: &Path,
        settled_after: Duration,
        start_timeout: Duration,
        delays: Vec<u64>,
    ) -> Runtime {
        let (runtime_root, stage, worker) = fake_worker(root);
        Runtime::open_with_paths(
            &runtime_root,
            worker,
            stage,
            "python3".into(),
            WorkerSettings {
                start_timeout,
                settled_after,
                restart_delays_ms: delays,
                ..WorkerSettings::default()
            },
        )
        .unwrap()
    }

    fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn a_remembered_worker_publishes_its_environment_without_starting() {
        let root = tempfile::tempdir().unwrap();
        let (runtime_root, stage, worker) = fake_worker(root.path());
        let work_root = runtime_root.join("workbuddy");
        std::fs::create_dir_all(&work_root).unwrap();
        std::fs::write(
            work_root.join("worker.json"),
            json!({"port":45454,"token":"remembered"}).to_string(),
        )
        .unwrap();
        let runtime = Runtime::open_with_paths(
            &runtime_root,
            worker,
            stage,
            "python3".into(),
            WorkerSettings::default(),
        )
        .unwrap();
        let environment: HashMap<_, _> = runtime.environment().into_iter().collect();
        assert_eq!(
            environment["YOUNG_ROUTER_WORKBUDDY_BASE"],
            "http://127.0.0.1:45454/workbuddy/v1"
        );
        assert_eq!(
            environment["YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY"],
            "remembered"
        );
        assert!(runtime.worker.lock().unwrap().child.is_none());
        assert!(!work_root.join("starts.log").exists());
    }

    #[test]
    fn a_supervised_worker_restarts_on_the_same_address_and_a_release_stops_it() {
        let root = tempfile::tempdir().unwrap();
        let runtime = subprocess_runtime(
            root.path(),
            Duration::ZERO,
            Duration::from_secs(2),
            vec![0, 20, 20],
        );
        assert!(runtime.ensure_started().unwrap());
        let (port, first_pid) = {
            let worker = runtime.worker.lock().unwrap();
            let running = worker.child.as_ref().unwrap();
            (worker.port, running.child.id())
        };
        let environment: HashMap<_, _> = runtime.environment().into_iter().collect();
        assert_eq!(
            environment["YOUNG_ROUTER_WORKBUDDY_BASE"],
            format!("http://127.0.0.1:{port}/workbuddy/v1")
        );
        let state_path = root.path().join(".litellm-runtime/workbuddy/worker.json");
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(saved["port"], port);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        {
            let mut worker = runtime.worker.lock().unwrap();
            let running = worker.child.as_mut().unwrap();
            let _ = running.child.kill();
        }
        let starts = root.path().join(".litellm-runtime/workbuddy/starts.log");
        assert!(wait_until(
            || {
                std::fs::read_to_string(&starts)
                    .unwrap_or_default()
                    .lines()
                    .count()
                    >= 2
                    && runtime
                        .worker
                        .lock()
                        .unwrap()
                        .child
                        .as_ref()
                        .is_some_and(|running| running.child.id() != first_pid)
            },
            Duration::from_secs(5),
        ));
        assert_eq!(runtime.worker.lock().unwrap().port, port);
        runtime.stop();
        let starts_at_release = std::fs::read_to_string(&starts)
            .unwrap_or_default()
            .lines()
            .count();
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            std::fs::read_to_string(&starts)
                .unwrap_or_default()
                .lines()
                .count(),
            starts_at_release
        );
        assert!(runtime.worker.lock().unwrap().child.is_none());
        assert!(runtime.environment().is_empty());
    }

    #[test]
    fn a_worker_that_never_announces_is_reclaimed_within_its_start_timeout() {
        let root = tempfile::tempdir().unwrap();
        let work_root = root.path().join(".litellm-runtime/workbuddy");
        std::fs::create_dir_all(&work_root).unwrap();
        std::fs::write(work_root.join("hang"), "").unwrap();
        let runtime = subprocess_runtime(
            root.path(),
            Duration::ZERO,
            Duration::from_millis(120),
            vec![0, 20, 20],
        );
        let started = Instant::now();
        assert!(!runtime.ensure_started().unwrap());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(runtime.worker.lock().unwrap().child.is_none());
    }

    #[test]
    fn repeated_young_deaths_exhaust_the_restart_budget_until_a_demand_read_refills_it() {
        let root = tempfile::tempdir().unwrap();
        let work_root = root.path().join(".litellm-runtime/workbuddy");
        std::fs::create_dir_all(&work_root).unwrap();
        std::fs::write(work_root.join("die_after"), "0.05").unwrap();
        let runtime = subprocess_runtime(
            root.path(),
            Duration::from_secs(60),
            Duration::from_secs(2),
            vec![0, 100, 100],
        );
        assert!(runtime.ensure_started().unwrap());
        let starts = work_root.join("starts.log");
        let count = || {
            std::fs::read_to_string(&starts)
                .unwrap_or_default()
                .lines()
                .count()
        };
        assert!(wait_until(
            || count() == 3 && runtime.worker.lock().unwrap().child.is_none(),
            Duration::from_secs(5),
        ));
        thread::sleep(Duration::from_millis(300));
        assert_eq!(count(), 3);

        std::fs::remove_file(work_root.join("die_after")).unwrap();
        assert!(runtime.ensure_started().unwrap());
        assert_eq!(count(), 4);
        assert!(runtime.worker.lock().unwrap().child.is_some());
    }

    #[test]
    fn resolves_worker_package_and_node_from_a_macos_app_bundle_resources_directory() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("Young Router.app/Contents/MacOS");
        let resources = bundle.join("../Resources");
        let worker = resources.join("workbuddy/worker.mjs");
        let package = resources.join("workbuddy/connect-workbuddy");
        let node = resources.join("runtime/bin/node");
        std::fs::create_dir_all(worker.parent().unwrap()).unwrap();
        std::fs::write(&worker, "export {}").unwrap();
        std::fs::create_dir_all(package.join("lib")).unwrap();
        std::fs::write(package.join("package.json"), "{}").unwrap();
        std::fs::write(package.join("lib/index.js"), "export {}").unwrap();
        std::fs::create_dir_all(node.parent().unwrap()).unwrap();
        std::fs::write(&node, "node").unwrap();

        assert_eq!(bundled_worker(&bundle), Some(worker));
        assert_eq!(bundled_stage(&bundle), Some(package));
        assert_eq!(bundled_node(&bundle), Some(node));
    }

    #[test]
    fn workbuddy_catalog_reasoning_expands_single_named_effort() {
        let models = json!([
            {"id":"hy4flash","reasoning":{"supportedEfforts":["high"],"defaultEffort":"high","canDisableThinking":true}},
            {"id":"multi","reasoning":{"supported_efforts":["off","high","low"],"can_disable_thinking":false,"default_effort":"low"}},
            {"id":"none-only","reasoning":{"supportedReasoningLevels":["off"]}},
            {"id":"missing","reasoning":{}},
            {"id":"not-object","reasoning":true}
        ]);
        let readings = workbuddy_model_reasoning(&models);
        assert_eq!(readings.len(), 3);
        assert_eq!(
            readings["hy4flash"]["supported_reasoning_levels"],
            json!(["none", "low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(readings["hy4flash"]["default_reasoning_level"], "high");
        assert_eq!(
            readings["multi"]["supported_reasoning_levels"],
            json!(["low", "high"])
        );
        assert_eq!(readings["multi"]["default_reasoning_level"], "low");
        assert_eq!(
            readings["none-only"]["supported_reasoning_levels"],
            json!(["none"])
        );
        assert_eq!(
            model_reasoning(&models)["hy4flash"]["supported_reasoning_levels"],
            json!(["none", "high"])
        );
    }

    #[tokio::test]
    async fn unstaged_worker_reports_explicit_unavailable_state() {
        let runtime = Runtime::disabled();
        let status = runtime
            .operation("workbuddy_status", &json!({}))
            .await
            .unwrap();
        assert_eq!(status["available"], false);
        assert_eq!(status["detail"], "integration_unstaged");
        let models = runtime
            .operation("workbuddy_models", &json!({"provider":GLOBAL}))
            .await
            .unwrap();
        assert_eq!(models["provider"], GLOBAL);
        assert_eq!(models["models"], json!([]));
        assert!(runtime.environment().is_empty());
    }

    #[tokio::test]
    async fn unknown_provider_is_rejected_when_worker_is_available() {
        let runtime = http_runtime("http://127.0.0.1:9", "");
        assert!(
            runtime
                .operation("workbuddy_models", &json!({"provider":"other"}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn status_and_catalog_are_cached_and_refresh_invalidates_them() {
        use axum::{Json, Router, routing::get};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::SeqCst},
        };

        let status_calls = Arc::new(AtomicUsize::new(0));
        let model_calls = Arc::new(AtomicUsize::new(0));
        let authorization_seen = Arc::new(AtomicUsize::new(0));
        let browser_identity_seen = Arc::new(AtomicUsize::new(0));
        let status_counter = status_calls.clone();
        let model_counter = model_calls.clone();
        let authorization_counter = authorization_seen.clone();
        let browser_identity_counter = browser_identity_seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .route(
                "/control/status",
                get(move |headers: axum::http::HeaderMap| {
                    let status_counter = status_counter.clone();
                    let authorization_counter = authorization_counter.clone();
                    let browser_identity_counter = browser_identity_counter.clone();
                    async move {
                        status_counter.fetch_add(1, SeqCst);
                        if headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            == Some("Bearer fixture-token")
                        {
                            authorization_counter.fetch_add(1, SeqCst);
                        }
                        if headers
                            .get("user-agent")
                            .and_then(|value| value.to_str().ok())
                            == Some(crate::gateway::browser_user_agent())
                            && headers
                                .get("accept-language")
                                .and_then(|value| value.to_str().ok())
                                == Some("zh-CN,zh;q=0.9,en;q=0.8")
                        {
                            browser_identity_counter.fetch_add(1, SeqCst);
                        }
                        Json(json!({
                            "ready": true,
                            "providers": {
                                "workbuddy": {"state": "signed-in", "credits": {"total": 0}},
                                "workbuddy-global": {"state": "signed-out"}
                            }
                        }))
                    }
                }),
            )
            .route(
                "/control/models",
                get(move || {
                    let model_counter = model_counter.clone();
                    async move {
                        model_counter.fetch_add(1, SeqCst);
                        Json(json!({
                            "available": true,
                            "source": "desktop",
                            "fetchedAtMs": 1234,
                            "status": {"state": "signed-in", "credits": {"total": 0}},
                            "models": [
                                {"id": "glm-5.4", "creditMultiplier": 0.69},
                                {"id": "free-model", "creditMultiplier": 0.0},
                                {"id": "unpriced"}
                            ]
                        }))
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let runtime = http_runtime(&base, "fixture-token");

        let status = runtime
            .operation("workbuddy_status", &json!({}))
            .await
            .unwrap();
        assert_eq!(status["available"], true);
        assert_eq!(status["detail"], "");
        assert_eq!(status["providers"]["workbuddy"]["state"], "signed-in");
        assert_eq!(
            runtime
                .operation("workbuddy_status", &json!({}))
                .await
                .unwrap(),
            status
        );
        assert_eq!(status_calls.load(SeqCst), 1);
        assert_eq!(authorization_seen.load(SeqCst), 1);
        assert_eq!(browser_identity_seen.load(SeqCst), 1);

        let models = runtime
            .operation("workbuddy_models", &json!({"provider": CN}))
            .await
            .unwrap();
        assert_eq!(models["available"], true);
        assert_eq!(models["provider"], CN);
        assert_eq!(models["display_name"], "WorkBuddy");
        assert_eq!(models["source"], "desktop");
        assert_eq!(models["fetched_at_ms"], 1234);
        assert_eq!(models["models"][0]["rate"], 0.69);
        assert_eq!(models["models"][0]["creditMultiplier"], 0.69);
        assert_eq!(models["models"][1]["rate"], 0.0);
        assert!(models["models"][2].get("rate").is_none());
        assert_eq!(
            runtime
                .operation("workbuddy_models", &json!({"provider": CN}))
                .await
                .unwrap(),
            models
        );
        assert_eq!(model_calls.load(SeqCst), 1);

        // A refreshing status read bypasses its cache and discards the
        // remembered catalog, so the next catalog read reaches the worker.
        let refreshed = runtime
            .operation("workbuddy_status", &json!({"refresh": true}))
            .await
            .unwrap();
        assert_eq!(refreshed["available"], true);
        assert_eq!(status_calls.load(SeqCst), 2);
        assert_eq!(
            runtime
                .operation("workbuddy_models", &json!({"provider": CN}))
                .await
                .unwrap(),
            models
        );
        assert_eq!(model_calls.load(SeqCst), 2);

        // A catalog read answers the account question too and drops the
        // remembered status; refreshing models drops the models cache.
        assert_eq!(
            runtime
                .operation("workbuddy_status", &json!({}))
                .await
                .unwrap(),
            status
        );
        assert_eq!(status_calls.load(SeqCst), 3);
        assert_eq!(
            runtime
                .operation("workbuddy_status", &json!({}))
                .await
                .unwrap(),
            status
        );
        assert_eq!(status_calls.load(SeqCst), 3);
        runtime
            .operation("workbuddy_models", &json!({"provider": CN}))
            .await
            .unwrap();
        assert_eq!(model_calls.load(SeqCst), 2);
        assert_eq!(
            runtime
                .operation("workbuddy_models", &json!({"provider": CN}))
                .await
                .unwrap(),
            models
        );
        assert_eq!(model_calls.load(SeqCst), 2);
        runtime
            .operation(
                "workbuddy_models",
                &json!({"provider": CN, "refresh": true}),
            )
            .await
            .unwrap();
        assert_eq!(model_calls.load(SeqCst), 3);
        server.abort();
    }
}
