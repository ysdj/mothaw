use crate::{config::Route, wire::Wire};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
    time::{Duration, Instant},
};

const PROMPT: &str = "Describe the image accurately for a text-only language model. Include visible text, UI elements, layout, objects, and any important details.";
const PREFIX: &str =
    "The original request included image input. dsh-vision-router produced this visual context:";

fn boolean(name: &str) -> Option<bool> {
    match std::env::var(name)
        .ok()?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "1" | "true" | "yes" | "on" | "enabled" => Some(true),
        "0" | "false" | "no" | "off" | "disabled" => Some(false),
        _ => None,
    }
}

fn direct_override(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("inherit")
        && !trimmed.eq_ignore_ascii_case("auto")
}

fn env_float(value: &str, default: f64, minimum: f64) -> f64 {
    match value.trim().parse::<f64>() {
        Ok(parsed) if parsed >= minimum => parsed,
        _ => default,
    }
}

fn config_float(value: &Value, default: f64, minimum: f64, maximum: f64) -> f64 {
    let parsed = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()));
    match parsed {
        Some(parsed) if parsed >= minimum && parsed <= maximum => parsed,
        _ => default,
    }
}

fn config_int(value: &Value, default: i64, minimum: i64, maximum: i64) -> i64 {
    let parsed = match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value.trunc() as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(parsed) if parsed >= minimum && parsed <= maximum => parsed,
        _ => default,
    }
}

fn image_reference(value: &Value) -> Option<String> {
    let kind = value["type"].as_str().unwrap_or_default();
    if kind == "image" {
        let source = &value["source"];
        return match source["type"].as_str()? {
            "base64" => Some(format!(
                "data:{};base64,{}",
                source["media_type"].as_str()?,
                source["data"].as_str()?
            )),
            "url" => Some(source["url"].as_str()?.to_owned()),
            _ => None,
        };
    }
    if matches!(kind, "input_image" | "image_url") || value.get("image_url").is_some() {
        let candidate = value.get("image_url").or_else(|| value.get("url"))?;
        return candidate
            .as_str()
            .or_else(|| candidate["url"].as_str())
            .map(str::to_owned);
    }
    None
}

fn collect(value: &Value, images: &mut Vec<String>, texts: &mut Vec<String>) {
    match value {
        Value::Array(rows) => {
            for row in rows {
                collect(row, images, texts);
            }
        }
        Value::Object(map) => {
            if let Some(image) = image_reference(value) {
                if !images.contains(&image) {
                    images.push(image);
                }
                return;
            }
            if matches!(value["type"].as_str(), Some("text" | "input_text")) {
                if let Some(s) = value["text"].as_str().filter(|s| !s.trim().is_empty()) {
                    texts.push(s.trim().to_owned());
                }
                return;
            }
            if matches!(value["role"].as_str(), Some("user" | "system"))
                && let Some(s) = value["content"].as_str().filter(|s| !s.trim().is_empty())
            {
                texts.push(s.trim().to_owned());
            }
            for child in map.values() {
                collect(child, images, texts);
            }
        }
        _ => {}
    }
}

fn strip_images(value: &mut Value) -> bool {
    if image_reference(value).is_some() {
        return false;
    }
    match value {
        Value::Array(rows) => rows.retain_mut(strip_images),
        Value::Object(map) => {
            for child in map.values_mut() {
                strip_images(child);
            }
        }
        _ => {}
    }
    true
}

fn supports_vision(route: &Route) -> bool {
    let info = &route.info;
    if info["supports_vision"] == true || info["supports_responses_image_input"] == true {
        return true;
    }
    [
        "input_modalities",
        "inputModalities",
        "modalities",
        "supported_modalities",
        "supportedModalities",
    ]
    .iter()
    .any(|key| {
        let has = |v: &Value| {
            v.as_str().is_some_and(|s| {
                matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "image" | "vision" | "multimodal" | "multimodal-input"
                )
            })
        };
        has(&info[*key])
            || info[*key]
                .as_array()
                .is_some_and(|rows| rows.iter().any(has))
    })
}

pub fn candidate(body: &Value, route: &Route, status: reqwest::StatusCode) -> bool {
    if !matches!(status.as_u16(), 400 | 404 | 422) || supports_vision(route) {
        return false;
    }
    let mut images = Vec::new();
    collect(&body["input"], &mut images, &mut Vec::new());
    collect(&body["messages"], &mut images, &mut Vec::new());
    !images.is_empty()
}

pub fn applicable(body: &Value, route: &Route, status: reqwest::StatusCode, error: &[u8]) -> bool {
    if !candidate(body, route, status) {
        return false;
    }
    let text = String::from_utf8_lossy(error).to_lowercase();
    if text.contains("no endpoints found that support image input") {
        return true;
    }
    let unsupported = [
        "does not",
        "doesn't",
        "do not",
        "cannot",
        "can't",
        "unable to",
        "unsupported",
        "not supported",
        "不支持",
        "无法使用",
        "不具备",
    ];
    let vision = ["vision", "image", "图像", "图片", "视觉"];
    unsupported.iter().any(|a| {
        text.match_indices(a).any(|(i, _)| {
            vision
                .iter()
                .any(|b| text.match_indices(b).any(|(j, _)| i.abs_diff(j) <= 64))
        })
    })
}

