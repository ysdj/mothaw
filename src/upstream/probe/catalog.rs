use super::*;
use crate::config::text;
use crate::model_capabilities::{catalog_capabilities, codex_persistent_declaration};
use crate::model_contexts::{
    image_metadata_from_payload, listing_image_metadata, remember_listing_generators,
    video_from_payload,
};
use regex::Regex;
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::OnceLock,
};

const MAX_MODEL_LIST_BYTES: usize = 2 * 1024 * 1024;
const MAX_MODEL_CANDIDATES: usize = 256;
const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(15);
const BROWSER_ACCEPT_LANGUAGE: &str = "zh-CN,zh;q=0.9,en;q=0.8";
const IMAGE_PROTOCOL: &str = "openai/images";
const VIDEO_PROTOCOL: &str = "openai/videos";
const MODEL_PROTOCOLS: &[&str] = &[LIST];
const TASK_PROTOCOLS: &[&str] = &[IMAGE_PROTOCOL, VIDEO_PROTOCOL];
const TASK_PROBE_PATH: &str = "/__young_router_protocol_probe__";

fn resolve(value: &str) -> Result<String, Failure> {
    match value.strip_prefix("os.environ/") {
        Some(name) => std::env::var(name)
            .map_err(|_| ("invalid_config", "Provider credential is unavailable")),
        None => Ok(value.to_owned()),
    }
}

#[derive(Clone, Default)]
struct Listing {
    models: Vec<String>,
    windows: BTreeMap<String, u64>,
    capabilities: BTreeMap<String, serde_json::Map<String, Value>>,
    video_models: Vec<String>,
    image_models: Vec<String>,
}

struct Outcome {
    available: bool,
    attempts: Option<u64>,
    detail: &'static str,
    timed_out: bool,
    listing: Listing,
}

fn failure(detail: &'static str, timed_out: bool) -> Outcome {
    Outcome {
        available: false,
        attempts: Some(1),
        detail,
        timed_out,
        listing: Listing::default(),
    }
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn listing_window(item: &Value) -> Option<u64> {
    let limits = item.get("limit");
    [
        item.get("context_window"),
        item.get("contextWindow"),
        item.get("context_length"),
        item.get("max_input_tokens"),
        limits.and_then(|value| value.get("context")),
        limits.and_then(|value| value.get("input")),
    ]
    .into_iter()
    .flatten()
    .find_map(crate::providers::positive_int)
}

fn model_catalog(body: &[u8]) -> Option<Listing> {
    let payload: Value = serde_json::from_slice(body).ok()?;
    payload.as_object()?;
    if payload.get("error").is_some_and(json_truthy) || payload["success"] == false {
        return None;
    }
    let data = payload["data"].as_array()?;
    let mut listing = Listing::default();
    let mut seen = HashSet::new();
    for item in data {
        let value = match item {
            Value::Object(object) => object.get("id").and_then(Value::as_str),
            Value::String(value) => Some(value.as_str()),
            _ => None,
        };
        let Some(candidate) = value.map(str::trim).filter(|candidate| {
            !candidate.is_empty()
                && candidate.chars().count() <= 256
                && !candidate.chars().any(|character| (character as u32) < 32)
        }) else {
            continue;
        };
        if let Some(window) = listing_window(item) {
            listing
                .windows
                .entry(candidate.to_owned())
                .or_insert(window);
        }
        if item.is_object() {
            if video_from_payload(item) {
                listing.video_models.push(candidate.to_owned());
            }
            let mut metadata = catalog_capabilities(item);
            if let Some(image) = image_metadata_from_payload(item) {
                metadata.insert("image_model_metadata".into(), image);
            }
            if !metadata.is_empty() {
                let existing = listing
                    .capabilities
                    .entry(candidate.to_owned())
                    .or_default();
                for (key, parsed) in metadata {
                    existing.entry(key).or_insert(parsed);
                }
            }
        }
        if !seen.insert(candidate.to_owned()) {
            continue;
        }
        listing.models.push(candidate.to_owned());
        if listing.models.len() >= MAX_MODEL_CANDIDATES {
            break;
        }
    }
    if !data.is_empty() && listing.models.is_empty() {
        return None;
    }
    Some(listing)
}

fn anthropic_base(parsed: &reqwest::Url) -> bool {
    crate::providers::base_api_surface(parsed.as_str()) == Some("anthropic")
}

enum CatalogAuth {
    None,
    Bearer(String),
    Anthropic(String),
    Card(String),
}

impl CatalogAuth {
    fn apply(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self {
            Self::None => request,
            Self::Bearer(key) => request.bearer_auth(key),
            Self::Anthropic(key) => request
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01"),
            Self::Card(key) => request.header("X-Card-Key", key),
        }
    }

    fn is_card(&self) -> bool {
        matches!(self, Self::Card(_))
    }
}

struct CatalogTarget {
    endpoint: String,
    auth: CatalogAuth,
    protocols: &'static [&'static str],
}

