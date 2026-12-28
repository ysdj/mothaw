//! OpenCode and Kilo integrations from dsh-our-free-model.
use crate::wire::Wire;
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;
#[path = "our_free_model/catalog.rs"]
mod catalog;
pub const OPEN_CODE: &str = "our-free-model";
pub const KILO: &str = "our-free-model-kilo";
pub const PROVIDERS: &[&str] = &[OPEN_CODE, KILO];

pub(crate) const AUTH_KIND: &str = "our_free_model_login";
pub(crate) const API_KEY_NAME: &str = "our-free-model-local";

pub(crate) fn provider_for_channel(channel: &str) -> Option<&'static str> {
    match channel.trim().to_ascii_lowercase().as_str() {
        "" => Some(OPEN_CODE),
        "kilo" => Some(KILO),
        _ => None,
    }
}

pub(crate) fn display_name(provider: &str) -> &'static str {
    match provider {
        KILO => "Our Free Model · Kilo",
        _ => "Our Free Model · OpenCode",
    }
}

pub(crate) fn api_base_env(provider: &str) -> &'static str {
    if provider == KILO {
        "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE"
    } else {
        "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE"
    }
}

pub(crate) fn api_key_env(provider: &str) -> &'static str {
    if provider == KILO {
        "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KILO_KEY"
    } else {
        "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KEY"
    }
}

fn runtime_settings(root: &Path) -> Vec<(String, String)> {
    let path = std::env::var_os("YOUNG_ROUTER_RUNTIME_SETTINGS_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let base = if root
                .file_name()
                .is_some_and(|name| name == ".litellm-runtime")
            {
                root.parent().unwrap_or(root)
            } else {
                root
            };
            base.join("runtime-settings.env")
        });
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut values = std::collections::BTreeMap::new();
    for line in raw.lines() {
        let line = line.trim().strip_prefix("export ").unwrap_or(line.trim());
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']);
        let mapped = match key.trim() {
            "YOUNG_ROUTER_OUR_FREE_MODEL_MAX_TOKENS" => "defaultMaxTokens",
            "YOUNG_ROUTER_OUR_FREE_MODEL_EXPOSE_REGION_MODELS" => "exposeRegionModels",
            "YOUNG_ROUTER_OUR_FREE_MODEL_REFRESH_INTERVAL_MINUTES" => "probeIntervalMinutes",
            "YOUNG_ROUTER_OUR_FREE_MODEL_PROBE_ON_REFRESH" => "standaloneProbe",
            _ => continue,
        };
        values.insert(mapped.to_owned(), value.to_owned());
    }
    values.into_iter().collect()
}

#[derive(Clone, Copy, PartialEq)]
struct Settings {
    max: u64,
    expose: bool,
    probe: bool,
    interval: Duration,
}
impl Settings {
    fn load(root: &Path) -> Self {
        let values: BTreeMap<_, _> = runtime_settings(root).into_iter().collect();
        let number = |key: &str, default: u64| {
            values
                .get(key)
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(default)
        };
        let enabled = |key: &str, default: bool| {
            values.get(key).map_or(default, |v| {
                matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
            })
        };
        Self {
            max: number("defaultMaxTokens", 32768),
            expose: enabled("exposeRegionModels", true),
            probe: enabled("standaloneProbe", false),
            interval: Duration::from_secs(60 * number("probeIntervalMinutes", 15).min(1440)),
        }
    }
}

