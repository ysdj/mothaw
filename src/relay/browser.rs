//! Temporary Chromium profile used for relay sign-in capture.
use crate::Shared;
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    net::TcpListener,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::{process::Child, task::JoinHandle, time::sleep};
use tokio_tungstenite::{connect_async, tungstenite::Message};
const START_TIMEOUT: Duration = Duration::from_secs(20);
const MIRROR_WIDTH: u32 = 560;
const MIRROR_HEIGHT: u32 = 820;
const CAPTURE_BINDING: &str = "__youngRouterCapturePassword";
const AUTH_BINDING: &str = "__youngRouterCaptureAuthorization";
const CAPTURE_SCRIPT: &str = r#"
(() => {
  const read = () => {
    const node = document.querySelector('input[type=password],input[autocomplete=current-password]');
    if (!(node instanceof HTMLInputElement) || !node.value) return;
    try { window.__youngRouterCapturePassword(node.value); } catch {}
  };
  if (!window.__youngRouterCapture) {
    window.__youngRouterCapture = true;
    document.addEventListener('input', read, true);
    document.addEventListener('click', read, true);
    document.addEventListener('submit', read, true);
    document.addEventListener('keydown', (event) => { if (event.key === 'Enter') read(); }, true);
  }
  read();
  return '';
})();
"#;
const AUTH_CAPTURE_SCRIPT: &str = r#"
(() => {
  const report = (value) => {
    if (typeof value !== 'string') return;
    const match = /^Bearer\s+(\S+)$/i.exec(value.trim());
    if (!match) return;
    try { window.__youngRouterCaptureAuthorization(match[1]); } catch {}
  };
  if (window.__youngRouterAuthCapture) return;
  window.__youngRouterAuthCapture = true;
  const originalSet = XMLHttpRequest.prototype.setRequestHeader;
  XMLHttpRequest.prototype.setRequestHeader = function (name, value) {
    try { if (String(name).toLowerCase() === 'authorization') report(value); } catch {}
    return originalSet.apply(this, arguments);
  };
  if (typeof window.fetch === 'function') {
    const originalFetch = window.fetch;
    window.fetch = function (input, init) {
      try {
        const headers = (init && init.headers) || (input instanceof Request ? input.headers : null);
        if (headers instanceof Headers) {
          headers.forEach((value, name) => { if (name.toLowerCase() === 'authorization') report(value); });
        } else if (headers && typeof headers === 'object') {
          for (const name of Object.keys(headers)) {
            if (name.toLowerCase() === 'authorization') report(headers[name]);
          }
        }
      } catch {}
      return originalFetch.apply(this, arguments);
    };
  }
})();
"#;
type Failure = crate::core::Failure;
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserError {
    Unavailable,
    LaunchFailed,
    InvalidOrigin,
    Protocol,
}
impl std::fmt::Display for BrowserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "No supported Chromium browser is installed",
            Self::LaunchFailed => "The sign-in browser did not start",
            Self::InvalidOrigin => "Relay origin is invalid",
            Self::Protocol => "The sign-in browser could not be read",
        })
    }
}
impl std::error::Error for BrowserError {}
struct StartRequest {
    account_id: String,
    origin: String,
    kind: String,
    label: String,
    username: String,
    password: String,
    pending_account: bool,
    station_id: Option<String>,
    station_name: Option<String>,
    station_type: Option<String>,
    station_origin: Option<String>,
}
fn parse_start(body: &Value, config: &std::path::Path) -> Result<StartRequest, ()> {
    if body.as_object().is_none_or(|m| {
        !["account_id", "origin", "type", "label"]
            .iter()
            .all(|key| m.contains_key(*key))
            || m.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "account_id"
                        | "origin"
                        | "type"
                        | "label"
                        | "username"
                        | "pending_account"
                        | "station_id"
                        | "station_name"
                        | "station_type"
                        | "station_origin"
                )
            })
    }) {
        return Err(());
    }
    let origin = crate::relay::normalize_relay_origin(&body["origin"]).map_err(|_| ())?;
    let kind = body["type"].as_str().ok_or(())?.to_owned();
    let account_id = body["account_id"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or(())?
        .to_owned();
    let label = body["label"].as_str().ok_or(())?.to_owned();
    if body
        .get("pending_account")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err(());
    }
    let pending = body["pending_account"] == true;
    let stored = if pending {
        None
    } else {
        crate::relay::browser_account_prefill(config, &account_id, &kind, &origin)
    };
    if !pending && stored.is_none() {
        return Err(());
    }
    let requested_username = body["username"].as_str().unwrap_or_default().to_owned();
    let (username, password) = match stored {
        Some((stored_username, stored_password, _remember)) => (
            if stored_username.is_empty() {
                requested_username
            } else {
                stored_username
            },
            stored_password,
        ),
        None => (requested_username, String::new()),
    };
    let optional = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    Ok(StartRequest {
        account_id,
        origin,
        kind,
        label,
        username,
        password,
        pending_account: pending,
        station_id: optional("station_id"),
        station_name: optional("station_name"),
        station_type: optional("station_type"),
        station_origin: optional("station_origin"),
    })
}
#[derive(Default)]
struct CapturedSecrets {
    password: String,
    access_token: String,
}
pub struct Capture {
    child: Child,
    profile: TempDir,
    port: u16,
    origin: reqwest::Url,
    browser_name: String,
    account_id: String,
    label: String,
    kind: String,
    prefill_username: String,
    prefill_password: String,
    prefilled: bool,
    pending_account: bool,
    station_id: Option<String>,
    station_name: Option<String>,
    station_type: Option<String>,
    station_origin: Option<String>,
    captured: Arc<StdMutex<CapturedSecrets>>,
    capture_stop: Arc<AtomicBool>,
    capture_task: Option<JoinHandle<()>>,
    last_jar_signature: Option<String>,
    jar_retry_at: Option<Instant>,
    frame_seq: u64,
    frame_jpeg: Vec<u8>,
    claimed: bool,
    embedded: bool,
    started_at: Instant,
    last_seen_at: Instant,
}
impl Capture {
    #[cfg(test)]
    pub async fn launch(
        origin: &str,
        kind: &str,
        username: &str,
        password: &str,
    ) -> Result<Self, BrowserError> {
        Self::launch_for(
            StartRequest {
                account_id: String::new(),
                origin: origin.to_owned(),
                kind: kind.to_owned(),
                label: String::new(),
                username: username.to_owned(),
                password: password.to_owned(),
                pending_account: true,
                station_id: None,
                station_name: None,
                station_type: None,
                station_origin: None,
            },
            false,
        )
        .await
    }
    async fn launch_for(request: StartRequest, embedded: bool) -> Result<Self, BrowserError> {
        let origin =
            reqwest::Url::parse(&request.origin).map_err(|_| BrowserError::InvalidOrigin)?;
        if !matches!(origin.scheme(), "http" | "https") || origin.host_str().is_none() {
            return Err(BrowserError::InvalidOrigin);
        }
        if !matches!(request.kind.as_str(), "newapi" | "sub2api") {
            return Err(BrowserError::InvalidOrigin);
        }
        if request.username.len() > 320
            || request.password.len() > 4096
            || request.username.contains(char::is_control)
            || request.password.contains(char::is_control)
        {
            return Err(BrowserError::InvalidOrigin);
        }
        let mut sign_in = origin.clone();
        let base = sign_in.path().trim_end_matches('/');
        sign_in.set_path(&format!("{base}/login"));
        let executable = find_browser().ok_or(BrowserError::Unavailable)?;
        let browser_name = browser_name(&executable);
        let profile = tempfile::Builder::new()
            .prefix("young-router-relay-")
            .tempdir()
            .map_err(|_| BrowserError::LaunchFailed)?;
        let port = free_port().ok_or(BrowserError::LaunchFailed)?;
        let mut command = tokio::process::Command::new(executable);
        command
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .arg(format!("--remote-debugging-port={port}"))
            .arg("--remote-allow-origins=*")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-networking")
            .arg("--password-store=basic")
            .arg(format!("--window-size={MIRROR_WIDTH},{MIRROR_HEIGHT}"));
        if embedded {
            command.arg("--headless=new").arg("--hide-scrollbars");
        }
        command
            .arg(sign_in.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = command.spawn().map_err(|_| BrowserError::LaunchFailed)?;
        let prefilled = request.username.is_empty() && request.password.is_empty();
        let mut capture = Self {
            child,
            profile,
            port,
            origin,
            browser_name,
            account_id: request.account_id,
            label: request.label,
            kind: request.kind,
            prefill_username: request.username,
            prefill_password: request.password,
            prefilled,
            pending_account: request.pending_account,
            station_id: request.station_id,
            station_name: request.station_name,
            station_type: request.station_type,
            station_origin: request.station_origin,
            captured: Arc::new(StdMutex::new(CapturedSecrets::default())),
            capture_stop: Arc::new(AtomicBool::new(false)),
            capture_task: None,
            last_jar_signature: None,
            jar_retry_at: None,
            frame_seq: 0,
            frame_jpeg: Vec::new(),
            claimed: false,
            embedded,
            started_at: Instant::now(),
            last_seen_at: Instant::now(),
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(400))
            .build()
            .map_err(|_| BrowserError::LaunchFailed)?;
        let endpoint = format!("http://127.0.0.1:{port}/json/version");
        let deadline = Instant::now() + START_TIMEOUT;
        while Instant::now() < deadline {
            if capture
                .child
                .try_wait()
                .map_err(|_| BrowserError::LaunchFailed)?
                .is_some()
            {
                return Err(BrowserError::LaunchFailed);
            }
            if let Ok(response) = client.get(&endpoint).send().await
                && response.status().is_success()
            {
                capture.start_capture_task();
                if !capture.prefill_username.is_empty() || !capture.prefill_password.is_empty() {
                    for _ in 0..25 {
                        if capture.prefill().await.is_ok() {
                            break;
                        }
                        sleep(Duration::from_millis(200)).await;
                    }
                }
                return Ok(capture);
            }
            sleep(Duration::from_millis(200)).await;
        }
        Err(BrowserError::LaunchFailed)
    }
    async fn prefill(&self) -> Result<(), BrowserError> {
        if self.prefill_username.is_empty() && self.prefill_password.is_empty() {
            return Ok(());
        }
        let targets: Value = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|_| BrowserError::Protocol)?
            .get(format!("http://127.0.0.1:{}/json/list", self.port))
            .send()
            .await
            .map_err(|_| BrowserError::Protocol)?
            .json()
            .await
            .map_err(|_| BrowserError::Protocol)?;
        let target = targets
            .as_array()
            .and_then(|all| {
                all.iter().find(|item| {
                    item["url"]
                        .as_str()
                        .is_some_and(|url| same_origin(url, &self.origin))
                })
            })
            .ok_or(BrowserError::Protocol)?;
        let ws = target["webSocketDebuggerUrl"]
            .as_str()
            .ok_or(BrowserError::Protocol)?;
        let (mut socket, _) = connect_async(ws)
            .await
            .map_err(|_| BrowserError::Protocol)?;
        let username =
            serde_json::to_string(&self.prefill_username).map_err(|_| BrowserError::Protocol)?;
        let password =
            serde_json::to_string(&self.prefill_password).map_err(|_| BrowserError::Protocol)?;
        let expression = format!(
            "(() => {{ const u = document.querySelector('input[type=email],input[name*=user i],input[name*=email i]'); const p = document.querySelector('input[type=password]'); const set = (e,v) => {{ if (!e || !v) return; e.focus(); e.value = v; e.dispatchEvent(new Event('input', {{bubbles:true}})); e.dispatchEvent(new Event('change', {{bubbles:true}})); }}; set(u,{username}); set(p,{password}); return Boolean(u || p); }})()"
        );
        socket
            .send(Message::Text(
                json!({
                    "id": 3,
                    "method": "Runtime.evaluate",
                    "params": {"expression": expression, "returnByValue": true}
                })
                .to_string()
                .into(),
            ))
            .await
            .map_err(|_| BrowserError::Protocol)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(BrowserError::Protocol);
            }
            let message = tokio::time::timeout(remaining, socket.next())
                .await
                .map_err(|_| BrowserError::Protocol)?
                .ok_or(BrowserError::Protocol)?
                .map_err(|_| BrowserError::Protocol)?;
            let Message::Text(raw) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&raw).map_err(|_| BrowserError::Protocol)?;
            if value["id"] == 3 {
                if value["result"]["result"]["value"] == true {
                    return Ok(());
                }
                return Err(BrowserError::Protocol);
            }
        }
    }
    fn start_capture_task(&mut self) {
        if self.capture_task.is_some() {
            return;
        }
        let port = self.port;
        let origin = self.origin.clone();
        let secrets = Arc::clone(&self.captured);
        let stop = Arc::clone(&self.capture_stop);
        self.capture_task = Some(tokio::spawn(async move {
            capture_loop(port, origin, secrets, stop).await;
        }));
    }
    fn captured_password(&self) -> String {
        self.captured
            .lock()
            .ok()
            .map(|captured| captured.password.clone())
            .unwrap_or_default()
    }
    fn captured_access_token(&self) -> String {
        self.captured
            .lock()
            .ok()
            .map(|captured| captured.access_token.clone())
            .unwrap_or_default()
    }
    pub async fn cookie_header(&self) -> Result<String, BrowserError> {
        let version: Value = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|_| BrowserError::Protocol)?
            .get(format!("http://127.0.0.1:{}/json/version", self.port))
            .send()
            .await
            .map_err(|_| BrowserError::Protocol)?
            .json()
            .await
            .map_err(|_| BrowserError::Protocol)?;
        let ws = version["webSocketDebuggerUrl"]
            .as_str()
            .ok_or(BrowserError::Protocol)?;
        let (mut socket, _) = connect_async(ws)
            .await
            .map_err(|_| BrowserError::Protocol)?;
        socket
            .send(Message::Text(
                json!({"id":1,"method":"Storage.getCookies","params":{}})
                    .to_string()
                    .into(),
            ))
            .await
            .map_err(|_| BrowserError::Protocol)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let cookies = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(BrowserError::Protocol);
            }
            let message = tokio::time::timeout(remaining, socket.next())
                .await
                .map_err(|_| BrowserError::Protocol)?
                .ok_or(BrowserError::Protocol)?
                .map_err(|_| BrowserError::Protocol)?;
            let Message::Text(raw) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&raw).map_err(|_| BrowserError::Protocol)?;
            if value["id"] == 1 {
                break value["result"]["cookies"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
            }
        };
        Ok(cookie_header_for(
            &cookies,
            self.origin.host_str().ok_or(BrowserError::InvalidOrigin)?,
        ))
    }
    pub async fn verified_session(&mut self) -> Result<Option<Value>, BrowserError> {
        let cookie = self.cookie_header().await?;
        let storage = self.page_storage().await?;
        let captured = self.captured_access_token();
        let access = if !captured.is_empty() {
            captured
        } else {
            ["access_token", "token", "accessToken", "auth_token"]
                .iter()
                .find_map(|key| storage.get(*key))
                .cloned()
                .unwrap_or_default()
        };
        let refresh = if self.kind == "sub2api" {
            storage.get("refresh_token").cloned().unwrap_or_default()
        } else {
            String::new()
        };
        if cookie.is_empty() && access.is_empty() {
            return Ok(None);
        }
        let user_id = storage_user_id(&storage).unwrap_or_default();
        let signature = format!("{cookie}\0{access}\0{user_id}\0{refresh}");
        if self.last_jar_signature.as_deref() == Some(signature.as_str())
            || self
                .jar_retry_at
                .is_some_and(|until| Instant::now() < until)
        {
            return Ok(None);
        }
        let path = if self.kind == "newapi" {
            "/api/user/self"
        } else {
            "/api/v1/auth/me"
        };
        let profile_url = reqwest::Url::parse(&format!(
            "{}{path}",
            self.origin.as_str().trim_end_matches('/')
        ))
        .map_err(|_| BrowserError::InvalidOrigin)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| BrowserError::Protocol)?;
        let mut request = client.get(profile_url);
        if !cookie.is_empty() {
            request = request.header("cookie", &cookie);
        }
        if !access.is_empty() {
            request = request.header("authorization", format!("Bearer {access}"));
        }
        if self.kind == "newapi"
            && let Some(id) = (!user_id.is_empty())
                .then_some(user_id.as_str())
                .or_else(|| {
                    cookie
                        .split(';')
                        .find_map(|part| part.trim().strip_prefix("new-api-user="))
                })
        {
            request = request.header("new-api-user", id);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(_) => {
                self.jar_retry_at = Some(Instant::now() + Duration::from_secs(3));
                return Err(BrowserError::Protocol);
            }
        };
        if !response.status().is_success() {
            self.last_jar_signature = Some(signature);
            self.jar_retry_at = None;
            return Ok(None);
        }
        let answer: Value = match response.json().await {
            Ok(answer) => answer,
            Err(_) => {
                self.jar_retry_at = Some(Instant::now() + Duration::from_secs(3));
                return Err(BrowserError::Protocol);
            }
        };
        let user = answer
            .get("user")
            .filter(|v| v.is_object())
            .unwrap_or(&answer);
        let username = [
            user["username"].as_str(),
            user["email"].as_str(),
            user["display_name"].as_str(),
        ]
        .into_iter()
        .flatten()
        .find(|v| !v.trim().is_empty())
        .unwrap_or_default();
        let user_id = user["id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| user["id"].as_u64().map(|n| n.to_string()))
            .unwrap_or_default();
        if username.is_empty() {
            self.jar_retry_at = Some(Instant::now() + Duration::from_secs(3));
            return Ok(None);
        }
        self.last_jar_signature = Some(signature);
        self.jar_retry_at = None;
        let refresh = refresh.as_str();
        let user_id = if user_id.is_empty() {
            answer
                .get("user")
                .filter(|value| value.is_object())
                .map(|value| &value["id"])
                .unwrap_or(&answer["id"])
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    answer
                        .get("user")
                        .filter(|value| value.is_object())
                        .map(|value| &value["id"])
                        .unwrap_or(&answer["id"])
                        .as_u64()
                        .map(|id| id.to_string())
                })
                .unwrap_or_else(|| {
                    user["id"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| user["id"].as_u64().map(|id| id.to_string()))
                        .unwrap_or_default()
                })
        } else {
            user_id
        };
        Ok(Some(
            json!({"cookie":cookie,"access_token":access,"refresh_token":refresh,"username":username,"user_id":user_id}),
        ))
    }
    async fn page_storage(
        &self,
    ) -> Result<std::collections::HashMap<String, String>, BrowserError> {
        let targets: Value = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|_| BrowserError::Protocol)?
            .get(format!("http://127.0.0.1:{}/json/list", self.port))
            .send()
            .await
            .map_err(|_| BrowserError::Protocol)?
            .json()
            .await
            .map_err(|_| BrowserError::Protocol)?;
        let target = targets
            .as_array()
            .and_then(|all| {
                all.iter().find(|item| {
                    let Some(url) = item["url"].as_str() else {
                        return false;
                    };
                    same_origin(url, &self.origin)
                })
            })
            .ok_or(BrowserError::Protocol)?;
        let ws = target["webSocketDebuggerUrl"]
            .as_str()
            .ok_or(BrowserError::Protocol)?;
        let (mut socket, _) = connect_async(ws)
            .await
            .map_err(|_| BrowserError::Protocol)?;
        socket.send(Message::Text(json!({"id":2,"method":"Runtime.evaluate","params":{"expression":"JSON.stringify(Object.fromEntries(Object.entries(window.localStorage)))","returnByValue":true}}).to_string().into())).await.map_err(|_| BrowserError::Protocol)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(BrowserError::Protocol);
            }
            let message = tokio::time::timeout(remaining, socket.next())
                .await
                .map_err(|_| BrowserError::Protocol)?
                .ok_or(BrowserError::Protocol)?
                .map_err(|_| BrowserError::Protocol)?;
            let Message::Text(raw) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&raw).map_err(|_| BrowserError::Protocol)?;
            if value["id"] == 2 {
                let raw = value["result"]["result"]["value"].as_str().unwrap_or("{}");
                let values: Value =
                    serde_json::from_str(raw).map_err(|_| BrowserError::Protocol)?;
                return Ok(values
                    .as_object()
                    .map(|obj| {
                        obj.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                            .collect()
                    })
                    .unwrap_or_default());
            }
        }
    }
    /// Capture the current sign-in page and optionally forward a small batch of
    /// pointer/keyboard input events over Chrome DevTools Protocol.
    pub async fn mirror(&self, events: &[Value]) -> Result<String, BrowserError> {
        if events.len() > 32 {
            return Err(BrowserError::Protocol);
        }
        let targets: Value = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|_| BrowserError::Protocol)?
            .get(format!("http://127.0.0.1:{}/json/list", self.port))
            .send()
            .await
            .map_err(|_| BrowserError::Protocol)?
            .json()
            .await
            .map_err(|_| BrowserError::Protocol)?;
        let target = targets
            .as_array()
            .and_then(|all| {
                all.iter().find(|item| {
                    item["url"]
                        .as_str()
                        .is_some_and(|url| same_origin(url, &self.origin))
                })
            })
            .ok_or(BrowserError::Protocol)?;
        let ws = target["webSocketDebuggerUrl"]
            .as_str()
            .ok_or(BrowserError::Protocol)?;
        let (mut socket, _) = connect_async(ws)
            .await
            .map_err(|_| BrowserError::Protocol)?;
        let mut id = 10u64;
        for event in events {
            let method = match event["type"].as_str() {
                Some("mouseMoved")
                | Some("mousePressed")
                | Some("mouseReleased")
                | Some("mouseWheel") => "Input.dispatchMouseEvent",
                Some("keyDown") | Some("keyUp") | Some("char") => "Input.dispatchKeyEvent",
                _ => return Err(BrowserError::Protocol),
            };
            let params = if method == "Input.dispatchMouseEvent" {
                let x = event["x"]
                    .as_f64()
                    .filter(|n| n.is_finite() && *n >= 0.0 && *n <= 560.0)
                    .ok_or(BrowserError::Protocol)?;
                let y = event["y"]
                    .as_f64()
                    .filter(|n| n.is_finite() && *n >= 0.0 && *n <= 820.0)
                    .ok_or(BrowserError::Protocol)?;
                let mut params = json!({"type":event["type"],"x":x,"y":y,"button":event.get("button").and_then(Value::as_str).unwrap_or("left"),"clickCount":event.get("click_count").and_then(Value::as_u64).unwrap_or(1)});
                if event["type"] == "mouseWheel" {
                    let dx = event
                        .get("delta_x")
                        .and_then(Value::as_f64)
                        .filter(|n| n.is_finite() && n.abs() <= 1000.0)
                        .unwrap_or(0.0);
                    let dy = event
                        .get("delta_y")
                        .and_then(Value::as_f64)
                        .filter(|n| n.is_finite() && n.abs() <= 1000.0)
                        .unwrap_or(0.0);
                    params["deltaX"] = json!(dx);
                    params["deltaY"] = json!(dy);
                }
                params
            } else {
                let text = event
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if text.len() > 16 {
                    return Err(BrowserError::Protocol);
                }
                json!({"type":event["type"],"text":text,"key":event.get("key").and_then(Value::as_str).unwrap_or(""),"code":event.get("code").and_then(Value::as_str).unwrap_or(""),"windowsVirtualKeyCode":event.get("key_code").and_then(Value::as_u64).unwrap_or(0)})
            };
            socket
                .send(Message::Text(
                    json!({"id":id,"method":method,"params":params})
                        .to_string()
                        .into(),
                ))
                .await
                .map_err(|_| BrowserError::Protocol)?;
            id += 1;
        }
        let shot_id = id;
        socket.send(Message::Text(json!({"id":shot_id,"method":"Page.captureScreenshot","params":{"format":"png","captureBeyondViewport":false}}).to_string().into())).await.map_err(|_| BrowserError::Protocol)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(BrowserError::Protocol);
            }
            let msg = tokio::time::timeout(remaining, socket.next())
                .await
                .map_err(|_| BrowserError::Protocol)?
                .ok_or(BrowserError::Protocol)?
                .map_err(|_| BrowserError::Protocol)?;
            let Message::Text(raw) = msg else {
                continue;
            };
            let value: Value = serde_json::from_str(&raw).map_err(|_| BrowserError::Protocol)?;
            if value["id"].as_u64() == Some(shot_id) {
                return value["result"]["data"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or(BrowserError::Protocol);
            }
        }
    }
    async fn page_ws(&self) -> Result<String, BrowserError> {
        let targets: Value = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|_| BrowserError::Protocol)?
            .get(format!("http://127.0.0.1:{}/json/list", self.port))
            .send()
            .await
            .map_err(|_| BrowserError::Protocol)?
            .json()
            .await
            .map_err(|_| BrowserError::Protocol)?;
        let pages = targets.as_array().into_iter().flatten().filter(|item| {
            item["type"].as_str().is_none_or(|kind| kind == "page")
                && item["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("http://") || url.starts_with("https://"))
        });
        let same = pages.clone().find(|item| {
            item["url"]
                .as_str()
                .is_some_and(|url| same_origin(url, &self.origin))
        });
        let target = same
            .or_else(|| pages.clone().next())
            .or_else(|| targets.as_array().and_then(|all| all.first()))
            .ok_or(BrowserError::Protocol)?;
        target["webSocketDebuggerUrl"]
            .as_str()
            .map(str::to_owned)
            .ok_or(BrowserError::Protocol)
    }
    async fn send_cdp(
        &self,
        commands: &[(u64, &str, Value)],
        timeout: Duration,
    ) -> Result<std::collections::HashMap<u64, Value>, BrowserError> {
        let ws = self.page_ws().await?;
        let (mut socket, _) = connect_async(ws)
            .await
            .map_err(|_| BrowserError::Protocol)?;
        for (id, method, params) in commands {
            socket
                .send(Message::Text(
                    json!({"id":id,"method":method,"params":params})
                        .to_string()
                        .into(),
                ))
                .await
                .map_err(|_| BrowserError::Protocol)?;
        }
        let expected: std::collections::HashSet<u64> =
            commands.iter().map(|(id, _, _)| *id).collect();
        let mut answers = std::collections::HashMap::new();
        let deadline = tokio::time::Instant::now() + timeout;
        while answers.len() < expected.len() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(BrowserError::Protocol);
            }
            let message = tokio::time::timeout(remaining, socket.next())
                .await
                .map_err(|_| BrowserError::Protocol)?
                .ok_or(BrowserError::Protocol)?
                .map_err(|_| BrowserError::Protocol)?;
            let Message::Text(raw) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&raw).map_err(|_| BrowserError::Protocol)?;
            if let Some(id) = value["id"].as_u64()
                && expected.contains(&id)
            {
                if value.get("error").is_some() {
                    return Err(BrowserError::Protocol);
                }
                answers.insert(id, value);
            }
        }
        Ok(answers)
    }
    pub async fn latest_frame(&mut self, since: u64) -> Result<(u64, Vec<u8>), BrowserError> {
        if self.frame_seq > since && !self.frame_jpeg.is_empty() {
            return Ok((self.frame_seq, self.frame_jpeg.clone()));
        }
        let commands = [(
            1,
            "Page.captureScreenshot",
            json!({"format":"jpeg","quality":70,"captureBeyondViewport":false}),
        )];
        let answers = self.send_cdp(&commands, Duration::from_secs(4)).await?;
        let encoded = answers[&1]["result"]["data"]
            .as_str()
            .ok_or(BrowserError::Protocol)?;
        let frame = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| BrowserError::Protocol)?;
        if frame.is_empty() {
            return Err(BrowserError::Protocol);
        }
        if frame != self.frame_jpeg {
            self.frame_seq = self.frame_seq.saturating_add(1);
            self.frame_jpeg = frame;
        }
        if self.frame_seq > since {
            Ok((self.frame_seq, self.frame_jpeg.clone()))
        } else {
            Ok((self.frame_seq, Vec::new()))
        }
    }
    pub async fn dispatch_input(&self, event: &Value) -> Result<bool, BrowserError> {
        let mut commands: Vec<(u64, &str, Value)> = Vec::new();
        match event["type"].as_str() {
            Some("click") => {
                let Some(x) = event["x"]
                    .as_i64()
                    .filter(|x| (0..MIRROR_WIDTH as i64).contains(x))
                else {
                    return Ok(false);
                };
                let Some(y) = event["y"]
                    .as_i64()
                    .filter(|y| (0..MIRROR_HEIGHT as i64).contains(y))
                else {
                    return Ok(false);
                };
                for (index, kind) in ["mousePressed", "mouseReleased"].into_iter().enumerate() {
                    commands.push((
                        index as u64 + 1,
                        "Input.dispatchMouseEvent",
                        json!({
                            "type":kind,
                            "x":x,
                            "y":y,
                            "button":"left",
                            "clickCount":1,
                            "modifiers":0
                        }),
                    ));
                }
            }
            Some("text") => {
                let Some(text) = event["text"]
                    .as_str()
                    .filter(|text| !text.is_empty() && text.chars().count() <= 1000)
                else {
                    return Ok(false);
                };
                commands.push((1, "Input.insertText", json!({"text":text})));
            }
            Some("key") => {
                let Some(key) = event["key"].as_str() else {
                    return Ok(false);
                };
                let Some((virtual_key, code)) = (match key {
                    "Enter" => Some((13, "Enter")),
                    "Tab" => Some((9, "Tab")),
                    "Backspace" => Some((8, "Backspace")),
                    "Escape" => Some((27, "Escape")),
                    "Delete" => Some((46, "Delete")),
                    "ArrowUp" => Some((38, "ArrowUp")),
                    "ArrowDown" => Some((40, "ArrowDown")),
                    "ArrowLeft" => Some((37, "ArrowLeft")),
                    "ArrowRight" => Some((39, "ArrowRight")),
                    "Home" => Some((36, "Home")),
                    "End" => Some((35, "End")),
                    _ => None,
                }) else {
                    return Ok(false);
                };
                for (index, kind) in ["keyDown", "keyUp"].into_iter().enumerate() {
                    commands.push((
                        index as u64 + 1,
                        "Input.dispatchKeyEvent",
                        json!({
                            "type":kind,
                            "key":code,
                            "code":code,
                            "windowsVirtualKeyCode":virtual_key,
                            "nativeVirtualKeyCode":virtual_key,
                            "text":if code == "Enter" && kind == "keyDown" {"\r"} else {""}
                        }),
                    ));
                }
            }
            Some("wheel") => {
                let Some(delta) = event["deltaY"]
                    .as_i64()
                    .filter(|delta| (-2000..=2000).contains(delta))
                else {
                    return Ok(false);
                };
                commands.push((
                    1,
                    "Input.dispatchMouseEvent",
                    json!({
                        "type":"mouseWheel",
                        "x":MIRROR_WIDTH / 2,
                        "y":MIRROR_HEIGHT / 2,
                        "deltaX":0,
                        "deltaY":delta
                    }),
                ));
            }
            _ => return Ok(false),
        }
        self.send_cdp(&commands, Duration::from_secs(4)).await?;
        Ok(true)
    }
    pub async fn focus(&mut self) -> bool {
        if self.child.try_wait().ok().flatten().is_some() {
            return false;
        }
        if self.embedded {
            return true;
        }
        let _ = self
            .send_cdp(
                &[(1, "Page.bringToFront", json!({}))],
                Duration::from_secs(2),
            )
            .await;
        true
    }
    /// Take an authenticated station page over to a visible browser window.
    ///
    /// A station session is a cookie in this capture profile.  Handing it to a
    /// fresh browser would drop the identity that minted it, so the dashboard
    /// is opened in this same browser: the current page navigates to the
    /// console first and the capture window is brought forward.
    pub async fn open_page(&mut self, origin: &str, path: Option<&str>) -> bool {
        let Ok(base) = reqwest::Url::parse(origin) else {
            return false;
        };
        let Ok(capture_origin) = reqwest::Url::parse(self.origin.as_str()) else {
            return false;
        };
        if base.origin() != capture_origin.origin() {
            return false;
        }
        let Ok(target) = station_surface_url(origin, path) else {
            return false;
        };
        if self.embedded {
            // The page host embeds the capture itself, so it keeps showing the
            // page it already owns instead of opening an OS window here.
            return false;
        }
        let Ok(answers) = self
            .send_cdp(
                &[(1, "Page.navigate", json!({"url": target}))],
                Duration::from_secs(4),
            )
            .await
        else {
            return false;
        };
        if answers[&1].get("error").is_some() {
            return false;
        }
        self.focus().await
    }
    /// Install Core's saved station session in this capture profile.
    ///
    /// The sign-in browser is gone by the time a console link is pressed on a
    /// later launch, and a new browser has an empty cookie jar.  The session is
    /// therefore restored into the same origin before the console page loads;
    /// none of these values leave Core's in-process browser control channel.
    pub async fn install_session(
        &mut self,
        cookie: &str,
        access_token: &str,
        refresh_token: &str,
    ) -> bool {
        let Ok(origin) = reqwest::Url::parse(self.origin.as_str()) else {
            return false;
        };
        let url = origin.origin().ascii_serialization();
        let mut commands: Vec<(u64, &str, Value)> = Vec::new();
        let mut id = 1u64;
        for part in cookie.split(';') {
            let Some((name, value)) = part.trim().split_once('=') else {
                continue;
            };
            let (name, value) = (name.trim(), value.trim());
            if name.is_empty() || name.len() > 256 || value.len() > 32768 {
                return false;
            }
            commands.push((
                id,
                "Network.setCookie",
                json!({"name":name,"value":value,"url":url}),
            ));
            id += 1;
        }
        if !access_token.is_empty() || !refresh_token.is_empty() {
            let access = serde_json::to_string(access_token).unwrap_or_default();
            let refresh = serde_json::to_string(refresh_token).unwrap_or_default();
            commands.push((
                id,
                "Runtime.evaluate",
                json!({
                    "expression":format!(
                        "(() => {{ try {{ localStorage.setItem('access_token', {access}); localStorage.setItem('token', {access}); localStorage.setItem('refresh_token', {refresh}); }} catch {{}} return true; }})()"
                    ),
                    "returnByValue":true,
                }),
            ));
        }
        if commands.is_empty() {
            return true;
        }
        match self.send_cdp(&commands, Duration::from_secs(5)).await {
            Ok(answers) => answers.values().all(|answer| answer.get("error").is_none()),
            Err(_) => false,
        }
    }
    pub async fn close(&mut self) {
        self.capture_stop.store(true, Ordering::Release);
        if let Some(task) = self.capture_task.take() {
            task.abort();
        }
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        if let Ok(mut captured) = self.captured.lock() {
            captured.password.clear();
            captured.access_token.clear();
        }
        let _ = std::fs::remove_dir_all(self.profile.path());
    }
    pub fn touch(&mut self) {
        self.last_seen_at = Instant::now();
    }
    pub fn expired(&self) -> bool {
        self.started_at.elapsed() >= Duration::from_secs(600)
            || self.last_seen_at.elapsed() >= Duration::from_secs(90)
    }
}
fn station_surface_url(origin: &str, path: Option<&str>) -> Result<String, BrowserError> {
    let mut url = reqwest::Url::parse(origin).map_err(|_| BrowserError::InvalidOrigin)?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(BrowserError::InvalidOrigin);
    }
    if let Some(path) = path.map(str::trim).filter(|path| !path.is_empty()) {
        let relative = path.trim_start_matches('/');
        if relative
            .split('/')
            .any(|segment| matches!(segment, "." | ".."))
            || path.contains(['?', '#', '\\'])
        {
            return Err(BrowserError::InvalidOrigin);
        }
        let base = url.path().trim_end_matches('/');
        url.set_path(&format!("{base}/{relative}"));
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.as_str().trim_end_matches('/').to_owned())
}
struct BrowserIdentity {
    account_id: String,
    kind: String,
    label: String,
    origin: String,
    username: String,
    pending_account: bool,
    station_id: Option<String>,
    station_name: Option<String>,
    station_type: Option<String>,
    station_origin: Option<String>,
}
impl BrowserIdentity {
    fn from_capture(capture: &Capture) -> Self {
        Self {
            account_id: capture.account_id.clone(),
            kind: capture.kind.clone(),
            label: capture.label.clone(),
            origin: capture.origin.as_str().trim_end_matches('/').to_owned(),
            username: capture.prefill_username.clone(),
            pending_account: capture.pending_account,
            station_id: capture.station_id.clone(),
            station_name: capture.station_name.clone(),
            station_type: capture.station_type.clone(),
            station_origin: capture.station_origin.clone(),
        }
    }
}
async fn accept_browser_session(
    app: &Shared,
    headers: &HeaderMap,
    identity: &BrowserIdentity,
    session: &Value,
    captured_password: &str,
) -> Value {
    match finish_browser_login(app, headers, identity, session, captured_password).await {
        Ok(result) => result,
        Err((code, _)) => json!({
            "protocol_version":1,
            "status":"rejected",
            "code":code
        }),
    }
}
fn browser_host_error(status: StatusCode, code: &str, message: &str) -> Response {
    crate::admin::ipc_error(status, "invalid", code, message, false)
}
fn browser_result_preferences(config: &std::path::Path, account_id: &str) -> (bool, bool) {
    let Ok(raw) = std::fs::read_to_string(crate::relay::data_path(config, "relay-accounts.json"))
    else {
        return (false, false);
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return (false, false);
    };
    doc["accounts"]
        .as_array()
        .and_then(|accounts| accounts.iter().find(|account| account["id"] == account_id))
        .map(|account| {
            (
                account["remember_password"] == true,
                !crate::config::text(&account["password"]).is_empty(),
            )
        })
        .unwrap_or((false, false))
}
async fn finish_browser_login(
    app: &Shared,
    headers: &HeaderMap,
    identity: &BrowserIdentity,
    session: &Value,
    captured_password: &str,
) -> Result<Value, Failure> {
    let username = crate::config::text(&session["username"]);
    let mut payload = json!({
        "account_id":identity.account_id,
        "type":identity.kind,
        "label":identity.label,
        "origin":identity.origin,
        "username":if username.is_empty() { identity.username.as_str() } else { username },
        "cookie":session["cookie"],
        "access_token":session["access_token"],
        "refresh_token":session["refresh_token"],
        "user_id":session["user_id"],
        "pending_account":identity.pending_account,
    });
    for (key, value) in [
        ("station_id", &identity.station_id),
        ("station_name", &identity.station_name),
        ("station_type", &identity.station_type),
        ("station_origin", &identity.station_origin),
    ] {
        if let Some(value) = value {
            payload[key] = value.clone().into();
        }
    }
    let _guard = app.relay_edits.lock().await;
    let (result, account_id) =
        super::remote::login::accept_browser_login(app, headers, &payload).await?;
    if let Err(_) =
        super::remote::login::remember_browser_password(app, &account_id, captured_password)
    {
        // The login itself is already durable; an in-memory convenience
        // capture must not turn that success into a failed sign-in.
    }
    if let Ok(mut core) = app.core.lock() {
        core.record_action_entry(
            "relay_accounts",
            json!({
                "logged_in":true,
                "account_id":account_id,
                "resources_ready":false,
                "resource_count":0
            }),
        );
    }
    let (remember_password, password_saved) = browser_result_preferences(&app.file, &account_id);
    Ok(json!({
        "protocol_version":1,
        "status":"signed_in",
        "account_id":account_id,
        "revision":result["revision"],
        "login_status":result["login_status"],
        "username":result["username"],
        "remember_password":remember_password,
        "can_remember_password":!captured_password.is_empty() || password_saved
    }))
}
async fn remove_capture(app: &Shared, id: &str) {
    let capture = app
        .browser_captures
        .lock()
        .await
        .remove(id)
        .map(|(_, capture)| capture);
    if let Some(capture) = capture {
        capture.lock().await.close().await;
    }
}
async fn poll_capture(
    app: &Shared,
    headers: &HeaderMap,
    id: &str,
    capture: std::sync::Arc<tokio::sync::Mutex<Capture>>,
) -> Value {
    let mut guard = capture.lock().await;
    {
        let captures = app.browser_captures.lock().await;
        if !captures
            .get(id)
            .is_some_and(|(_, current)| std::sync::Arc::ptr_eq(current, &capture))
        {
            return json!({"protocol_version":1,"status":"unknown"});
        }
    }
    if guard.claimed {
        return json!({"protocol_version":1,"status":"waiting"});
    }
    guard.touch();
    if !guard.prefilled && guard.prefill().await.is_ok() {
        guard.prefilled = true;
    }
    if guard.expired() {
        drop(guard);
        remove_capture(app, id).await;
        return json!({"protocol_version":1,"status":"expired"});
    }
    let closed = guard.child.try_wait().ok().flatten().is_some();
    let outcome = guard.verified_session().await;
    match outcome {
        Ok(Some(session)) => {
            guard.claimed = true;
            let identity = BrowserIdentity::from_capture(&guard);
            let captured_password = guard.captured_password();
            drop(guard);
            remove_capture(app, id).await;
            accept_browser_session(app, headers, &identity, &session, &captured_password).await
        }
        _ if closed => {
            drop(guard);
            remove_capture(app, id).await;
            json!({"protocol_version":1,"status":"closed"})
        }
        _ => json!({"protocol_version":1,"status":"waiting"}),
    }
}
fn spawn_browser_poll(
    app: &Shared,
    headers: &HeaderMap,
    id: &str,
    capture: std::sync::Arc<tokio::sync::Mutex<Capture>>,
) -> tokio::sync::oneshot::Receiver<Value> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let app = app.clone();
    let headers = headers.clone();
    let id = id.to_owned();
    tokio::spawn(async move {
        let result = poll_capture(&app, &headers, &id, capture).await;
        let _ = sender.send(result);
    });
    receiver
}
fn page_is_local(headers: &HeaderMap) -> bool {
    if headers.contains_key("x-young-router-page-host") {
        return false;
    }
    let host = headers
        .get("host")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .rsplit_once(':')
        .map_or_else(
            || {
                headers
                    .get("host")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
            },
            |(host, _)| host,
        )
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1")
}