enum TargetSelection {
    Request(CatalogTarget),
    TaskCredentialRequired,
}

fn documentation_url(tasks: &str) -> Option<String> {
    tasks
        .strip_suffix("/mnmx/api/v1/tasks")
        .map(|prefix| format!("{prefix}/susu/"))
}

fn normalized_api_base(value: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(value.trim()) else {
        return value.trim().trim_end_matches('/').to_owned();
    };
    let mut parts: Vec<String> = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    let suffixes: &[&[&str]] = &[
        &["v1", "chat", "completions"],
        &["v1", "images", "generations"],
        &["v1", "completions"],
        &["v1", "responses"],
        &["v1", "messages"],
        &["v1", "models"],
        &["chat", "completions"],
        &["images", "generations"],
        &["completions"],
        &["responses"],
        &["messages"],
        &["models"],
    ];
    if let Some(length) = suffixes.iter().find_map(|suffix| {
        (parts.len() >= suffix.len()
            && parts[parts.len() - suffix.len()..]
                .iter()
                .map(|part| part.to_ascii_lowercase())
                .eq(suffix.iter().map(|part| (*part).to_owned())))
        .then_some(suffix.len())
    }) {
        parts.truncate(parts.len() - length);
    } else {
        let last = parts.last().map(|part| part.to_ascii_lowercase());
        if !matches!(last.as_deref(), Some("v1" | "anthropic" | "openai")) {
            parts.push("v1".into());
        }
    }
    if let Ok(mut segments) = url.path_segments_mut() {
        segments.clear().extend(parts.iter().map(String::as_str));
    }
    url.to_string().trim_end_matches('/').to_owned()
}

fn task_service_root(value: &str) -> String {
    let normalized = normalized_api_base(value);
    normalized
        .strip_suffix("/v1")
        .unwrap_or(&normalized)
        .trim_end_matches('/')
        .to_owned()
}

fn select_target(base: &str, parsed: &reqwest::Url, credential: &str) -> TargetSelection {
    if let Some(tasks) = crate::gateway::tasks::tasks_url(&task_service_root(base)) {
        if credential.is_empty() {
            return TargetSelection::TaskCredentialRequired;
        }
        let (endpoint, auth) = match documentation_url(&tasks) {
            Some(documentation) => (documentation, CatalogAuth::None),
            None => (
                format!("{tasks}{TASK_PROBE_PATH}"),
                CatalogAuth::Card(credential.to_owned()),
            ),
        };
        return TargetSelection::Request(CatalogTarget {
            endpoint,
            auth,
            protocols: TASK_PROTOCOLS,
        });
    }
    let auth = if credential.is_empty() {
        CatalogAuth::None
    } else if anthropic_base(parsed) {
        CatalogAuth::Anthropic(credential.to_owned())
    } else {
        CatalogAuth::Bearer(credential.to_owned())
    };
    TargetSelection::Request(CatalogTarget {
        endpoint: endpoint_for(base, "models"),
        auth,
        protocols: MODEL_PROTOCOLS,
    })
}

fn is_likely_image_model(model_id: &str) -> bool {
    let model_id = model_id.to_lowercase();
    [
        "image",
        "imagen",
        "flux",
        "dall-e",
        "dalle",
        "stable-diffusion",
        "recraft",
        "ideogram",
        "nano-banana",
        "qwen-image",
        "wan2.",
    ]
    .iter()
    .any(|marker| model_id.contains(marker))
}

fn merge_listing_image_metadata(config: &Path, listing: &mut Listing) {
    let likely: Vec<String> = listing
        .models
        .iter()
        .filter(|model_id| is_likely_image_model(model_id))
        .cloned()
        .collect();
    for (model_id, metadata) in listing_image_metadata(config, &likely) {
        if metadata.as_object().is_none_or(|object| object.is_empty()) {
            continue;
        }
        listing
            .capabilities
            .entry(model_id)
            .or_default()
            .entry("image_model_metadata")
            .or_insert(metadata);
    }
}

fn is_missing_task(body: &[u8]) -> bool {
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    payload.get("success") == Some(&Value::Bool(false))
        && matches!(
            payload.get("error").and_then(Value::as_str),
            Some("任务不存在" | "Task not found")
        )
}

fn html_unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        let tail = &rest[index..];
        let Some(end) = tail.find(';').filter(|end| *end <= 32) else {
            output.push_str(tail);
            return output;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => entity.strip_prefix('#').and_then(|digits| {
                let value = match digits.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok(),
                    None => digits.parse::<u32>().ok(),
                }?;
                char::from_u32(value)
            }),
        };
        if let Some(character) = decoded {
            output.push(character);
            rest = &tail[end + 1..];
        } else {
            output.push('&');
            rest = &tail[1..];
        }
    }
    output.push_str(rest);
    output
}