#[derive(Default)]
struct Catalog {
    rows: Vec<Value>,
    stamp: Option<Instant>,
    region: HashSet<String>,
    etag: Option<reqwest::header::HeaderValue>,
}
struct Lane {
    base: String,
    kilo: bool,
    client: reqwest::Client,
    cache: tokio::sync::Mutex<Catalog>,
    settings: watch::Receiver<Settings>,
}
impl Lane {
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let request = self
            .client
            .request(method, format!("{}{path}", self.base))
            .header("user-agent", "dsh-our-free-model");
        if self.kilo {
            request
                .header("http-referer", "https://kilo.ai/")
                .header("x-title", "Our Free Model")
        } else {
            request.bearer_auth("public")
        }
    }
    fn completion(&self, wire: Wire, body: &Value) -> reqwest::RequestBuilder {
        let path = match wire {
            Wire::Messages => "/inference/anthropic/v1/messages?beta=true",
            Wire::Responses => "/inference/openai/v1/responses",
            _ if self.kilo => "/chat/completions",
            _ => "/inference/openai/v1/chat/completions",
        };
        let mut req = self
            .request(reqwest::Method::POST, path)
            .header("accept", "text/event-stream")
            .json(body);
        if wire == Wire::Messages {
            req = req.header("anthropic-version", "2023-06-01");
        }
        req
    }
    async fn fetch(&self, cache: &mut Catalog) -> Result<()> {
        let path = if self.kilo {
            "/models"
        } else {
            "/inference/v1/models"
        };
        let mut request = self
            .request(reqwest::Method::GET, path)
            .timeout(Duration::from_secs(15));
        if let Some(etag) = &cache.etag {
            request = request.header("if-none-match", etag);
        }
        let res = request.send().await?.error_for_status()?;
        if res.status() == reqwest::StatusCode::NOT_MODIFIED && !cache.rows.is_empty() {
            return Ok(());
        }
        let etag = res.headers().get("etag").cloned();
        let mut rows = catalog::rows(&res.json().await?, self.kilo)?;
        anyhow::ensure!(!rows.is_empty(), "Upstream returned no free models");
        if !self.kilo && self.settings.borrow().probe {
            let mut unavailable = HashSet::new();
            for row in &rows {
                let id = row["id"].as_str().unwrap();
                let wire = catalog::wire(id, false);
                let body = crate::wire::translate(
                    &json!({"messages":[{"role":"user","content":"ping"}],"stream":true,"max_tokens":1}),
                    Wire::Chat,
                    wire,
                    id,
                );
                if let Ok(response) = self
                    .completion(wire, &body)
                    .timeout(Duration::from_secs(8))
                    .send()
                    .await
                {
                    match response.status().as_u16() {
                        200..=299 => {
                            cache.region.remove(id);
                        }
                        403 | 451 => {
                            cache.region.insert(id.to_owned());
                        }
                        404 | 410 => {
                            unavailable.insert(id.to_owned());
                        }
                        _ => {}
                    }
                }
            }
            if unavailable.len() < rows.len() {
                rows.retain(|r| !unavailable.contains(r["id"].as_str().unwrap()));
            }
        }
        cache.rows = rows;
        cache.etag = etag;
        Ok(())
    }
    async fn models(&self, refresh: bool) -> Result<Value> {
        let started = Instant::now();
        let mut cache = self.cache.lock().await;
        let settings = *self.settings.borrow();
        let mut detail = None;
        if cache
            .stamp
            .is_none_or(|t| t < started && (refresh || t.elapsed() >= settings.interval))
        {
            match self.fetch(&mut cache).await {
                Ok(()) => cache.stamp = Some(Instant::now()),
                Err(err) if cache.rows.is_empty() => return Err(err),
                Err(_) => detail = Some("refresh_failed"),
            }
        }
        let mut doc = json!({"ok":true,"available":true,"source":"dsh-our-free-model","models":[],"wires":{},"routes":{},"channels":{}});
        if let Some(detail) = detail {
            doc["detail"] = json!(detail);
        }
        for model in &cache.rows {
            let id = model["id"].as_str().unwrap();
            let blocked = cache.region.contains(id);
            if blocked && !settings.expose {
                continue;
            }
            let group = if blocked {
                "our-free-model-region"
            } else {
                "our-free-model"
            };
            let members = doc["routes"]
                .as_object_mut()
                .unwrap()
                .entry(group)
                .or_insert_with(|| json!([]));
            members.as_array_mut().unwrap().push(json!(id));
            doc["channels"][id] = json!(if self.kilo { "kilo" } else { "" });
            doc["wires"][id] = json!(match catalog::wire(id, self.kilo) {
                Wire::Responses => "responses",
                Wire::Messages => "messages",
                _ => "chat",
            });
            doc["models"].as_array_mut().unwrap().push(model.clone());
        }
        Ok(doc)
    }
    async fn refresh_periodically(self: Arc<Self>) {
        let mut settings = self.settings.clone();
        loop {
            let interval = settings.borrow_and_update().interval;
            tokio::select! {
                _ = tokio::time::sleep(interval) => { let _ = self.models(true).await; }
                changed = settings.changed() => if changed.is_err() { return; }
            }
        }
    }
}
pub struct Runtime {
    root: PathBuf,
    settings: watch::Sender<Settings>,
    lanes: [Arc<Lane>; 2],
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}
impl Drop for Runtime {
    fn drop(&mut self) {
        for task in self.tasks.get_mut().unwrap().drain(..) {
            task.abort();
        }
    }
}
impl Runtime {
    pub fn start(root: &Path) -> Result<Self> {
        let settings = watch::channel(Settings::load(root)).0;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(300))
            .build()?;
        let lanes = [false, true].map(|kilo| {
            let (variable, default) = if kilo {
                (
                    "OUR_FREE_MODEL_KILO_BASE",
                    "https://ai-gateway.kilo.ai/api/v1",
                )
            } else {
                ("OUR_FREE_MODEL_BASE", "https://opencode.ai")
            };
            Arc::new(Lane {
                base: std::env::var(variable)
                    .unwrap_or_else(|_| default.to_owned())
                    .trim_end_matches('/')
                    .into(),
                kilo,
                client: client.clone(),
                cache: Default::default(),
                settings: settings.subscribe(),
            })
        });
        let runtime = Self {
            root: root.into(),
            settings,
            lanes,
            tasks: Mutex::new(Vec::new()),
        };
        runtime.ensure_started_sync()?;
        Ok(runtime)
    }
    pub fn ensure_started_sync(&self) -> Result<()> {
        let mut tasks = self.tasks.lock().unwrap();
        if tasks.is_empty() {
            for lane in &self.lanes {
                tasks.push(tokio::spawn(lane.clone().refresh_periodically()));
            }
        }
        Ok(())
    }
    pub async fn ensure_started(&self) -> Result<()> {
        self.ensure_started_sync()
    }
    pub fn environment(&self) -> Vec<(String, String)> {
        vec![
            (
                "YOUNG_ROUTER_OUR_FREE_MODEL_BASE".into(),
                format!("{}/inference/openai/v1", self.lanes[0].base),
            ),
            (
                "YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE".into(),
                self.lanes[1].base.clone(),
            ),
            ("YOUNG_ROUTER_OUR_FREE_MODEL_KEY".into(), "public".into()),
            (
                "YOUNG_ROUTER_OUR_FREE_MODEL_KILO_KEY".into(),
                "public".into(),
            ),
        ]
    }
    pub(crate) fn wire(provider: &str, model: &str) -> Option<Wire> {
        PROVIDERS
            .contains(&provider)
            .then(|| catalog::wire(model, provider == KILO))
    }
    pub(crate) fn endpoint(&self, provider: &str, wire: Wire) -> String {
        let lane = &self.lanes[usize::from(provider == KILO)];
        let path = match wire {
            Wire::Messages => "/inference/anthropic/v1/messages?beta=true",
            Wire::Responses => "/inference/openai/v1/responses",
            _ if lane.kilo => "/chat/completions",
            _ => "/inference/openai/v1/chat/completions",
        };
        format!("{}{path}", lane.base)
    }
    pub(crate) async fn prepare(
        &self,
        provider: &str,
        model: &str,
        wire: Wire,
        body: &mut Value,
    ) -> Result<(), axum::http::StatusCode> {
        use axum::http::StatusCode;
        let lane = &self.lanes[usize::from(provider == KILO)];
        let fallback = self.settings.borrow().max;
        let doc = lane
            .models(false)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let row = doc["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["id"] == model)
            .ok_or(StatusCode::NOT_FOUND)?;
        let ceiling = row["max_output_tokens"].as_u64();
        let key = match wire {
            Wire::Responses => "max_output_tokens",
            Wire::Chat if body["max_completion_tokens"].is_number() => "max_completion_tokens",
            _ => "max_tokens",
        };
        let limit = body[key].as_u64().unwrap_or(fallback);
        body[key] = json!(ceiling.map_or(limit, |ceiling| ceiling.min(limit)));
        if provider == KILO
            && let Some(level) = body
                .as_object_mut()
                .and_then(|o| o.remove("reasoning_effort"))
        {
            body["reasoning"] = if matches!(level.as_str(), Some("disabled" | "none" | "off")) {
                json!({"enabled":false})
            } else {
                json!({"effort":level})
            };
        }
        Ok(())
    }
    pub fn reload_settings(&self) {
        let value = Settings::load(&self.root);
        self.settings.send_if_modified(|current| {
            if *current == value {
                return false;
            }
            *current = value;
            true
        });
    }
    pub fn stop(&self) {
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        crate::config::unbind_runtime_environment([
            "YOUNG_ROUTER_OUR_FREE_MODEL_BASE",
            "YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE",
            "YOUNG_ROUTER_OUR_FREE_MODEL_KEY",
            "YOUNG_ROUTER_OUR_FREE_MODEL_KILO_KEY",
        ]);
    }
    pub async fn operation(&self, method: &str, params: &Value) -> Result<Value> {
        let provider = params["provider"].as_str().unwrap_or(OPEN_CODE);
        anyhow::ensure!(
            PROVIDERS.contains(&provider),
            "unknown Our Free Model provider"
        );
        anyhow::ensure!(
            matches!(method, "our_free_model_status" | "our_free_model_models"),
            "unsupported Our Free Model operation"
        );
        if method == "our_free_model_status" {
            let mut result =
                json!({"operation":method,"available":true,"detail":"","providers":{}});
            for p in PROVIDERS {
                result["providers"][*p] = json!({"provider":p,"state":"ready","version":crate::upstream::version("dsh-our-free-model"),"laneState":"ready"});
            }
            return Ok(result);
        }
        let lane = self.lanes[usize::from(provider == KILO)].clone();
        let mut doc = match lane.models(params["refresh"] == true).await {
            Ok(document) => document,
            Err(_) => json!({
                "operation":method,
                "provider":provider,
                "display_name":display_name(provider),
                "source":"dsh-our-free-model",
                "available":false,
                "detail":"upstream_unavailable",
                "models":[]
            }),
        };
        if doc["available"] == false {
            return Ok(doc);
        }
        doc["operation"] = json!(method);
        doc["provider"] = json!(provider);
        doc["display_name"] = json!(display_name(provider));
        Ok(doc)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn managed_provider_routes_are_direct_upstream_calls_without_a_local_listener() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::start(dir.path()).unwrap();
        let environment = runtime.environment();
        assert_eq!(environment[0].1, "https://opencode.ai/inference/openai/v1");
        assert_eq!(environment[1].1, "https://ai-gateway.kilo.ai/api/v1");
        assert!(
            !environment
                .iter()
                .any(|(_, value)| value.contains("127.0.0.1"))
        );
        assert_eq!(environment[2].1, "public");
    }
    #[tokio::test]
    async fn open_code_messages_and_responses_keep_their_upstream_wires() {
        assert_eq!(catalog::wire("union-alpha", false), Wire::Messages);
        assert_eq!(
            catalog::wire("muse-spark-1.3-contributor-free", false),
            Wire::Responses
        );
        let payload = crate::wire::translate(
            &json!({"model":"union-alpha","max_tokens":12,"messages":[{"role":"user","content":"hello"}]}),
            Wire::Chat,
            Wire::Messages,
            "union-alpha",
        );
        assert_eq!(payload["max_tokens"], 12);
        assert_eq!(payload["messages"][0]["content"], "hello");
    }
}