pub async fn handle(
    State(app): State<Shared>,
    Path(operation): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !matches!(
        operation.as_str(),
        "start" | "poll" | "focus" | "frames" | "input" | "mirror" | "cancel" | "dashboard"
    ) {
        return crate::admin::ipc_route_not_found();
    }
    let Some(session) = app.admin.auth(&headers) else {
        return crate::admin::ipc_unauthorized();
    };
    let body = match crate::admin::message::decode_object(&body) {
        Ok(body) => body,
        Err(_) => {
            return browser_host_error(
                StatusCode::BAD_REQUEST,
                "relay_login_failed",
                if matches!(operation.as_str(), "frames" | "input") {
                    "Relay sign-in input is unavailable"
                } else {
                    "Relay login result is invalid"
                },
            );
        }
    };
    match operation.as_str() {
        "start" => {
            let Ok(request) = parse_start(&body, &app.file) else {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay login result is invalid",
                );
            };
            match Capture::launch_for(request, !page_is_local(&headers)).await {
                Ok(capture) => {
                    let id = uuid::Uuid::new_v4().to_string();
                    let browser = capture.browser_name.clone();
                    let capture =
                        std::sync::Arc::new(tokio::sync::Mutex::new(capture));
                    app.browser_captures
                        .lock()
                        .await
                        .insert(id.clone(), (session.to_owned(), capture.clone()));
                    Json(json!({
                        "protocol_version":1,
                        "login_id":id,
                        "browser":browser,
                        "status":"waiting",
                        "mirror":{"width":MIRROR_WIDTH,"height":MIRROR_HEIGHT}
                    }))
                    .into_response()
                }
                Err(BrowserError::Unavailable) => (StatusCode::OK, Json(json!({"protocol_version":1,"status":"unsupported","reason":"no_browser"}))).into_response(),
                Err(BrowserError::LaunchFailed) => (StatusCode::OK, Json(json!({"protocol_version":1,"status":"unsupported","reason":"launch_failed"}))).into_response(),
                Err(_) => browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay login result is invalid",
                ),
            }
        }
        "poll" => {
            if body
                .as_object()
                .is_none_or(|m| m.len() != 1 || !m.contains_key("login_id"))
            {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay login result is invalid",
                );
            }
            let Some(id) = body["login_id"].as_str() else {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay login result is invalid",
                );
            };
            let capture = app
                .browser_captures
                .lock()
                .await
                .get(id)
                .map(|(_, capture)| capture.clone());
            let Some(capture) = capture else {
                return (
                    StatusCode::OK,
                    Json(json!({"protocol_version":1,"status":"unknown"})),
                )
                    .into_response();
            };
            let receive = spawn_browser_poll(&app, &headers, id, capture);
            let result = receive
                .await
                .unwrap_or_else(|_| json!({"protocol_version":1,"status":"closed"}));
            (StatusCode::OK, Json(result)).into_response()
        }
        "focus" => {
            if body
                .as_object()
                .is_none_or(|m| m.len() != 1 || !m.contains_key("login_id"))
            {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay login result is invalid",
                );
            }
            let Some(id) = body["login_id"].as_str() else {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay login result is invalid",
                );
            };
            let capture = app
                .browser_captures
                .lock()
                .await
                .get(id)
                .map(|(_, capture)| capture.clone());
            let focused = match capture {
                Some(capture) => {
                    let mut guard = capture.lock().await;
                    guard.touch();
                    guard.focus().await
                }
                None => false,
            };
            (
                StatusCode::OK,
                Json(json!({"protocol_version":1,"focused":focused})),
            )
                .into_response()
        }
        "frames" => {
            let Some(id) = body["login_id"].as_str() else {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay sign-in window is closed",
                );
            };
            let since = match body.get("since") {
                None => 0,
                Some(value) => match value.as_u64() {
                    Some(value) => value,
                    None => {
                        return browser_host_error(
                            StatusCode::BAD_REQUEST,
                            "relay_login_failed",
                            "Relay sign-in frame is invalid",
                        );
                    }
                },
            };
            let capture = app
                .browser_captures
                .lock()
                .await
                .get(id)
                .map(|(_, capture)| capture.clone());
            let Some(capture) = capture else {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay sign-in window is closed",
                );
            };
            let mut guard = capture.lock().await;
            guard.touch();
            if guard.expired() {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay sign-in window is closed",
                );
            }
            match guard.latest_frame(since).await {
                Ok((seq, frame)) => {
                    let mut response = json!({
                        "protocol_version":1,
                        "status":if frame.is_empty() {"idle"} else {"frame"},
                        "seq":seq,
                        "width":MIRROR_WIDTH,
                        "height":MIRROR_HEIGHT
                    });
                    if !frame.is_empty() {
                        response["frame"] = base64::engine::general_purpose::STANDARD
                            .encode(frame)
                            .into();
                    }
                    (StatusCode::OK, Json(response)).into_response()
                }
                Err(_) => browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay sign-in window is closed",
                ),
            }
        }
        "input" => {
            let Some(id) = body["login_id"].as_str() else {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay sign-in window is closed",
                );
            };
            let Some(event) = body.get("event").filter(|event| event.is_object()) else {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay sign-in input is invalid",
                );
            };
            let capture = app
                .browser_captures
                .lock()
                .await
                .get(id)
                .map(|(_, capture)| capture.clone());
            let Some(capture) = capture else {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay sign-in window is closed",
                );
            };
            let mut guard = capture.lock().await;
            guard.touch();
            if guard.expired() {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay sign-in window is closed",
                );
            }
            match guard.dispatch_input(event).await {
                Ok(dispatched) => (
                    StatusCode::OK,
                    Json(json!({"protocol_version":1,"dispatched":dispatched})),
                )
                    .into_response(),
                Err(_) => browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay sign-in input is unavailable",
                ),
            }
        }
        "mirror" => {
            if body.as_object().is_none_or(|m| {
                !(1..=2).contains(&m.len())
                    || !m.contains_key("login_id")
                    || m.keys()
                        .any(|k| !matches!(k.as_str(), "login_id" | "events"))
            }) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            let Some(id) = body["login_id"].as_str() else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            let events: &[Value] = match body.get("events") {
                Some(value) => {
                    let Some(events) = value.as_array() else {
                        return StatusCode::BAD_REQUEST.into_response();
                    };
                    events
                }
                None => &[],
            };
            if events.len() > 32 {
                return StatusCode::BAD_REQUEST.into_response();
            }
            let capture = app
                .browser_captures
                .lock()
                .await
                .get(id)
                .map(|(_, capture)| capture.clone());
            let Some(capture) = capture else {
                return (
                    StatusCode::OK,
                    Json(json!({"protocol_version":1,"status":"unknown"})),
                )
                    .into_response();
            };
            let guard = capture.lock().await;
            match guard.mirror(events).await {
                Ok(png_base64) => (
                    StatusCode::OK,
                    Json(json!({"protocol_version":1,"status":"waiting","png_base64":png_base64})),
                )
                    .into_response(),
                Err(_) => StatusCode::BAD_REQUEST.into_response(),
            }
        }
        "dashboard" => {
            if body.as_object().is_none_or(|m| {
                m.is_empty()
                    || m.keys().any(|key| {
                        !matches!(
                            key.as_str(),
                            "account_id" | "origin" | "type" | "label" | "dashboard_path"
                        )
                    })
                    || !["account_id", "origin"].iter().all(|key| {
                        m.get(*key)
                            .and_then(Value::as_str)
                            .is_some_and(|value| !value.trim().is_empty())
                    })
                    || m.get("dashboard_path")
                        .is_some_and(|value| !value.is_string() && !value.is_null())
            }) {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay dashboard result is invalid",
                );
            }
            let account_id = body["account_id"].as_str().unwrap_or_default();
            let requested_origin = match crate::relay::normalize_relay_origin(&body["origin"]) {
                Ok(origin) => origin,
                Err(_) => {
                    return browser_host_error(
                        StatusCode::BAD_REQUEST,
                        "relay_login_failed",
                        "Relay dashboard result is invalid",
                    );
                }
            };
            let path = body["dashboard_path"]
                .as_str()
                .map(str::trim)
                .filter(|path| !path.is_empty());
            let captured = app
                .browser_captures
                .lock()
                .await
                .iter()
                .filter(|(_, (owner, _))| owner == &session)
                .map(|(id, (_, capture))| (id.clone(), capture.clone()))
                .collect::<Vec<_>>();
            for (_, capture) in &captured {
                let mut guard = capture.lock().await;
                let same_account = guard.account_id == account_id;
                if !same_account {
                    continue;
                }
                guard.touch();
                let opened = guard.open_page(&requested_origin, path).await;
                return (
                    StatusCode::OK,
                    Json(json!({"protocol_version":1,"opened":opened})),
                )
                    .into_response();
            }

            // The session outlives the sign-in browser: a live account keeps
            // its cookie, while the capture that minted it has already closed.
            // Open a fresh capture for this account and install that session
            // before navigating to the console.  Core holds the credentials;
            // the host never receives them.
            let account = {
                let raw = match super::read(&app.file) {
                    Ok(Some(raw)) => raw,
                    _ => String::new(),
                };
                let Ok(doc) = super::parse(Some(&raw)) else {
                    return browser_host_error(
                        StatusCode::BAD_REQUEST,
                        "relay_login_failed",
                        "Relay dashboard is unavailable",
                    );
                };
                super::rows(&doc, "accounts")
                    .iter()
                    .find(|account| account["id"] == account_id)
                    .map(|account| {
                        let origin = super::rows(&doc, "stations")
                            .iter()
                            .find(|station| station["id"] == account["station_id"])
                            .and_then(|station| station["origin"].as_str())
                            .unwrap_or(requested_origin.as_str())
                            .to_owned();
                        (account.clone(), origin)
                    })
            };
            let Some((account, account_origin)) = account else {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay dashboard is unavailable",
                );
            };
            let kind = crate::config::text(&account["type"]).to_owned();
            let label = crate::config::text(&account["label"]).to_owned();
            let origin = crate::relay::normalize_relay_origin(&json!(account_origin))
                .unwrap_or_else(|_| requested_origin.clone());
            let capture = Capture::launch_for(
                StartRequest {
                    account_id: account_id.to_owned(),
                    origin,
                    kind,
                    label,
                    username: crate::config::text(&account["username"]).to_owned(),
                    password: String::new(),
                    pending_account: false,
                    station_id: None,
                    station_name: None,
                    station_type: None,
                    station_origin: None,
                },
                false,
            )
            .await;
            let Ok(mut capture) = capture else {
                return (
                    StatusCode::OK,
                    Json(json!({"protocol_version":1,"opened":false})),
                )
                    .into_response();
            };
            let account_session = &account["session"];
            let cookie = crate::config::text(&account_session["cookie"]);
            let access = crate::config::text(&account_session["access_token"]);
            if cookie.is_empty() && access.is_empty() {
                capture.close().await;
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay dashboard needs a signed-in session",
                );
            }
            let installed = capture
                .install_session(
                    cookie,
                    access,
                    crate::config::text(&account_session["refresh_token"]),
                )
                .await;
            let opened = installed && capture.open_page(&requested_origin, path).await;
            if opened {
                let id = uuid::Uuid::new_v4().to_string();
                app.browser_captures.lock().await.insert(
                    id,
                    (
                        session.to_owned(),
                        std::sync::Arc::new(tokio::sync::Mutex::new(capture)),
                    ),
                );
            } else {
                capture.close().await;
            }
            (
                StatusCode::OK,
                Json(json!({"protocol_version":1,"opened":opened})),
            )
                .into_response()
        }
        "cancel" => {
            if body
                .as_object()
                .is_none_or(|m| m.len() != 1 || !m.contains_key("login_id"))
            {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay login result is invalid",
                );
            }
            let Some(id) = body["login_id"].as_str() else {
                return browser_host_error(
                    StatusCode::BAD_REQUEST,
                    "relay_login_failed",
                    "Relay login result is invalid",
                );
            };
            let capture = app
                .browser_captures
                .lock()
                .await
                .remove(id)
                .map(|(_, capture)| capture);
            let cancelled = capture.is_some();
            if let Some(capture) = capture {
                capture.lock().await.close().await;
            }
            (
                StatusCode::OK,
                Json(json!({"protocol_version":1,"cancelled":cancelled})),
            )
                .into_response()
        }
        _ => crate::admin::ipc_route_not_found(),
    }
}
fn browser_name(executable: &std::path::Path) -> String {
    let name = executable
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if name.contains("edge") {
        "Edge".into()
    } else if name.contains("brave") {
        "Brave".into()
    } else if name.contains("chromium") {
        "Chromium".into()
    } else {
        "Chrome".into()
    }
}
fn origin_guard(origin: &reqwest::Url, script: &str) -> String {
    let base = origin.origin().ascii_serialization();
    format!(
        "if (location.origin === {}) {{\n{script}\n}}",
        serde_json::to_string(&base).unwrap_or_else(|_| "\"\"".into())
    )
}
fn record_captured_binding(message: &Value, captured: &Arc<StdMutex<CapturedSecrets>>) {
    if message["method"] != "Runtime.bindingCalled" {
        return;
    }
    let Some(payload) = message["params"]["payload"].as_str() else {
        return;
    };
    let Ok(mut captured) = captured.lock() else {
        return;
    };
    match message["params"]["name"].as_str() {
        Some(CAPTURE_BINDING) if !payload.is_empty() => {
            captured.password = payload.to_owned();
        }
        Some(AUTH_BINDING) => {
            let token = payload.trim();
            if !token.is_empty() {
                captured.access_token = token.chars().take(32768).collect();
            }
        }
        _ => {}
    }
}
async fn capture_target(port: u16, origin: &reqwest::Url) -> Option<String> {
    let targets: Value = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let pages: Vec<&Value> = targets
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            item["type"].as_str().is_none_or(|kind| kind == "page")
                && item["webSocketDebuggerUrl"].as_str().is_some()
                && item["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("http://") || url.starts_with("https://"))
        })
        .collect();
    pages
        .iter()
        .find(|item| {
            item["url"]
                .as_str()
                .is_some_and(|url| same_origin(url, origin))
        })
        .or_else(|| pages.first())
        .and_then(|item| item["webSocketDebuggerUrl"].as_str())
        .map(str::to_owned)
}
async fn capture_loop(
    port: u16,
    origin: reqwest::Url,
    captured: Arc<StdMutex<CapturedSecrets>>,
    stop: Arc<AtomicBool>,
) {
    let guarded_password = origin_guard(&origin, CAPTURE_SCRIPT);
    let guarded_auth = origin_guard(&origin, AUTH_CAPTURE_SCRIPT);
    let install = format!("{guarded_password}\n{guarded_auth}");
    while !stop.load(Ordering::Acquire) {
        let Some(ws) = capture_target(port, &origin).await else {
            sleep(Duration::from_millis(400)).await;
            continue;
        };
        let Ok((mut socket, _)) = connect_async(&ws).await else {
            sleep(Duration::from_millis(400)).await;
            continue;
        };
        let commands = [
            json!({"id":1,"method":"Runtime.enable","params":{}}),
            json!({"id":2,"method":"Page.enable","params":{}}),
            json!({"id":3,"method":"Runtime.addBinding","params":{"name":CAPTURE_BINDING}}),
            json!({"id":4,"method":"Runtime.addBinding","params":{"name":AUTH_BINDING}}),
            json!({"id":5,"method":"Page.addScriptToEvaluateOnNewDocument","params":{"source":install}}),
            json!({"id":6,"method":"Runtime.evaluate","params":{"expression":install,"returnByValue":true,"awaitPromise":false}}),
        ];
        let mut sent = true;
        for command in commands {
            if socket
                .send(Message::Text(command.to_string().into()))
                .await
                .is_err()
            {
                sent = false;
                break;
            }
        }
        if !sent {
            sleep(Duration::from_millis(400)).await;
            continue;
        }
        let mut answered = std::collections::HashSet::new();
        let setup_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while answered.len() < 6 && !stop.load(Ordering::Acquire) {
            let remaining = setup_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, socket.next()).await {
                Ok(Some(Ok(Message::Text(raw)))) => {
                    if let Ok(message) = serde_json::from_str::<Value>(&raw) {
                        record_captured_binding(&message, &captured);
                        if let Some(id) = message["id"].as_u64()
                            && (1..=6).contains(&id)
                        {
                            answered.insert(id);
                        }
                    }
                }
                Ok(Some(Ok(_))) => {}
                _ => break,
            }
        }
        while answered.len() == 6 && !stop.load(Ordering::Acquire) {
            match tokio::time::timeout(Duration::from_millis(600), socket.next()).await {
                Ok(Some(Ok(Message::Text(raw)))) => {
                    if let Ok(message) = serde_json::from_str::<Value>(&raw) {
                        record_captured_binding(&message, &captured);
                    }
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(_))) | Ok(None) => break,
                Err(_) => {}
            }
        }
        sleep(Duration::from_millis(400)).await;
    }
}
fn free_port() -> Option<u16> {
    TcpListener::bind(("127.0.0.1", 0))
        .ok()?
        .local_addr()
        .ok()
        .map(|a| a.port())
}
fn find_browser() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        for root in [PathBuf::from("/Applications"), home.join("Applications")] {
            for bundle in [
                "Google Chrome.app/Contents/MacOS/Google Chrome",
                "Chromium.app/Contents/MacOS/Chromium",
                "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "Brave Browser.app/Contents/MacOS/Brave Browser",
            ] {
                candidates.push(root.join(bundle));
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        for base in [
            std::env::var_os("PROGRAMFILES"),
            std::env::var_os("PROGRAMFILES(X86)"),
            std::env::var_os("LOCALAPPDATA"),
        ] {
            if let Some(base) = base {
                for rel in [
                    "Google/Chrome/Application/chrome.exe",
                    "Microsoft/Edge/Application/msedge.exe",
                    "BraveSoftware/Brave-Browser/Application/brave.exe",
                ] {
                    candidates.push(PathBuf::from(&base).join(rel));
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        for name in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "brave-browser",
        ] {
            if let Some(path) = find_on_path(name) {
                candidates.push(path);
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}
#[cfg(target_os = "linux")]
fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}
fn cookie_header_for(cookies: &[Value], host: &str) -> String {
    let host = host.to_ascii_lowercase();
    let mut pairs = std::collections::BTreeMap::<String, String>::new();
    for cookie in cookies {
        let Some(name) = cookie["name"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(value) = cookie["value"].as_str() else {
            continue;
        };
        let domain = cookie["domain"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let bare = domain.trim_start_matches('.');
        if !bare.is_empty() && (host == bare || host.ends_with(&format!(".{bare}"))) {
            pairs.insert(name.to_owned(), value.to_owned());
        }
    }
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}
fn same_origin(candidate: &str, expected: &reqwest::Url) -> bool {
    reqwest::Url::parse(candidate)
        .ok()
        .is_some_and(|candidate| candidate.origin() == expected.origin())
}
fn storage_user_id(storage: &std::collections::HashMap<String, String>) -> Option<String> {
    for key in ["id", "user_id", "userId", "new-api-user"] {
        if let Some(value) = storage
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.trim().is_empty())
        {
            return Some(value.to_owned());
        }
    }
    storage
        .get("user")
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|user| {
            ["id", "user_id", "userId"].iter().find_map(|key| {
                user.get(*key).and_then(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| value.as_u64().map(|n| n.to_string()))
                })
            })
        })
        .filter(|value| !value.trim().is_empty())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cookie_header_obeys_domain_boundaries() {
        let cookies = vec![
            json!({"name":"session","value":"ok","domain":".example.com"}),
            json!({"name":"host","value":"ok2","domain":"login.example.com"}),
            json!({"name":"foreign","value":"no","domain":"notexample.com"}),
        ];
        assert_eq!(
            cookie_header_for(&cookies, "login.example.com"),
            "host=ok2; session=ok"
        );
    }
    #[test]
    fn storage_user_id_accepts_flat_and_nested_profile_shapes() {
        let storage = [("user".to_owned(), r#"{"id":42}"#.to_owned())]
            .into_iter()
            .collect();
        assert_eq!(storage_user_id(&storage), Some("42".to_owned()));
    }
    #[test]
    fn local_storage_target_must_match_full_origin() {
        let expected = reqwest::Url::parse("https://station.example:8443").unwrap();
        assert!(same_origin("https://station.example:8443/login", &expected));
        assert!(!same_origin("http://station.example:8443/login", &expected));
        assert!(!same_origin("https://station.example/login", &expected));
        assert!(!same_origin(
            "https://sub.station.example:8443/login",
            &expected
        ));
        assert!(!same_origin(
            "https://station.example.evil:8443/login",
            &expected
        ));
    }
    #[tokio::test]
    async fn launch_rejects_non_http_origin_before_touching_system() {
        assert!(matches!(
            Capture::launch("file:///tmp/login", "newapi", "", "").await,
            Err(BrowserError::InvalidOrigin)
        ));
    }
    #[test]
    fn pending_account_start_skips_existing_account_matching() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.yaml");
        let mut body = json!({
            "account_id":"login-pending",
            "type":"sub2api",
            "label":"Station",
            "origin":"https://relay.example.test",
            "pending_account":true,
            "station_id":"site",
            "station_name":"Station",
            "station_type":"sub2api",
            "station_origin":"https://relay.example.test",
        });
        let request = parse_start(&body, &config).unwrap();
        assert_eq!(request.kind, "sub2api");
        assert!(request.pending_account);
        assert!(request.username.is_empty());
        assert!(request.password.is_empty());
        body["pending_account"] = json!(false);
        assert!(parse_start(&body, &config).is_err());
        body["pending_account"] = json!(true);
        body["remember_password"] = json!(false);
        assert!(parse_start(&body, &config).is_err());
    }
    #[test]
    fn browser_capture_records_passwords_and_bearer_tokens_without_returning_them() {
        let captured = Arc::new(StdMutex::new(CapturedSecrets::default()));
        record_captured_binding(
            &json!({
                "method":"Runtime.bindingCalled",
                "params":{"name":CAPTURE_BINDING,"payload":"typed-secret"}
            }),
            &captured,
        );
        record_captured_binding(
            &json!({
                "method":"Runtime.bindingCalled",
                "params":{"name":AUTH_BINDING,"payload":" page-token "}
            }),
            &captured,
        );
        let values = captured.lock().unwrap();
        assert_eq!(values.password, "typed-secret");
        assert_eq!(values.access_token, "page-token");
        assert!(CAPTURE_SCRIPT.contains("document.addEventListener('input', read, true)"));
        assert!(CAPTURE_SCRIPT.contains("window.__youngRouterCapturePassword(node.value)"));
        assert!(AUTH_CAPTURE_SCRIPT.contains("XMLHttpRequest.prototype.setRequestHeader"));
        assert!(AUTH_CAPTURE_SCRIPT.contains("window.fetch"));
        let origin = reqwest::Url::parse("https://relay.example.test/login").unwrap();
        let guarded = origin_guard(&origin, CAPTURE_SCRIPT);
        assert!(guarded.contains("location.origin === \"https://relay.example.test\""));
    }
}