fn documented_task_models(body: &[u8], tasks: &str) -> Vec<(String, &'static str)> {
    if documentation_url(tasks).is_none() {
        return Vec::new();
    }
    static BR: OnceLock<Regex> = OnceLock::new();
    static BLOCK_END: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    static ROW: OnceLock<Regex> = OnceLock::new();
    let br = BR.get_or_init(|| Regex::new(r"(?i)<br\s*/?>").unwrap());
    let block_end = BLOCK_END.get_or_init(|| Regex::new(r"(?i)</(?:p|tr|h[1-6]|li)\s*>").unwrap());
    let tag = TAG.get_or_init(|| Regex::new(r"<[^>]+>").unwrap());
    let row = ROW.get_or_init(|| Regex::new(r"^\| *`([a-zA-Z0-9_.-]+)` *\|").unwrap());

    let decoded = html_unescape(&String::from_utf8_lossy(body));
    let expanded = br.replace_all(&decoded, "\n");
    let separated = block_end.replace_all(&expanded, "\n");
    let text = tag.replace_all(&separated, "");
    if ![
        "X-Card-Key",
        "POST /api/v1/tasks",
        "GET /api/v1/tasks/{task_id}",
        "/file-url",
        "task_name",
    ]
    .iter()
    .all(|token| text.contains(token))
    {
        return Vec::new();
    }

    let mut result: Vec<(String, &'static str)> = Vec::new();
    let mut mode = "";
    let mut table = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if ["视频任务", "视频模型", "Video tasks"]
            .iter()
            .any(|heading| line.starts_with(heading))
        {
            mode = "video_generation";
            table = false;
        } else if ["图片任务", "图片模型", "Image tasks"]
            .iter()
            .any(|heading| line.starts_with(heading))
        {
            mode = "image_generation";
            table = false;
        }
        if line.starts_with("| task_name |") {
            table = true;
        } else if !line.starts_with('|') {
            table = false;
        } else if table
            && !mode.is_empty()
            && let Some(captures) = row.captures(line)
        {
            let name = captures[1].to_owned();
            if let Some((_, existing)) = result.iter_mut().find(|(key, _)| *key == name) {
                *existing = mode;
            } else {
                result.push((name, mode));
            }
        }
    }
    result
}

async fn read_missing_task(response: &mut reqwest::Response) -> bool {
    if response.status().as_u16() != 404 {
        return false;
    }
    let mut body = Vec::new();
    while body.len() < 4096 {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = 4096 - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    is_missing_task(&body)
}

async fn read_once(
    config: &Path,
    endpoint: &str,
    auth: &CatalogAuth,
    headers: &[(&str, &str)],
) -> Outcome {
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(MODEL_LIST_TIMEOUT)
        .timeout(MODEL_LIST_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(_) => return failure("The provider model endpoint is unavailable", false),
    };
    let mut request = client
        .get(endpoint)
        .header("Accept", "application/json")
        .header("Accept-Language", BROWSER_ACCEPT_LANGUAGE)
        .header("User-Agent", crate::gateway::browser_user_agent());
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request = auth.apply(request);
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => {
            return failure(
                "The provider model endpoint exceeded the 15-second listing deadline",
                true,
            );
        }
        Err(_) => return failure("The provider model endpoint is unavailable", false),
    };
    if !response.status().is_success() {
        if auth.is_card() && read_missing_task(&mut response).await {
            return Outcome {
                available: true,
                attempts: Some(1),
                detail: "Card task API recognized; enter task names manually",
                timed_out: false,
                listing: Listing::default(),
            };
        }
        return failure("The provider model endpoint rejected the request", false);
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_MODEL_LIST_BYTES as u64)
    {
        return failure(
            "The provider model endpoint returned an invalid response",
            false,
        );
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_MODEL_LIST_BYTES {
                    return failure(
                        "The provider model endpoint returned an invalid response",
                        false,
                    );
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) if error.is_timeout() => {
                return failure(
                    "The provider model endpoint exceeded the 15-second listing deadline",
                    true,
                );
            }
            Err(_) => return failure("The provider model endpoint is unavailable", false),
        }
    }
    if let Some(tasks) = crate::gateway::tasks::tasks_url(endpoint)
        && documentation_url(&tasks).is_some()
    {
        let modes = documented_task_models(&body, &tasks);
        if modes.is_empty() {
            return failure(
                "The public task API reference did not contain a recognized model table",
                false,
            );
        }
        let mut listing = Listing::default();
        for (model, mode) in modes {
            listing.models.push(model.clone());
            if mode == "video_generation" {
                listing.video_models.push(model);
            } else if mode == "image_generation" {
                listing.image_models.push(model);
            }
        }
        return Outcome {
            available: true,
            attempts: Some(1),
            detail: "Public asynchronous task models discovered",
            timed_out: false,
            listing,
        };
    }
    let Some(mut listing) = model_catalog(&body) else {
        return failure(
            "The provider model endpoint returned an invalid model list",
            false,
        );
    };
    merge_listing_image_metadata(config, &mut listing);
    Outcome {
        available: true,
        attempts: Some(1),
        detail: "Provider model list fetched",
        timed_out: false,
        listing,
    }
}