fn append_pair(rows: &mut Vec<Value>, entry: &Value) {
    let Some(provider) = entry["provider"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let Some(model) = entry["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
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
        "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1"
    } else if provider.starts_with("http://") || provider.starts_with("https://") {
        provider
    } else {
        return;
    };
    let mut models = vec![model.to_owned()];
    if let Some(fallbacks) = entry["fallbacks"].as_array() {
        models.extend(
            fallbacks
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
    }
    for model in models {
        let mut model = model.trim();
        if ovh && model.to_ascii_lowercase().starts_with("ovh/") {
            model = &model[4..];
        } else if let Some(rest) =
            model.strip_prefix(&format!("{}/", provider.trim_end_matches('/')))
        {
            model = rest;
        }
        if !model.is_empty() {
            let mut row = entry.clone();
            row["name"] = json!(provider);
            row["baseURL"] = base.into();
            row["model"] = model.into();
            rows.push(row);
        }
    }
}

fn provider_rows(
    config: &Value,
    backend: &str,
    free_fallback: bool,
    settings: &crate::runtime::Runtime,
) -> Vec<Value> {
    let mut rows = Vec::new();
    if backend != "api" {
        for (field, env, base, model) in [
            (
                "localOllama",
                "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_OLLAMA_ENABLED",
                "http://127.0.0.1:11434/v1",
                "qwen2.5vl",
            ),
            (
                "localLmStudio",
                "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_LM_STUDIO_ENABLED",
                "http://localhost:1234/v1",
                "",
            ),
        ] {
            let local = &config[field];
            let quick_key = if field == "localOllama" {
                "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_OLLAMA_ENABLED"
            } else {
                "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_LM_STUDIO_ENABLED"
            };
            let local_enabled = match settings.get(quick_key).as_deref() {
                Some("on") => true,
                Some("off") => false,
                _ => boolean(env).unwrap_or(local["enabled"] == true),
            };
            if local_enabled {
                let mut row = if local.is_object() {
                    local.clone()
                } else {
                    json!({})
                };
                if row.get("baseURL").is_none()
                    && row.get("base_url").is_none()
                    && row.get("api_base").is_none()
                {
                    row["baseURL"] = base.into();
                }
                if row.get("model").is_none() {
                    row["model"] = model.into();
                }
                if row.get("maxTokens").is_none() && row.get("max_tokens").is_none() {
                    row["maxTokens"] = 2048.into();
                }
                if field == "localOllama"
                    && row.get("reasoningEffort").is_none()
                    && row.get("reasoning_effort").is_none()
                {
                    row["reasoningEffort"] = "none".into();
                }
                rows.push(row);
            }
        }
    }
    if backend != "local" {
        for key in ["providers", "httpProviders"] {
            if let Some(providers) = config[key].as_array() {
                for provider in providers {
                    if provider["baseURL"].is_string()
                        || provider["baseUrl"].is_string()
                        || provider["base_url"].is_string()
                        || provider["api_base"].is_string()
                    {
                        rows.push(provider.clone());
                    } else if key == "providers" {
                        append_pair(&mut rows, provider);
                    }
                }
            }
        }
        if config["provider"].is_object() {
            rows.push(config["provider"].clone());
        } else if config["provider"].is_string() && config["model"].is_string() {
            append_pair(&mut rows, config);
        }
        if backend != "api" && free_fallback {
            for model in [
                "Qwen3.5-397B-A17B",
                "Qwen2.5-VL-72B-Instruct",
                "Qwen3.6-27B",
                "Mistral-Small-3.2-24B-Instruct-2506",
                "Qwen3.5-9B",
            ] {
                rows.push(json!({"baseURL":"https://oai.endpoints.kepler.ai.cloud.ovh.net/v1","model":model}));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    rows.retain(|row| {
        let base = row["baseURL"]
            .as_str()
            .or_else(|| row["baseUrl"].as_str())
            .or_else(|| row["base_url"].as_str())
            .or_else(|| row["api_base"].as_str())
            .unwrap_or_default()
            .trim_end_matches('/');
        let model = row["model"].as_str().unwrap_or_default().trim();
        !base.is_empty() && !model.is_empty() && seen.insert((base.to_owned(), model.to_owned()))
    });
    rows
}

fn dsh_worker_path() -> Option<PathBuf> {
    if let Some(path) =
        std::env::var_os("YOUNG_ROUTER_DSH_VISION_ROUTER_WORKER").filter(|path| !path.is_empty())
    {
        return Some(PathBuf::from(path));
    }
    let executable = std::env::current_exe().ok()?;
    let parent = executable.parent()?;
    [
        parent.join("dsh_vision_worker.mjs"),
        parent.join("../Resources/dsh_vision_worker.mjs"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

fn worker_config_document(config: &Value, backend: &str, free_fallback: bool) -> Value {
    let mut document = config.clone();
    document["backend"] = backend.into();
    document["freeFallback"] = free_fallback.into();
    // The worker reads only the list shapes; translate the compact single
    // provider profile the same way the original document builder does.
    if let Some(single) = document.get("provider").cloned() {
        let mut http_providers = document["httpProviders"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        match single {
            Value::Object(_) => http_providers.push(single),
            Value::String(provider) if document.get("model").is_some_and(Value::is_string) => {
                let pair = json!({
                    "provider": provider,
                    "model": document["model"].clone(),
                    "fallbacks": document["fallbacks"].clone(),
                });
                append_pair(&mut http_providers, &pair);
            }
            _ => {}
        }
        document["httpProviders"] = Value::Array(http_providers);
    }
    document
}

async fn dsh_provider_rows(config: Value) -> Option<Vec<Value>> {
    let worker = dsh_worker_path()?;
    dsh_provider_rows_from(worker, dsh_node_command(), config).await
}

fn dsh_node_command() -> std::ffi::OsString {
    if let Some(configured) =
        std::env::var_os("YOUNG_ROUTER_DSH_VISION_ROUTER_NODE").filter(|s| !s.is_empty())
    {
        return configured;
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("runtime/bin/node");
    let mut candidates = vec![manifest];
    if let Ok(executable) = std::env::current_exe()
        && let Some(parent) = executable.parent()
    {
        candidates.push(parent.join("runtime/bin/node"));
        candidates.push(parent.join("../Resources/runtime/bin/node"));
    }
    for candidate in candidates {
        if candidate.is_file() {
            return candidate.into_os_string();
        }
    }
    "node".into()
}

const DSH_WORKER_CALL_TIMEOUT: Duration = Duration::from_secs(20);
const DSH_WORKER_FAILURE_RETRY: Duration = Duration::from_secs(30);

struct DshWorkerProcess {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::io::BufReader<tokio::process::ChildStdout>,
}

#[derive(Default)]
struct DshWorkerState {
    process: Option<DshWorkerProcess>,
    cache: HashMap<String, Vec<Value>>,
    failed_at: HashMap<String, Instant>,
    #[cfg(test)]
    attempts: u64,
}

static DSH_WORKER: LazyLock<tokio::sync::Mutex<DshWorkerState>> =
    LazyLock::new(|| tokio::sync::Mutex::new(DshWorkerState::default()));

fn dsh_worker_available(worker: &Path) -> bool {
    worker.is_file()
        && worker.parent().is_some_and(|root| {
            root.join("dsh-vision-router/lib/core-primitives.js")
                .is_file()
        })
}

fn dsh_worker_cache_key(worker: &Path, config: &Value) -> String {
    fn canonical(value: &Value) -> String {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let fields = keys
                    .into_iter()
                    .map(|key| {
                        format!(
                            "{}:{}",
                            serde_json::to_string(key).unwrap_or_default(),
                            canonical(&map[key])
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                format!("{{{fields}}}")
            }
            Value::Array(rows) => format!(
                "[{}]",
                rows.iter().map(canonical).collect::<Vec<_>>().join(",")
            ),
            other => serde_json::to_string(other).unwrap_or_default(),
        }
    }
    format!("{}\0{}", worker.display(), canonical(config))
}

impl DshWorkerState {
    async fn chain(
        &mut self,
        worker: PathBuf,
        node: std::ffi::OsString,
        config: Value,
    ) -> Option<Vec<Value>> {
        let key = dsh_worker_cache_key(&worker, &config);
        if let Some(answer) = self.cache.get(&key) {
            return Some(answer.clone());
        }
        if let Some(failed) = self.failed_at.get(&key)
            && failed.elapsed() < DSH_WORKER_FAILURE_RETRY
        {
            return None;
        }
        match self.ask(&worker, &node, &config).await {
            Ok(providers) => {
                self.failed_at.remove(&key);
                self.cache.insert(key, providers.clone());
                Some(providers)
            }
            Err(()) => {
                self.failed_at.insert(key, Instant::now());
                None
            }
        }
    }

    fn ensure_process(&mut self, worker: &Path, node: &std::ffi::OsStr) -> bool {
        if let Some(process) = self.process.as_mut() {
            if matches!(process.child.try_wait(), Ok(None)) {
                return true;
            }
            self.process = None;
        }
        if !dsh_worker_available(worker) {
            return false;
        }
        let Ok(mut child) = tokio::process::Command::new(node)
            .arg(worker)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            return false;
        };
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return false;
        };
        self.process = Some(DshWorkerProcess {
            child,
            stdin,
            stdout: tokio::io::BufReader::new(stdout),
        });
        true
    }

    async fn stop_process(&mut self) {
        if let Some(DshWorkerProcess {
            mut child,
            stdin,
            stdout,
        }) = self.process.take()
        {
            drop(stdin);
            drop(stdout);
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.start_kill();
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        }
    }

    async fn ask(
        &mut self,
        worker: &Path,
        node: &std::ffi::OsStr,
        config: &Value,
    ) -> Result<Vec<Value>, ()> {
        #[cfg(test)]
        {
            self.attempts += 1;
        }
        if !self.ensure_process(worker, node) {
            return Err(());
        }
        let Ok(mut request) = serde_json::to_string(&json!({"config": config})) else {
            return Err(());
        };
        request.push('\n');
        let wrote = {
            use tokio::io::AsyncWriteExt;
            let process = self.process.as_mut().expect("worker process");
            match process.stdin.write_all(request.as_bytes()).await {
                Ok(()) => process.stdin.flush().await.is_ok(),
                Err(_) => false,
            }
        };
        if !wrote {
            self.stop_process().await;
            return Err(());
        }
        let mut response = String::new();
        let read = {
            let process = self.process.as_mut().expect("worker process");
            tokio::time::timeout(
                DSH_WORKER_CALL_TIMEOUT,
                tokio::io::AsyncBufReadExt::read_line(&mut process.stdout, &mut response),
            )
            .await
        };
        match read {
            Ok(Ok(_)) if response.ends_with('\n') => {}
            _ => {
                self.stop_process().await;
                return Err(());
            }
        }
        let Ok(payload) = serde_json::from_str::<Value>(&response) else {
            return Err(());
        };
        if !payload.is_object() {
            return Err(());
        }
        if payload.get("source").and_then(Value::as_str) == Some("unavailable") {
            return Err(());
        }
        let Some(rows) = payload.get("providers").and_then(Value::as_array) else {
            return Err(());
        };
        Ok(rows.iter().filter(|row| row.is_object()).cloned().collect())
    }
}

async fn dsh_provider_rows_from(
    worker: PathBuf,
    node: std::ffi::OsString,
    config: Value,
) -> Option<Vec<Value>> {
    DSH_WORKER.lock().await.chain(worker, node, config).await
}

fn helper_path() -> Option<PathBuf> {
    if let Some(path) =
        std::env::var_os("YOUNG_ROUTER_VISION_HELPER").filter(|path| !path.is_empty())
    {
        return Some(PathBuf::from(path));
    }
    if let Some(root) = std::env::var_os("YOUNG_ROUTER_CORE_ROOT").filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(root).join("bin/vision_ocr"));
    }
    let executable = std::env::current_exe().ok()?;
    let parent = executable.parent()?;
    [
        parent.join("bin/vision_ocr"),
        parent.join("../Resources/Core/bin/vision_ocr"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

fn media_type(reference: &str, path: &Path) -> &'static str {
    let hint = reference
        .strip_prefix("data:")
        .and_then(|s| s.split([';', ',']).next())
        .or_else(|| path.extension().and_then(|s| s.to_str()))
        .unwrap_or("png")
        .to_ascii_lowercase();
    match hint.as_str() {
        "image/jpeg" | "jpg" | "jpeg" => "jpg",
        "image/webp" | "webp" => "webp",
        "image/gif" | "gif" => "gif",
        "image/bmp" | "bmp" => "bmp",
        "image/tiff" | "tif" | "tiff" => "tiff",
        _ => "png",
    }
}

async fn local_ocr(
    client: &reqwest::Client,
    reference: &str,
    format: &str,
    timeout: Duration,
    helper: &Path,
) -> String {
    if !helper.is_file() {
        return String::new();
    }
    let loaded = if let Some((_, encoded)) = reference
        .strip_prefix("data:")
        .and_then(|s| s.split_once(";base64,"))
    {
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded).ok()
    } else if reference.starts_with("http://") || reference.starts_with("https://") {
        match client.get(reference).timeout(timeout).send().await.ok() {
            Some(response) if response.status().is_success() => {
                response.bytes().await.ok().map(|bytes| bytes.to_vec())
            }
            _ => None,
        }
    } else {
        tokio::fs::read(reference).await.ok()
    };
    let Some(bytes) = loaded.filter(|bytes| !bytes.is_empty()) else {
        return String::new();
    };
    let Ok(mut file) = tempfile::Builder::new()
        .suffix(&format!(".{}", media_type(reference, Path::new(reference))))
        .tempfile()
    else {
        return String::new();
    };
    use std::io::Write;
    if file.write_all(&bytes).is_err() {
        return String::new();
    }
    let path = file.into_temp_path();
    let helper = helper.to_owned();
    let path_arg = path.to_path_buf();
    let format = if format == "detailed" {
        "detailed"
    } else {
        "compact"
    };
    let result = tokio::task::spawn_blocking(move || {
        Command::new(helper)
            .arg("--format")
            .arg(format)
            .arg(path_arg)
            .output()
    });
    match tokio::time::timeout(timeout, result).await {
        Ok(Ok(Ok(output))) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        _ => String::new(),
    }
}

fn router_timeout(settings: &crate::runtime::Runtime, config: &Value) -> f64 {
    const TIMEOUT: &str = "YOUNG_ROUTER_DSH_VISION_ROUTER_TIMEOUT_SECONDS";
    let direct = settings
        .get(TIMEOUT)
        .filter(|value| direct_override(value))
        .or_else(|| {
            std::env::var(TIMEOUT)
                .ok()
                .filter(|value| direct_override(value))
        });
    router_timeout_from(direct.as_deref(), config)
}

fn router_timeout_from(direct: Option<&str>, config: &Value) -> f64 {
    match direct {
        Some(raw) => env_float(&raw, 45.0, 0.001),
        None => {
            let configured = config_float(&config["timeoutSeconds"], 0.0, 0.001, 600.0);
            if configured > 0.0 { configured } else { 45.0 }
        }
    }
}

fn router_max_tokens(settings: &crate::runtime::Runtime, config: &Value) -> u64 {
    const MAX_TOKENS: &str = "YOUNG_ROUTER_DSH_VISION_ROUTER_MAX_TOKENS";
    let direct = settings
        .get(MAX_TOKENS)
        .filter(|value| direct_override(value))
        .or_else(|| {
            std::env::var(MAX_TOKENS)
                .ok()
                .filter(|value| direct_override(value))
        });
    router_max_tokens_from(direct.as_deref(), config)
}

fn router_max_tokens_from(direct: Option<&str>, config: &Value) -> u64 {
    match direct {
        Some(raw) => env_float(&raw, 4096.0, 1.0).min(32768.0) as u64,
        None => config_int(&config["maxTokens"], 4096, 1, 32768) as u64,
    }
}

pub async fn rewrite(
    client: &reqwest::Client,
    settings: &crate::runtime::Runtime,
    body: &Value,
    wire: Wire,
) -> Option<Value> {
    const CONFIG: &str = "YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON";
    let raw = std::env::var(CONFIG)
        .ok()
        .filter(|raw| !raw.trim().is_empty())
        .or_else(|| settings.get(CONFIG))?;
    let config = serde_json::from_str::<Value>(&raw)
        .ok()
        .filter(Value::is_object)?;
    let quick_enabled = settings.get("YOUNG_ROUTER_DSH_VISION_ROUTER_ENABLED");
    let enabled = match quick_enabled.as_deref() {
        Some("on") => true,
        Some("off") => false,
        _ => {
            boolean("YOUNG_ROUTER_DSH_VISION_ROUTER_ENABLED").unwrap_or(config["enabled"] != false)
        }
    };
    if !enabled {
        return None;
    }
    let quick_backend = settings.get("YOUNG_ROUTER_DSH_VISION_ROUTER_BACKEND");
    let mut backend = quick_backend
        .filter(|s| !s.eq_ignore_ascii_case("inherit"))
        .or_else(|| {
            std::env::var("YOUNG_ROUTER_DSH_VISION_ROUTER_BACKEND")
                .ok()
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("inherit"))
        })
        .unwrap_or_else(|| config["backend"].as_str().unwrap_or("auto").to_owned());
    backend = backend.trim().to_ascii_lowercase();
    if !matches!(backend.as_str(), "auto" | "api" | "local" | "off") {
        backend = "auto".to_owned();
    }
    if backend == "off" {
        return None;
    }
    let mut images = Vec::new();
    let mut texts = Vec::new();
    collect(&body["input"], &mut images, &mut texts);
    collect(&body["messages"], &mut images, &mut texts);
    if images.is_empty() {
        return None;
    }
    let mut prompt = config["prompt"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(PROMPT)
        .to_owned();
    if !texts.is_empty() {
        let joined = texts
            .iter()
            .rev()
            .take(8)
            .rev()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let tail: String = joined
            .chars()
            .rev()
            .take(4000)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        prompt.push_str(&format!("\n\nUser request:\n{tail}"));
    }
    let timeout = router_timeout(settings, &config);
    let max_tokens = router_max_tokens(settings, &config);
    let free_fallback = match settings
        .get("YOUNG_ROUTER_DSH_VISION_ROUTER_FREE_FALLBACK")
        .as_deref()
    {
        Some("on") => true,
        Some("off") => false,
        _ => boolean("YOUNG_ROUTER_DSH_VISION_ROUTER_FREE_FALLBACK")
            .unwrap_or(config["freeFallback"] != false),
    };
    let mut upstream_config = worker_config_document(&config, &backend, free_fallback);
    for (field, key) in [
        (
            "localOllama",
            "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_OLLAMA_ENABLED",
        ),
        (
            "localLmStudio",
            "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_LM_STUDIO_ENABLED",
        ),
    ] {
        if let Some(value) = settings.get(key) {
            upstream_config[field]["enabled"] = (value == "on").into();
        }
    }
    let providers = dsh_provider_rows(upstream_config)
        .await
        .unwrap_or_else(|| provider_rows(&config, &backend, free_fallback, settings));
    let local_format = match config["localFormat"]
        .as_str()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("detailed") => "detailed",
        _ => "compact",
    };
    let helper = if backend != "api" {
        helper_path()
    } else {
        None
    };
    let mut descriptions = Vec::new();
    for image in images {
        let mut description = String::new();
        for row in &providers {
            let Some(base) = row["baseURL"]
                .as_str()
                .or_else(|| row["baseUrl"].as_str())
                .or_else(|| row["base_url"].as_str())
                .or_else(|| row["api_base"].as_str())
                .filter(|s| !s.trim().is_empty())
            else {
                continue;
            };
            let Some(model) = row["model"].as_str().filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let anthropic = row["format"]
                .as_str()
                .or_else(|| row["protocol"].as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("anthropic"));
            let key = row["apiKeyEnv"]
                .as_str()
                .or_else(|| row["api_key_env"].as_str())
                .and_then(|name| std::env::var(name).ok())
                .unwrap_or_else(|| {
                    row["api_key"]
                        .as_str()
                        .or_else(|| row["apiKey"].as_str())
                        .unwrap_or_default()
                        .to_owned()
                });
            let budget = row["maxTokens"]
                .as_u64()
                .or_else(|| row["max_tokens"].as_u64())
                .filter(|n| *n > 0 && *n <= 32768)
                .unwrap_or(max_tokens);
            let image_part = if anthropic {
                if let Some((head, data)) = image
                    .strip_prefix("data:")
                    .and_then(|s| s.split_once(";base64,"))
                {
                    json!({"type":"image","source":{"type":"base64","media_type":head,"data":data}})
                } else {
                    json!({"type":"image","source":{"type":"url","url":image}})
                }
            } else {
                json!({"type":"image_url","image_url":{"url":image}})
            };
            let mut payload = json!({"model":model,"max_tokens":budget,"messages":[{"role":"user","content":[{"type":"text","text":prompt},image_part]}]});
            if let Some(system) = row["system"].as_str().filter(|s| !s.trim().is_empty()) {
                if anthropic {
                    payload["system"] = system.into();
                } else {
                    payload["messages"]
                        .as_array_mut()
                        .unwrap()
                        .insert(0, json!({"role":"system","content":system}));
                }
            }
            if let Some(value) = row["temperature"]
                .as_f64()
                .filter(|v| (0.0..=2.0).contains(v))
            {
                payload["temperature"] = value.into();
            }
            if let Some(value) = row["top_p"]
                .as_f64()
                .or_else(|| row["topP"].as_f64())
                .filter(|v| (0.0..=1.0).contains(v))
            {
                payload["top_p"] = value.into();
            }
            if !anthropic
                && let Some(value) = row["reasoningEffort"]
                    .as_str()
                    .or_else(|| row["reasoning_effort"].as_str())
                    .filter(|s| matches!(*s, "none" | "low" | "medium" | "high" | "max"))
            {
                payload["reasoning_effort"] = value.into();
            }
            let endpoint = if anthropic {
                Wire::Messages.endpoint(base)
            } else {
                Wire::Chat.endpoint(base)
            };
            let mut request = client
                .post(endpoint)
                .json(&payload)
                .timeout(Duration::from_secs_f64(timeout));
            if anthropic {
                request = request.header("anthropic-version", "2023-06-01");
                if !key.is_empty() {
                    request = request.header("x-api-key", key);
                }
            } else if !key.is_empty() {
                request = request.bearer_auth(key);
            }
            let Ok(response) = request.send().await else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            let Ok(value) = response.json::<Value>().await else {
                continue;
            };
            description = if anthropic {
                value["content"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default()
            } else {
                let content = &value["choices"][0]["message"]["content"];
                content
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| {
                        content.as_array().map(|items| {
                            items
                                .iter()
                                .filter_map(|item| item["text"].as_str())
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                    })
                    .or_else(|| value["choices"][0]["text"].as_str().map(str::to_owned))
                    .unwrap_or_default()
            };
            if !description.trim().is_empty() {
                break;
            }
        }
        if description.trim().is_empty()
            && let Some(helper) = &helper
        {
            description = local_ocr(
                client,
                &image,
                local_format,
                Duration::from_secs_f64(timeout),
                helper,
            )
            .await;
        }
        descriptions.push(description);
    }
    if descriptions.iter().all(|s| s.trim().is_empty()) {
        return None;
    }
    let mut context = PREFIX.to_owned();
    for (i, description) in descriptions.iter().enumerate() {
        context.push_str(&format!(
            "\n\nImage {}:\n{}",
            i + 1,
            if description.trim().is_empty() {
                "[no description returned]"
            } else {
                description.trim()
            }
        ));
    }
    let mut output = body.clone();
    if wire == Wire::Responses {
        let input = &mut output["input"];
        strip_images(input);
        match input {
            Value::Array(items) => {
                items.push(json!({"role":"user","content":[{"type":"input_text","text":context}]}))
            }
            Value::String(s) => {
                s.push_str("\n\n");
                s.push_str(&context);
            }
            Value::Null => {
                *input = json!([{"role":"user","content":[{"type":"input_text","text":context}]}])
            }
            _ => {
                let previous = input.take();
                *input = json!([previous,{"role":"user","content":[{"type":"input_text","text":context}]}]);
            }
        }
    } else {
        let messages = &mut output["messages"];
        strip_images(messages);
        if !messages.is_array() {
            *messages = json!([]);
        }
        messages
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":context}));
    }
    if let Some(object) = output.as_object_mut() {
        for key in ["litellm_metadata", "metadata"] {
            if let Some(metadata) = object.get_mut(key).and_then(Value::as_object_mut) {
                metadata.insert("dsh_vision_router_attempted".into(), true.into());
            }
        }
        if !object.get("litellm_metadata").is_some_and(Value::is_object) {
            object.insert(
                "litellm_metadata".into(),
                json!({"dsh_vision_router_attempted": true}),
            );
        }
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::{
        DshWorkerState, append_pair, config_float, config_int, direct_override,
        dsh_provider_rows_from, dsh_worker_cache_key, env_float, provider_rows, rewrite,
        router_max_tokens, router_max_tokens_from, router_timeout, router_timeout_from,
        worker_config_document,
    };
    use crate::{runtime::Runtime, wire::Wire};
    use serde_json::{Value, json};
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn dsh_worker_uses_the_staged_upstream_provider_chain() {
        let Ok(node) = std::process::Command::new("node").arg("--version").output() else {
            return;
        };
        assert!(node.status.success());
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("dsh-vision-router/lib");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            root.path().join("dsh-vision-router/package.json"),
            r#"{"type":"module"}"#,
        )
        .unwrap();
        std::fs::write(
            package.join("core-primitives.js"),
            "export function httpProvidersOf(c){ return [{name:'fixture-upstream',baseURL:'https://fixture.invalid/v1',model:c.model,maxTokens:321}]; } export function localOllamaProvidersOf(){ return []; } export function localLmStudioProvidersOf(){ return []; }",
        ).unwrap();
        let worker = root.path().join("dsh_vision_worker.mjs");
        std::fs::write(&worker, include_str!("../dsh_vision_worker.mjs")).unwrap();
        let rows = dsh_provider_rows_from(
            worker,
            "node".into(),
            json!({"backend":"api","freeFallback":true,"model":"vision-fixture-7"}),
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "fixture-upstream");
        assert_eq!(rows[0]["base_url"], "https://fixture.invalid/v1");
        assert_eq!(rows[0]["model"], "vision-fixture-7");
        assert_eq!(rows[0]["max_tokens"], 321);
        super::DSH_WORKER.lock().await.stop_process().await;
    }

    #[test]
    fn private_dsh_pairs_are_skipped_and_portable_http_pairs_expand_in_order() {
        let mut rows = Vec::new();
        append_pair(
            &mut rows,
            &json!({"provider":"vision-http","model":"local-ollama/qwen2.5vl"}),
        );
        assert!(rows.is_empty());
        append_pair(
            &mut rows,
            &json!({"provider":"vision-http","model":"ovh/primary","fallbacks":["ovh/backup"]}),
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0]["baseURL"],
            "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1"
        );
        assert_eq!(rows[0]["model"], "primary");
        assert_eq!(rows[1]["model"], "backup");
    }

    #[test]
    fn a_compact_single_provider_reaches_the_worker_document() {
        let document = worker_config_document(
            &json!({"backend":"api","provider":"ovh","model":"ovh/Qwen3.5-397B-A17B"}),
            "api",
            true,
        );
        let rows = document["httpProviders"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["baseURL"],
            "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1"
        );
        assert_eq!(rows[0]["model"], "Qwen3.5-397B-A17B");

        let provider = json!({"baseURL":"https://vision.example/v1","model":"vision-model"});
        let document = worker_config_document(
            &json!({"backend":"api","provider":provider.clone()}),
            "api",
            true,
        );
        assert_eq!(document["httpProviders"][0], provider);
    }

    #[test]
    fn an_empty_staged_url_is_never_sent_to_the_default_endpoint() {
        let config =
            json!({"providers":[{"baseURL":"","model":"private-adapter"}],"freeFallback":false});
        let rows = provider_rows(
            &config,
            "api",
            false,
            &Runtime::open(std::path::Path::new(
                "/nonexistent/young-router-runtime-test",
            ))
            .unwrap(),
        );
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn fallback_rewrites_images_to_text_context_using_the_configured_http_provider() {
        let dir = tempfile::tempdir().unwrap();
        let config = json!({
            "enabled": true,
            "backend": "api",
            "freeFallback": false,
            "prompt": "Read every visible label.",
            "httpProviders": [{"baseURL":"__URL__","model":"vision-model","maxTokens":77}]
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let config = config
            .to_string()
            .replace("__URL__", &format!("http://{address}/v1"));
        std::fs::write(
            dir.path().join("runtime-settings.env"),
            format!("YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON={config}\n"),
        )
        .unwrap();
        let settings = Runtime::open(dir.path()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let body_start = loop {
                let count = socket.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..count]);
                if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..body_start]);
            let length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|s| s.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while request.len() < body_start + length {
                let count = socket.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..count]);
            }
            let body: Value =
                serde_json::from_slice(&request[body_start..body_start + length]).unwrap();
            assert_eq!(body["model"], "vision-model");
            assert_eq!(body["max_tokens"], 77);
            assert_eq!(
                body["messages"][0]["content"][0]["text"],
                "Read every visible label.\n\nUser request:\nWhat does this screenshot say?"
            );
            let output =
                br#"{"choices":[{"message":{"content":"A blue button labelled Continue."}}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                output.len()
            );
            socket.write_all(response.as_bytes()).unwrap();
            socket.write_all(output).unwrap();
        });
        let body = json!({
            "model":"text-model",
            "input":[{"role":"user","content":[
                {"type":"input_text","text":"What does this screenshot say?"},
                {"type":"input_image","image_url":"data:image/png;base64,cG5n"}
            ]}]
        });
        let rewritten = rewrite(&reqwest::Client::new(), &settings, &body, Wire::Responses)
            .await
            .expect("configured vision fallback should return text context");
        assert_eq!(
            rewritten["litellm_metadata"]["dsh_vision_router_attempted"],
            true
        );
        assert_eq!(
            rewritten["input"][0]["content"].as_array().unwrap().len(),
            1
        );
        assert_eq!(rewritten["input"][1]["role"], "user");
        assert!(
            rewritten["input"][1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("A blue button labelled Continue.")
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn anthropic_provider_receives_base64_image_and_system_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let config = json!({
            "enabled": true,
            "backend": "api",
            "freeFallback": false,
            "httpProviders": [{"baseURL":format!("http://{address}"),"model":"claude-test","format":"anthropic","api_key":"secret","system":"OCR only."}]
        });
        std::fs::write(
            dir.path().join("runtime-settings.env"),
            format!("YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON={}\n", config),
        )
        .unwrap();
        let settings = Runtime::open(dir.path()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let body_start = loop {
                let count = socket.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..count]);
                if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..body_start]).to_ascii_lowercase();
            assert!(headers.contains("post /v1/messages"));
            assert!(headers.contains("x-api-key: secret"));
            let length = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .and_then(|s| s.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while request.len() < body_start + length {
                let count = socket.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..count]);
            }
            let body: Value =
                serde_json::from_slice(&request[body_start..body_start + length]).unwrap();
            assert_eq!(body["model"], "claude-test");
            assert_eq!(body["system"], "OCR only.");
            assert_eq!(body["messages"][0]["content"][1]["source"]["data"], "cG5n");
            let output = br#"{"content":[{"type":"text","text":"button says Go"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                output.len()
            );
            socket.write_all(response.as_bytes()).unwrap();
            socket.write_all(output).unwrap();
        });
        let body = json!({
            "model":"text-model",
            "input":[{"role":"user","content":[
                {"type":"input_text","text":"Read the image."},
                {"type":"input_image","image_url":"data:image/png;base64,cG5n"}
            ]}]
        });
        let rewritten = rewrite(&reqwest::Client::new(), &settings, &body, Wire::Responses)
            .await
            .expect("Anthropic vision provider should generate replacement text");
        assert!(
            rewritten["input"][1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("button says Go")
        );
        server.join().unwrap();
    }

    #[test]
    fn vision_direct_overrides_use_the_original_float_and_config_rules() {
        assert!(direct_override("123"));
        assert!(direct_override(" 12.5 "));
        assert!(!direct_override(""));
        assert!(!direct_override("  "));
        assert!(!direct_override("inherit"));
        assert!(!direct_override(" AUTO "));
        assert_eq!(env_float("123.9", 4096.0, 1.0), 123.9);
        assert_eq!(env_float("0.5", 4096.0, 1.0), 4096.0);
        assert_eq!(env_float("nope", 4096.0, 1.0), 4096.0);
        assert_eq!(env_float(" 7 ", 4096.0, 1.0), 7.0);
        assert_eq!(env_float("0.0005", 45.0, 0.001), 45.0);
        assert_eq!(env_float("1e3", 45.0, 0.001), 1000.0);
        assert_eq!(config_float(&json!("0.25"), 0.0, 0.001, 600.0), 0.25);
        assert_eq!(config_float(&json!(0.25), 0.0, 0.001, 600.0), 0.25);
        assert_eq!(config_float(&json!(601), 0.0, 0.001, 600.0), 0.0);
        assert_eq!(config_float(&json!(true), 0.0, 0.001, 600.0), 0.0);
        assert_eq!(config_int(&json!(123.9), 4096, 1, 32768), 123);
        assert_eq!(config_int(&json!("123"), 4096, 1, 32768), 123);
        assert_eq!(config_int(&json!("123.5"), 4096, 1, 32768), 4096);
        assert_eq!(config_int(&json!(0), 4096, 1, 32768), 4096);
        assert_eq!(config_int(&json!(32769), 4096, 1, 32768), 4096);
        assert_eq!(config_int(&json!(true), 4096, 1, 32768), 4096);
    }

    #[test]
    fn router_timeout_and_max_tokens_follow_the_configured_documents() {
        assert_eq!(router_timeout_from(None, &json!({})), 45.0);
        assert_eq!(
            router_timeout_from(None, &json!({"timeoutSeconds": 0.5})),
            0.5
        );
        assert_eq!(
            router_timeout_from(None, &json!({"timeoutSeconds": 601})),
            45.0
        );
        assert_eq!(
            router_timeout_from(None, &json!({"timeoutSeconds": "0.25"})),
            0.25
        );
        assert_eq!(router_timeout_from(Some("123.9"), &json!({})), 123.9);
        assert_eq!(router_timeout_from(Some("0.0005"), &json!({})), 45.0);
        assert_eq!(router_timeout_from(Some("nope"), &json!({})), 45.0);
        assert_eq!(router_timeout_from(Some("1e2"), &json!({})), 100.0);
        assert_eq!(
            router_timeout_from(Some("0"), &json!({"timeoutSeconds": 10})),
            45.0
        );
        assert_eq!(router_max_tokens_from(None, &json!({})), 4096);
        assert_eq!(
            router_max_tokens_from(None, &json!({"maxTokens": 123.9})),
            123
        );
        assert_eq!(
            router_max_tokens_from(None, &json!({"maxTokens": "123"})),
            123
        );
        assert_eq!(
            router_max_tokens_from(None, &json!({"maxTokens": "123.5"})),
            4096
        );
        assert_eq!(
            router_max_tokens_from(None, &json!({"maxTokens": 32769})),
            4096
        );
        assert_eq!(router_max_tokens_from(Some("123.9"), &json!({})), 123);
        assert_eq!(router_max_tokens_from(Some("0.5"), &json!({})), 4096);
        assert_eq!(router_max_tokens_from(Some("40000"), &json!({})), 32768);
        assert_eq!(
            router_max_tokens_from(Some("100000"), &json!({"maxTokens": 500})),
            32768
        );
        assert_eq!(router_max_tokens_from(Some("-3"), &json!({})), 4096);
    }

    #[test]
    fn quick_vision_number_settings_win_over_the_config_document() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("runtime-settings.env"),
            "YOUNG_ROUTER_DSH_VISION_ROUTER_TIMEOUT_SECONDS=2\nYOUNG_ROUTER_DSH_VISION_ROUTER_MAX_TOKENS=77\n",
        )
        .unwrap();
        let settings = Runtime::open(dir.path()).unwrap();
        assert_eq!(
            router_timeout(&settings, &json!({"timeoutSeconds": 0.5})),
            2.0
        );
        assert_eq!(router_max_tokens(&settings, &json!({"maxTokens": 500})), 77);
    }

    async fn shell_worker(root: &std::path::Path, response: &str) -> std::path::PathBuf {
        let package = root.join("dsh-vision-router/lib");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("core-primitives.js"), "").unwrap();
        let worker = root.join("dsh_vision_worker.mjs");
        std::fs::write(
            &worker,
            format!("#!/bin/sh\nwhile IFS= read -r line; do echo '{response}'; done\n"),
        )
        .unwrap();
        worker
    }

    #[tokio::test]
    async fn the_worker_answer_is_cached_and_the_process_is_reused() {
        let root = tempfile::tempdir().unwrap();
        let worker = shell_worker(
            root.path(),
            "{\"source\":\"upstream\",\"providers\":[{\"model\":\"fixture\"}]}",
        )
        .await;
        let mut state = DshWorkerState::default();
        let first = state
            .chain(
                worker.clone(),
                "/bin/sh".into(),
                json!({"backend":"api","tag":"first"}),
            )
            .await
            .unwrap();
        assert_eq!(first[0]["model"], "fixture");
        let pid = state.process.as_ref().unwrap().child.id();
        let second = state
            .chain(
                worker.clone(),
                "/bin/sh".into(),
                json!({"backend":"api","tag":"second"}),
            )
            .await
            .unwrap();
        assert_eq!(second[0]["model"], "fixture");
        assert_eq!(state.attempts, 2);
        assert_eq!(state.process.as_ref().unwrap().child.id(), pid);
        assert!(
            state
                .chain(
                    worker.clone(),
                    "/bin/sh".into(),
                    json!({"backend":"api","tag":"first"}),
                )
                .await
                .is_some()
        );
        assert_eq!(state.attempts, 2);
        state.stop_process().await;
    }

    #[tokio::test]
    async fn a_failed_worker_ask_is_remembered_for_thirty_seconds_then_retried() {
        let root = tempfile::tempdir().unwrap();
        let worker = root.path().join("dsh_vision_worker.mjs");
        let config = json!({"backend":"off"});
        let mut state = DshWorkerState::default();
        assert!(
            state
                .chain(worker.clone(), "/bin/sh".into(), config.clone())
                .await
                .is_none()
        );
        assert_eq!(state.attempts, 1);
        assert!(
            state
                .chain(worker.clone(), "/bin/sh".into(), config.clone())
                .await
                .is_none()
        );
        assert_eq!(state.attempts, 1);
        let key = dsh_worker_cache_key(&worker, &config);
        assert!(state.failed_at.contains_key(&key));
        state
            .failed_at
            .insert(key, Instant::now() - Duration::from_secs(31));
        let worker = shell_worker(root.path(), "{\"source\":\"upstream\",\"providers\":[]}").await;
        let answer = state
            .chain(worker.clone(), "/bin/sh".into(), config.clone())
            .await;
        assert_eq!(answer, Some(vec![]));
        assert_eq!(state.attempts, 2);
        assert!(
            state
                .chain(worker, "/bin/sh".into(), config)
                .await
                .is_some()
        );
        assert_eq!(state.attempts, 2);
        state.stop_process().await;
    }

    #[tokio::test]
    async fn a_worker_without_the_staged_package_is_unavailable() {
        let root = tempfile::tempdir().unwrap();
        let worker = root.path().join("dsh_vision_worker.mjs");
        std::fs::write(&worker, "#!/bin/sh\n").unwrap();
        let mut state = DshWorkerState::default();
        assert!(
            state
                .chain(worker, "/bin/sh".into(), json!({"backend":"api"}))
                .await
                .is_none()
        );
        assert_eq!(state.attempts, 1);
    }

    #[tokio::test]
    async fn a_dead_worker_process_is_restarted_for_the_next_config() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("dsh-vision-router/lib");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("core-primitives.js"), "").unwrap();
        let worker = root.path().join("dsh_vision_worker.mjs");
        std::fs::write(
            &worker,
            "#!/bin/sh\nIFS= read -r line\necho '{\"source\":\"upstream\",\"providers\":[{\"model\":\"once\"}]}'\nexit 0\n",
        )
        .unwrap();
        let mut state = DshWorkerState::default();
        let first = state
            .chain(worker.clone(), "/bin/sh".into(), json!({"tag":"one"}))
            .await
            .unwrap();
        assert_eq!(first[0]["model"], "once");
        state.process.as_mut().unwrap().child.wait().await.unwrap();
        let second = state
            .chain(worker.clone(), "/bin/sh".into(), json!({"tag":"two"}))
            .await
            .unwrap();
        assert_eq!(second[0]["model"], "once");
        assert_eq!(state.attempts, 2);
        state.stop_process().await;
    }
}