fn summary(
    outcome: Outcome,
    provider_id: &str,
    key_name: Option<&str>,
    protocols: &[&str],
) -> Value {
    let Outcome {
        available,
        attempts,
        detail,
        timed_out,
        listing,
    } = outcome;
    let Listing {
        models,
        windows,
        capabilities,
        ..
    } = listing;
    let mut value = json!({
        "operation":"fetch_models",
        "ok":available,
        "available":available,
        "provider_id":provider_id,
        "protocols":protocols,
        "detail":detail,
        "model_count":models.len(),
        "models":models,
    });
    if let Some(name) = key_name.filter(|name| !name.is_empty()) {
        value["api_key_name"] = name.into();
    }
    if let Some(attempts) = attempts {
        value["attempts"] = attempts.into();
    }
    if timed_out {
        value["timed_out"] = true.into();
    }
    if !capabilities.is_empty() {
        value["model_capabilities"] = serde_json::to_value(capabilities).unwrap_or(Value::Null);
    }
    if !windows.is_empty() {
        value["model_windows"] = serde_json::to_value(windows).unwrap_or(Value::Null);
    }
    value
}

fn endpoint(value: &str) -> Result<Option<reqwest::Url>, Failure> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let parsed = reqwest::Url::parse(value).map_err(|_| {
        (
            "invalid_config",
            "Provider model endpoint is not configured",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err((
            "invalid_config",
            "Provider model endpoint is not configured",
        ));
    }
    Ok(Some(parsed))
}

pub(super) async fn fetch(
    app: &App,
    doc: &Value,
    id: &str,
    key_name: Option<&str>,
) -> Result<Value, Failure> {
    fetch_with_headers(app, doc, id, key_name, &[]).await
}

pub(super) async fn fetch_with_headers(
    app: &App,
    doc: &Value,
    id: &str,
    key_name: Option<&str>,
    headers: &[(&str, &str)],
) -> Result<Value, Failure> {
    let provider = &doc["providers"][id];
    let keys = provider["api_keys"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let (selected_name, credential) = match key_name {
        Some(name) => {
            let name = crate::core::Core::validate_api_key_name(name)
                .map_err(|_| ("domain_error", "The selected API key is unavailable"))?;
            let key = keys
                .iter()
                .find(|key| text(&key["name"]) == name)
                .ok_or(("domain_error", "The selected API key is unavailable"))?;
            let credential = key["value"].as_str().unwrap_or_default().trim();
            if credential.is_empty() {
                return Err(("domain_error", "The selected API key has no value"));
            }
            (Some(name), credential.to_owned())
        }
        None => {
            let direct = provider["api_key"].as_str().unwrap_or_default().trim();
            let selected = keys
                .iter()
                .find(|key| {
                    key["name"] == "default"
                        && !key["value"].as_str().unwrap_or_default().trim().is_empty()
                })
                .or_else(|| {
                    keys.iter()
                        .find(|key| !key["value"].as_str().unwrap_or_default().trim().is_empty())
                });
            if !direct.is_empty() {
                let name = selected
                    .map(|key| text(&key["name"]).trim())
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned);
                (name, direct.to_owned())
            } else {
                let credential = selected
                    .and_then(|key| key["value"].as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let name = selected
                    .map(|key| text(&key["name"]).trim())
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned);
                (name, credential)
            }
        }
    };
    let base = resolve(provider["api_base"].as_str().unwrap_or_default())?;
    let Some(parsed) = endpoint(&base)? else {
        return Ok(summary(
            Outcome {
                available: false,
                attempts: None,
                detail: "The provider model endpoint is not configured",
                timed_out: false,
                listing: Listing::default(),
            },
            id,
            selected_name.as_deref(),
            MODEL_PROTOCOLS,
        ));
    };
    let key = resolve(&credential)?;
    let target = match select_target(&base, &parsed, &key) {
        TargetSelection::Request(target) => target,
        TargetSelection::TaskCredentialRequired => {
            return Ok(summary(
                Outcome {
                    available: false,
                    attempts: Some(0),
                    detail: "The provider task endpoint requires an API key",
                    timed_out: false,
                    listing: Listing::default(),
                },
                id,
                selected_name.as_deref(),
                TASK_PROTOCOLS,
            ));
        }
    };
    let outcome = read_once(&app.file, &target.endpoint, &target.auth, headers).await;
    remember_listing_generators(
        &app.file,
        &outcome.listing.video_models,
        &outcome.listing.image_models,
    );
    let windows = outcome.listing.windows.clone();
    let mut core = app
        .core
        .lock()
        .map_err(|_| ("core_error", "Core unavailable"))?;
    let current = core.probe_config()?;
    let current_provider = &current.doc["providers"][id];
    if current_provider["api_base"] != provider["api_base"]
        || current_provider["api_key"] != provider["api_key"]
        || current_provider["api_keys"] != provider["api_keys"]
    {
        return Err((
            "revision_conflict",
            "Provider connection changed while loading models",
        ));
    }
    if !windows.is_empty() {
        core.remember_listing_windows(id, windows);
    }
    Ok(summary(
        outcome,
        id,
        selected_name.as_deref(),
        target.protocols,
    ))
}

pub(super) async fn fetch_pending(app: &App, pending: &Value) -> Result<Value, Failure> {
    let object = pending
        .as_object()
        .ok_or(("domain_error", "The staged provider is unavailable"))?;
    let token = object
        .get("pending_api_key")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let api_base = object
        .get("api_base")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if token.is_empty() || api_base.is_empty() {
        return Err(("domain_error", "The staged provider is unavailable"));
    }
    let key_name = object
        .get("api_key_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let key_name = crate::core::Core::validate_api_key_name(key_name)?;
    let credential = {
        let core = app
            .core
            .lock()
            .map_err(|_| ("core_error", "Core unavailable"))?;
        core.pending_provider_credential(token, Some(&key_name))?
            .ok_or(("domain_error", "The staged API key has no value"))?
    };
    let credential = resolve(credential.trim())?;
    let Some(parsed) = endpoint(api_base)? else {
        return Err(("domain_error", "The staged provider is unavailable"));
    };
    let target = match select_target(api_base, &parsed, &credential) {
        TargetSelection::Request(target) => target,
        TargetSelection::TaskCredentialRequired => {
            return Ok(summary(
                Outcome {
                    available: false,
                    attempts: Some(0),
                    detail: "The provider task endpoint requires an API key",
                    timed_out: false,
                    listing: Listing::default(),
                },
                token,
                Some(&key_name),
                TASK_PROTOCOLS,
            ));
        }
    };
    let outcome = read_once(&app.file, &target.endpoint, &target.auth, &[]).await;
    remember_listing_generators(
        &app.file,
        &outcome.listing.video_models,
        &outcome.listing.image_models,
    );
    Ok(summary(outcome, token, Some(&key_name), target.protocols))
}

// ---------------------------------------------------------------------------
// ChatGPT account roster
// ---------------------------------------------------------------------------

const CHATGPT_MODELS_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/models";
const CHATGPT_CLIENT_VERSION_FLOOR: &str = "0.100.0";
const CHATGPT_ROSTER_TIMEOUT: Duration = Duration::from_secs(15);

fn account_summary(provider_id: &str, account_ref: &str) -> Value {
    json!({
        "operation": "fetch_models",
        "provider_id": provider_id,
        "account_ref": account_ref,
        "protocols": [LIST],
    })
}

fn account_unavailable(mut summary: Value, detail: &str) -> Value {
    summary["available"] = false.into();
    summary["detail"] = detail.into();
    summary["models"] = json!([]);
    summary["model_count"] = 0.into();
    summary
}

fn provider_account_refs(provider: &Value) -> Vec<String> {
    let mut refs: Vec<String> = provider["auth_accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|account| account["ref"].as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();
    if refs.is_empty() {
        let legacy = [
            provider["auth_credential_ref"].as_str(),
            provider["x-young-router-provider-auth"]["credential_ref"].as_str(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty());
        if let Some(legacy) = legacy {
            refs.push(legacy.to_owned());
        }
    }
    refs
}

/// The Codex client version the roster is asked under.
///
/// The roster endpoint gates on the client's own claim: a version older than
/// the client lists silently answers an empty list.  The installed client's
/// manifest (or its `--version` answer) states it; a host without a client, or
/// a client older than the floor the endpoint serves, keeps the floor.
fn chatgpt_client_version() -> String {
    for executable in crate::native_codex_catalog::candidates() {
        let mut found = None;
        for parent in executable.ancestors().skip(1).take(3) {
            if let Ok(raw) = std::fs::read_to_string(parent.join("codex-package.json"))
                && let Ok(payload) = serde_json::from_str::<Value>(&raw)
                && let Some(version) = payload["version"].as_str().and_then(version_token)
            {
                found = Some(version);
                break;
            }
        }
        if found.is_none() {
            found = command_version(&executable);
        }
        if let Some(version) = found {
            if version_at_least(&version, CHATGPT_CLIENT_VERSION_FLOOR) {
                return version;
            }
            return CHATGPT_CLIENT_VERSION_FLOOR.into();
        }
    }
    CHATGPT_CLIENT_VERSION_FLOOR.into()
}

fn version_token(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        let mut dots = 0;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
            if bytes[index] == b'.' {
                dots += 1;
            }
            index += 1;
        }
        if dots >= 2 {
            let mut candidate = text[start..index].trim_end_matches('.').to_owned();
            if index < bytes.len() && bytes[index] == b'-' {
                let mut end = index + 1;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b'.'
                        || bytes[end] == b'-')
                {
                    end += 1;
                }
                if end > index + 1 {
                    candidate.push_str(&text[index..end]);
                }
            }
            let parts: Vec<&str> = candidate
                .split('-')
                .next()
                .unwrap_or_default()
                .split('.')
                .collect();
            if parts.len() >= 3 && parts.iter().all(|part| !part.is_empty()) {
                return Some(candidate);
            }
        }
    }
    None
}

fn version_tuple(version: &str) -> (u64, u64, u64) {
    let core = version.split('-').next().unwrap_or(version);
    let mut parts = core.split('.').map(|part| part.parse::<u64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn version_at_least(version: &str, floor: &str) -> bool {
    version_tuple(version) >= version_tuple(floor)
}

fn command_version(executable: &std::path::Path) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;
    let mut child = Command::new(executable)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.by_ref().take(4096).read_to_end(&mut bytes);
        let _ = sender.send(bytes);
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut status = None;
    while Instant::now() < deadline {
        if let Ok(Some(value)) = child.try_wait() {
            status = Some(value);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    if !status.is_some_and(|status| status.success()) {
        return None;
    }
    let bytes = receiver.recv_timeout(Duration::from_millis(250)).ok()?;
    version_token(&String::from_utf8_lossy(&bytes))
}

fn account_roster(body: &[u8], mut summary: Value) -> Value {
    let Ok(payload) = serde_json::from_slice::<Value>(body) else {
        return account_unavailable(summary, "The account model list could not be read");
    };
    let mut names: Vec<String> = Vec::new();
    let mut capabilities = serde_json::Map::new();
    for entry in payload["models"].as_array().into_iter().flatten() {
        if !entry.is_object() {
            continue;
        }
        let mut name = None;
        for field in ["slug", "id", "model"] {
            if let Some(value) = entry[field]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                name = Some(value.to_owned());
                break;
            }
        }
        let Some(name) = name else { continue };
        if !names.contains(&name) {
            names.push(name.clone());
        }
        if let Some(declared) = codex_persistent_declaration(entry, true) {
            capabilities.entry(name).or_insert(declared);
        }
    }
    let count = names.len();
    summary["available"] = true.into();
    summary["detail"] = if count > 0 {
        "Account model list fetched".into()
    } else {
        "This account lists no models".into()
    };
    summary["models"] = json!(names);
    summary["model_count"] = count.into();
    if !capabilities.is_empty() {
        summary["model_capabilities"] = Value::Object(capabilities);
    }
    summary
}

/// List the models one signed-in ChatGPT account may serve.
///
/// `endpoint` is the full models URL without the client_version query; tests
/// pass a loopback URL while production names the ChatGPT Codex origin.
pub(super) async fn fetch_account_with(
    auth: &crate::provider_auth::Runtime,
    doc: &Value,
    provider_id: &str,
    account_ref: &str,
    endpoint: &str,
) -> Result<Value, Failure> {
    let provider = doc["providers"]
        .get(provider_id)
        .ok_or(("domain_error", "The selected provider is unavailable"))?;
    if !provider_account_refs(provider)
        .iter()
        .any(|reference| reference == account_ref)
    {
        return Err((
            "domain_error",
            "The selected account is no longer available",
        ));
    }
    let summary = account_summary(provider_id, account_ref);
    let credential = match auth.core_credential(account_ref).await {
        Ok(credential) => credential,
        Err(_) => {
            return Ok(account_unavailable(
                summary,
                "The OpenAI account is not signed in",
            ));
        }
    };
    let (token, account_id) = credential;
    let url = format!("{endpoint}?client_version={}", chatgpt_client_version());
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CHATGPT_ROSTER_TIMEOUT)
        .timeout(CHATGPT_ROSTER_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(_) => {
            return Ok(account_unavailable(
                summary,
                "The OpenAI account is unreachable",
            ));
        }
    };
    let mut request = client
        .get(url)
        .header("Accept", "application/json")
        .header("Accept-Language", BROWSER_ACCEPT_LANGUAGE)
        .header("User-Agent", crate::gateway::browser_user_agent())
        .bearer_auth(token);
    if let Some(account_id) = account_id.filter(|value| !value.is_empty()) {
        request = request.header("chatgpt-account-id", account_id);
    }
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => {
            let mut value = account_unavailable(
                summary,
                "The account model endpoint exceeded the 15-second listing deadline",
            );
            value["timed_out"] = true.into();
            return Ok(value);
        }
        Err(_) => {
            return Ok(account_unavailable(
                summary,
                "The OpenAI account is unreachable",
            ));
        }
    };
    let status = response.status().as_u16();
    if status != 200 {
        return Ok(account_unavailable(
            summary,
            &format!("The account answered {status}"),
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_MODEL_LIST_BYTES as u64)
    {
        return Ok(account_unavailable(
            summary,
            "The account model endpoint returned an invalid response",
        ));
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_MODEL_LIST_BYTES {
                    return Ok(account_unavailable(
                        summary,
                        "The account model endpoint returned an invalid response",
                    ));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) if error.is_timeout() => {
                let mut value = account_unavailable(
                    summary,
                    "The account model endpoint exceeded the 15-second listing deadline",
                );
                value["timed_out"] = true.into();
                return Ok(value);
            }
            Err(_) => {
                return Ok(account_unavailable(
                    summary,
                    "The OpenAI account is unreachable",
                ));
            }
        }
    }
    Ok(account_roster(&body, summary))
}

pub(super) async fn fetch_account(
    app: &App,
    doc: &Value,
    provider_id: &str,
    account_ref: &str,
) -> Result<Value, Failure> {
    fetch_account_with(
        &app.provider_auth,
        doc,
        provider_id,
        account_ref,
        CHATGPT_MODELS_ENDPOINT,
    )
    .await
}

#[cfg(test)]
mod task_reference_tests {
    use super::*;

    #[test]
    fn documented_task_tables_keep_order_and_mode() {
        let document = br#"<!doctype html><html><body><p>X-Card-Key POST /api/v1/tasks GET /api/v1/tasks/{task_id} /file-url</p><h2>Video tasks</h2><p>| task_name | use |<br>| `task_video_b` | first |<br>| `task_video_a` | second |</p><h2>Image tasks</h2><p>| task_name | use |<br>| `task_image` | picture |</p></body></html>"#;
        assert_eq!(
            documented_task_models(document, "https://www.runlive.top/mnmx/api/v1/tasks"),
            vec![
                ("task_video_b".into(), "video_generation"),
                ("task_video_a".into(), "video_generation"),
                ("task_image".into(), "image_generation"),
            ]
        );
    }

    #[test]
    fn missing_task_requires_the_machine_readable_envelope() {
        assert!(is_missing_task(
            br#"{"success":false,"error":"\u4efb\u52a1\u4e0d\u5b58\u5728"}"#
        ));
        assert!(is_missing_task(
            br#"{"success":false,"error":"Task not found"}"#
        ));
        assert!(!is_missing_task(
            br#"{"success":true,"error":"Task not found"}"#
        ));
        assert!(!is_missing_task(br#"{"error":"Task not found"}"#));
        assert!(!is_missing_task(b"not found"));
    }

    #[test]
    fn configured_base_normalization_preserves_task_detection_for_endpoint_suffixes() {
        assert_eq!(
            normalized_api_base("https://www.runlive.top/mnmx/v1/chat/completions"),
            "https://www.runlive.top/mnmx"
        );
        assert_eq!(
            normalized_api_base("https://api.example.test/v1/models"),
            "https://api.example.test"
        );
        assert_eq!(
            normalized_api_base("https://api.example.test/anthropic"),
            "https://api.example.test/anthropic"
        );
        assert_eq!(
            normalized_api_base("https://api.example.test"),
            "https://api.example.test/v1"
        );
        assert_eq!(
            task_service_root("https://api.example.test/api/v1/tasks"),
            "https://api.example.test/api/v1/tasks"
        );
        assert_eq!(
            task_service_root("https://www.runlive.top/mnmx"),
            "https://www.runlive.top/mnmx"
        );
        let parsed = reqwest::Url::parse("https://www.runlive.top").unwrap();
        match select_target(
            "https://www.runlive.top/mnmx/v1/chat/completions",
            &parsed,
            "secret",
        ) {
            TargetSelection::Request(target) => {
                assert_eq!(target.endpoint, "https://www.runlive.top/susu/");
                assert_eq!(target.protocols, TASK_PROTOCOLS);
            }
            TargetSelection::TaskCredentialRequired => panic!("credential was supplied"),
        }
    }

    #[tokio::test]
    async fn oversized_catalog_response_reports_an_invalid_response() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2097153\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
        });
        let outcome = read_once(
            Path::new("unused-router.yaml"),
            &format!("http://{address}/v1/models"),
            &CatalogAuth::None,
            &[],
        )
        .await;
        assert!(!outcome.available);
        assert_eq!(
            outcome.detail,
            "The provider model endpoint returned an invalid response"
        );
        server.abort();
    }
}

#[cfg(test)]
mod account_roster_tests {
    use super::*;
    use axum::{Router, extract::State, http::HeaderMap, routing::get};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Seen {
        headers: Option<HeaderMap>,
        query: String,
    }

    async fn serve(
        response: Value,
    ) -> (
        tokio::task::JoinHandle<()>,
        std::net::SocketAddr,
        Arc<Mutex<Seen>>,
    ) {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let state = (response, seen.clone());
        let router = Router::new()
            .route(
                "/backend-api/codex/models",
                get(
                    |State((response, seen)): State<(Value, Arc<Mutex<Seen>>)>,
                     headers: HeaderMap,
                     uri: axum::http::Uri| async move {
                        {
                            let mut entry = seen.lock().unwrap();
                            entry.headers = Some(headers);
                            entry.query = uri.query().unwrap_or_default().to_owned();
                        }
                        axum::Json(response)
                    },
                ),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (task, address, seen)
    }

    fn roster_doc() -> Value {
        json!({"providers":{"OpenAI":{
            "x-young-router-provider-auth":{"kind":"openai_login","credential_ref":"provider-auth-x"},
            "auth_accounts":[{"ref":"provider-auth-x","label":"primary","enabled":true}]
        }}})
    }

    fn signed_in_runtime(root: &std::path::Path, reference: &str) -> crate::provider_auth::Runtime {
        let runtime = crate::provider_auth::Runtime::open(root).unwrap();
        let directory = root.join("provider-auth/chatgpt").join(reference);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("auth.json"),
            json!({"access_token":"tok","account_id":"acc","expires_at":chrono::Utc::now().timestamp()+3600,"refresh_token":"r","id_token":"i"}).to_string(),
        )
        .unwrap();
        runtime
    }

    #[tokio::test]
    async fn account_roster_reads_the_credential_roster_and_its_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = signed_in_runtime(dir.path(), "provider-auth-x");
        let budget = json!({
            "instructions":"Verify the result.",
            "deadline_template":"Finish by {{ deadline }}.",
            "budget_seconds":3600
        });
        let (task, address, seen) = serve(json!({"models":[
            {"slug":"gpt-5.4"},
            {"slug":"gpt-5.1","supported_reasoning_levels":[{"effort":"high"}]},
            {"slug":"new-upstream","supported_reasoning_levels":[{"effort":"persistent"}],
             "model_messages":{"persistent_turn_budget":budget}}
        ]}))
        .await;
        let endpoint = format!("http://{address}/backend-api/codex/models");
        let summary = fetch_account_with(
            &runtime,
            &roster_doc(),
            "OpenAI",
            "provider-auth-x",
            &endpoint,
        )
        .await
        .unwrap();
        task.abort();
        assert_eq!(
            summary["models"],
            json!(["gpt-5.4", "gpt-5.1", "new-upstream"])
        );
        assert_eq!(summary["model_count"], 3);
        assert_eq!(summary["account_ref"], "provider-auth-x");
        assert_eq!(summary["available"], true);
        assert_eq!(summary["protocols"], json!(["openai-models-v1"]));
        assert_eq!(
            summary["model_capabilities"],
            json!({
                "gpt-5.1":{"supports_codex_persistent_mode":false},
                "new-upstream":{
                    "supports_codex_persistent_mode":true,
                    "codex_persistent_turn_budget":budget
                }
            })
        );
        let seen = seen.lock().unwrap();
        let headers = seen.headers.as_ref().unwrap();
        assert_eq!(headers.get("authorization").unwrap(), "Bearer tok");
        assert_eq!(headers.get("chatgpt-account-id").unwrap(), "acc");
        assert!(seen.query.contains("client_version="));
    }

    #[tokio::test]
    async fn an_empty_account_roster_is_an_answer_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = signed_in_runtime(dir.path(), "provider-auth-x");
        let (task, address, _) = serve(json!({"models":[]})).await;
        let endpoint = format!("http://{address}/backend-api/codex/models");
        let summary = fetch_account_with(
            &runtime,
            &roster_doc(),
            "OpenAI",
            "provider-auth-x",
            &endpoint,
        )
        .await
        .unwrap();
        task.abort();
        assert_eq!(summary["available"], true);
        assert_eq!(summary["model_count"], 0);
        assert!(
            summary["detail"]
                .as_str()
                .unwrap()
                .contains("lists no models")
        );
    }

    #[tokio::test]
    async fn a_signed_out_account_reports_unavailable_without_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = crate::provider_auth::Runtime::open(dir.path()).unwrap();
        let summary = fetch_account_with(
            &runtime,
            &roster_doc(),
            "OpenAI",
            "provider-auth-x",
            "http://127.0.0.1:9/unused",
        )
        .await
        .unwrap();
        assert_eq!(summary["available"], false);
        assert_eq!(summary["detail"], "The OpenAI account is not signed in");
        assert_eq!(summary["models"], json!([]));
    }

    #[tokio::test]
    async fn an_account_not_owned_by_the_provider_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = crate::provider_auth::Runtime::open(dir.path()).unwrap();
        let error = fetch_account_with(
            &runtime,
            &roster_doc(),
            "OpenAI",
            "someone-else",
            "http://127.0.0.1:9/unused",
        )
        .await
        .unwrap_err();
        assert_eq!(error.0, "domain_error");
        assert_eq!(error.1, "The selected account is no longer available");
    }

    #[test]
    fn client_versions_are_read_from_typical_cli_claims() {
        assert_eq!(version_token("codex-cli 0.179.0"), Some("0.179.0".into()));
        assert_eq!(
            version_token("x 1.2.3-alpha.5 y"),
            Some("1.2.3-alpha.5".into())
        );
        assert_eq!(version_token("no version"), None);
        assert!(version_at_least("0.179.0", "0.100.0"));
        assert!(!version_at_least("0.99.9", "0.100.0"));
    }
}
