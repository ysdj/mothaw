use super::RATE_LIMITED;
use crate::config::save;
use axum::http::{HeaderMap, Method};
use reqwest::Client;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const REQUEST_TIMEOUT_SECONDS: f64 = 12.0;
const READ_ATTEMPT_SECONDS: [f64; 3] = [2.0, 3.0, 4.0];
const OPTIONAL_READ_TIMEOUT_SECONDS: f64 = 2.0;
const PROBE_TIMEOUT_SECONDS: f64 = 3.0;
const REQUEST_INTERVAL_SECONDS: (f64, f64) = (0.5, 1.0);
const RATE_LIMIT_FALLBACK_SECONDS: f64 = 60.0;
const DEFAULT_CREATE_REFUSAL_SECONDS: f64 = 15.0 * 60.0;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const DETECTION_RESPONSE_BYTES: usize = MAX_RESPONSE_BYTES;
const TRANSPORT: super::Failure = ("relay_unreachable", "Relay is unavailable");
const INVALID_RESPONSE: super::Failure = (
    "relay_invalid_response",
    "Relay returned an invalid response",
);
const OPTIONAL_READ_PATHS: [&str; 6] = [
    "/api/user/self",
    "/api/status",
    "/api/v1/user/profile",
    "/api/v1/auth/me",
    "/api/v1/groups/rates",
    "/v1/models",
];

pub(crate) struct RelayResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

#[derive(Clone)]
pub(crate) struct RelayHttp {
    pub(crate) opened_at: chrono::DateTime<chrono::Utc>,
    inner: Arc<Inner>,
}

struct Inner {
    journal: PathBuf,
    state: Mutex<State>,
    write: Mutex<()>,
    read_attempts: Vec<Duration>,
    optional_timeout: Duration,
    request_timeout: Duration,
    probe_timeout: Duration,
    interval: (f64, f64),
}

#[derive(Default)]
struct State {
    locks: BTreeMap<String, Arc<tokio::sync::Mutex<()>>>,
    next_request: BTreeMap<String, Instant>,
    limited_until: BTreeMap<String, f64>,
}

fn journal_path(config: &Path) -> PathBuf {
    config.with_file_name("relay-apply-operations.json")
}

fn wall_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn origin_key(origin: &str) -> Result<String, super::Failure> {
    super::super::station_origin_key(&json!(origin))
}

fn read_journal(path: &Path) -> Result<Option<Value>, super::Failure> {
    if path.is_symlink() {
        return Err(super::IO);
    }
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(super::IO),
    };
    serde_json::from_str(&raw).map(Some).map_err(|_| super::IO)
}

impl RelayHttp {
    pub(crate) fn open(config: &Path) -> Result<Self, super::Failure> {
        let this = Self {
            opened_at: chrono::Utc::now(),
            inner: Arc::new(Inner {
                journal: journal_path(config),
                state: Mutex::new(State::default()),
                write: Mutex::new(()),
                read_attempts: READ_ATTEMPT_SECONDS
                    .into_iter()
                    .map(Duration::from_secs_f64)
                    .collect(),
                optional_timeout: Duration::from_secs_f64(OPTIONAL_READ_TIMEOUT_SECONDS),
                request_timeout: Duration::from_secs_f64(REQUEST_TIMEOUT_SECONDS),
                probe_timeout: Duration::from_secs_f64(PROBE_TIMEOUT_SECONDS),
                interval: REQUEST_INTERVAL_SECONDS,
            }),
        };
        this.restore_from_journal(config)?;
        Ok(this)
    }

    pub(crate) fn restore_from_journal(&self, config: &Path) -> Result<(), super::Failure> {
        let path = journal_path(config);
        let Some(document) = read_journal(&path)? else {
            return Ok(());
        };
        let deadlines = document
            .get("request_cooldowns")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let now = wall_now();
        let mut state = self.inner.state.lock().unwrap();
        for (origin, deadline) in deadlines {
            let Some(deadline) = deadline.as_f64().filter(|value| value.is_finite()) else {
                continue;
            };
            let remaining = deadline - now;
            if remaining <= 0.0 {
                continue;
            }
            let Ok(origin) = origin_key(&origin) else {
                continue;
            };
            let until = state
                .limited_until
                .get(&origin)
                .copied()
                .unwrap_or(0.0)
                .max(deadline);
            state.limited_until.insert(origin.clone(), until);
            let resume = Instant::now()
                + Duration::from_secs_f64((until - now).max(0.0))
                + self.random_gap();
            state.next_request.insert(origin, resume);
        }
        Ok(())
    }

    pub(crate) fn persist_operations(&self, ops: &[Value]) -> Result<(), super::Failure> {
        let _write = self.inner.write.lock().unwrap();
        self.write_journal(Some(ops.to_vec()))
    }

    fn write_journal(&self, operations: Option<Vec<Value>>) -> Result<(), super::Failure> {
        let now = wall_now();
        let (operations, cooldowns) = {
            let mut state = self.inner.state.lock().unwrap();
            state.limited_until.retain(|_, deadline| *deadline > now);
            let cooldowns: BTreeMap<String, f64> = state
                .limited_until
                .iter()
                .map(|(origin, deadline)| (origin.clone(), *deadline))
                .collect();
            drop(state);
            let operations = match operations {
                Some(operations) => operations,
                None => read_journal(&self.inner.journal)?
                    .and_then(|document| {
                        document
                            .get("operations")
                            .and_then(Value::as_array)
                            .cloned()
                    })
                    .unwrap_or_default(),
            };
            (operations, cooldowns)
        };
        save(
            &self.inner.journal,
            &json!({"version":1,"operations":operations,"request_cooldowns":cooldowns}).to_string(),
        )
        .map_err(|_| super::IO)
    }

    fn random_gap(&self) -> Duration {
        let (low, high) = self.inner.interval;
        if high <= low {
            return Duration::from_secs_f64(low.max(0.0));
        }
        let bytes = uuid::Uuid::new_v4();
        let sample = u64::from_le_bytes(bytes.as_bytes()[..8].try_into().expect("uuid bytes"));
        let fraction = sample as f64 / u64::MAX as f64;
        Duration::from_secs_f64((low + (high - low) * fraction).max(0.0))
    }

    pub(crate) fn remaining(&self, origin: &str) -> f64 {
        let Ok(origin) = origin_key(origin) else {
            return 0.0;
        };
        let now = wall_now();
        self.inner
            .state
            .lock()
            .unwrap()
            .limited_until
            .get(&origin)
            .map_or(0.0, |deadline| (deadline - now).max(0.0))
    }

    fn lock_for(&self, origin: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut state = self.inner.state.lock().unwrap();
        state
            .locks
            .entry(origin.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn wait_gap(&self, origin: &str) {
        let delay = self
            .inner
            .state
            .lock()
            .unwrap()
            .next_request
            .get(origin)
            .map(|at| at.saturating_duration_since(Instant::now()))
            .unwrap_or_default();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    fn finish_request(&self, origin: &str) {
        let resume = Instant::now() + self.random_gap();
        self.inner
            .state
            .lock()
            .unwrap()
            .next_request
            .insert(origin.to_owned(), resume);
    }

    fn record_rate_limit(&self, origin: &str, retry_after: f64) -> Result<(), super::Failure> {
        let _write = self.inner.write.lock().unwrap();
        let deadline = wall_now() + retry_after;
        let resume =
            Instant::now() + Duration::from_secs_f64(retry_after.max(0.0)) + self.random_gap();
        {
            let mut state = self.inner.state.lock().unwrap();
            state
                .limited_until
                .entry(origin.to_owned())
                .and_modify(|until| *until = until.max(deadline))
                .or_insert(deadline);
            state.next_request.insert(origin.to_owned(), resume);
        }
        self.write_journal(None)
    }

    fn request_bounds(&self, method: &Method, path: &str) -> Vec<Duration> {
        if *method != Method::GET {
            return vec![self.inner.request_timeout];
        }
        if OPTIONAL_READ_PATHS.contains(&path.split('?').next().unwrap_or(path)) {
            return vec![self.inner.optional_timeout];
        }
        self.inner.read_attempts.clone()
    }

    pub(crate) async fn probe(
        &self,
        client: &Client,
        origin: &str,
        path: &str,
    ) -> Result<RelayResponse, super::Failure> {
        let mut headers = HeaderMap::new();
        headers.insert("cache-control", "no-store".parse().unwrap());
        self.request_with(
            client,
            origin,
            Method::GET,
            path,
            headers,
            None,
            vec![self.inner.probe_timeout],
            DETECTION_RESPONSE_BYTES,
        )
        .await
    }

    // The profile is required for a scheduled balance read, even though it is
    // optional when listing resources interactively.
    pub(super) async fn scheduled_balance(
        &self,
        client: &Client,
        origin: &str,
        path: &str,
        headers: HeaderMap,
    ) -> Result<RelayResponse, super::Failure> {
        self.request_with(
            client,
            origin,
            Method::GET,
            path,
            headers,
            None,
            vec![self.inner.optional_timeout, self.inner.request_timeout],
            MAX_RESPONSE_BYTES,
        )
        .await
    }

    // The same profile endpoint can be an optional balance read. Session
    // verification needs the normal GET retry budget before reporting failure.
    pub(super) async fn session_profile(
        &self,
        client: &Client,
        origin: &str,
        path: &str,
        headers: HeaderMap,
    ) -> Result<RelayResponse, super::Failure> {
        self.request_with(
            client,
            origin,
            Method::GET,
            path,
            headers,
            None,
            self.inner.read_attempts.clone(),
            MAX_RESPONSE_BYTES,
        )
        .await
    }

    pub(crate) async fn request(
        &self,
        client: &Client,
        origin: &str,
        method: Method,
        path: &str,
        headers: HeaderMap,
        body: Option<Value>,
    ) -> Result<RelayResponse, super::Failure> {
        let bounds = self.request_bounds(&method, path);
        self.request_with(
            client,
            origin,
            method,
            path,
            headers,
            body,
            bounds,
            MAX_RESPONSE_BYTES,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn request_with(
        &self,
        client: &Client,
        origin: &str,
        method: Method,
        path: &str,
        mut headers: HeaderMap,
        body: Option<Value>,
        bounds: Vec<Duration>,
        max_bytes: usize,
    ) -> Result<RelayResponse, super::Failure> {
        let key = origin_key(origin)?;
        apply_browser_headers(&mut headers);
        for (index, timeout) in bounds.iter().enumerate() {
            let lock = self.lock_for(&key);
            let _guard = lock.lock().await;
            if self.remaining(origin) > 0.0 {
                return Err(RATE_LIMITED);
            }
            self.wait_gap(&key).await;
            let mut request = client
                .request(
                    method.clone(),
                    format!("{}{}", origin.trim_end_matches('/'), path),
                )
                .headers(headers.clone())
                .timeout(*timeout);
            if let Some(body) = &body {
                request = request.json(body);
            }
            let mut response = match request.send().await {
                Ok(response) => response,
                Err(_) => {
                    self.finish_request(&key);
                    if index + 1 < bounds.len() {
                        continue;
                    }
                    return Err(TRANSPORT);
                }
            };
            let status = response.status().as_u16();
            let response_headers = response.headers().clone();
            let mut bytes = Vec::new();
            let mut too_large = false;
            let mut transport_failed = false;
            loop {
                match response.chunk().await {
                    Ok(Some(part)) => {
                        if bytes.len() + part.len() > max_bytes {
                            too_large = true;
                            break;
                        }
                        bytes.extend_from_slice(&part);
                    }
                    Ok(None) => break,
                    Err(_) => {
                        self.finish_request(&key);
                        if index + 1 < bounds.len() {
                            transport_failed = true;
                            break;
                        }
                        return Err(TRANSPORT);
                    }
                }
            }
            if transport_failed {
                continue;
            }
            if too_large {
                self.finish_request(&key);
                return Err(INVALID_RESPONSE);
            }
            if let Some(retry_after) = rate_limit_delay(status, &bytes, &response_headers) {
                self.record_rate_limit(&key, retry_after)?;
                return Err(RATE_LIMITED);
            }
            self.finish_request(&key);
            return Ok(RelayResponse {
                status,
                headers: response_headers,
                body: bytes,
            });
        }
        Err(TRANSPORT)
    }
}

fn apply_browser_headers(headers: &mut HeaderMap) {
    for (name, value) in [
        ("accept", "application/json"),
        ("accept-language", "zh-CN,zh;q=0.9,en;q=0.8"),
        ("user-agent", crate::gateway::browser_user_agent()),
    ] {
        if !headers.contains_key(name) {
            headers.insert(name, value.parse().expect("static browser header"));
        }
    }
}

fn rate_limit_delay(status: u16, body: &[u8], headers: &HeaderMap) -> Option<f64> {
    let payload = serde_json::from_slice::<Value>(body).ok();
    let data = payload.as_ref().and_then(Value::as_object);
    let code = data
        .and_then(|data| data.get("code"))
        .map(|value| match value {
            Value::String(value) => value.trim().to_ascii_uppercase(),
            Value::Number(value) => value.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    let message = ["message", "msg", "error"]
        .into_iter()
        .filter_map(|key| data.and_then(|data| data.get(key)))
        .map(|value| match value {
            Value::String(value) => value.clone(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let limited = status == 429
        || matches!(
            code.as_str(),
            "429" | "RATE_LIMITED" | "TOO_MANY_REQUESTS" | "API_KEY_CREATE_RATE_LIMITED"
        )
        || [
            "请求过于频繁",
            "请求太频繁",
            "too many requests",
            "rate limit exceeded",
        ]
        .iter()
        .any(|marker| message.contains(marker));
    if !limited {
        return None;
    }
    let stated = retry_after_seconds(payload.as_ref(), headers);
    Some(if stated > 0.0 {
        stated
    } else if code == "API_KEY_CREATE_RATE_LIMITED" {
        DEFAULT_CREATE_REFUSAL_SECONDS
    } else {
        RATE_LIMIT_FALLBACK_SECONDS
    })
}

fn retry_after_seconds(payload: Option<&Value>, headers: &HeaderMap) -> f64 {
    let mut candidates = Vec::new();
    if let Some(data) = payload.and_then(Value::as_object) {
        for key in ["retry_after", "retryAfter", "retry_after_seconds"] {
            if let Some(value) = data.get(key) {
                candidates.push(value.clone());
            }
        }
        if let Some(details) = data.get("details").and_then(Value::as_object) {
            for key in ["retry_after", "retryAfter"] {
                if let Some(value) = details.get(key) {
                    candidates.push(value.clone());
                }
            }
        }
    }
    if let Some(header) = headers.get("retry-after") {
        candidates.push(Value::String(
            header.to_str().unwrap_or_default().to_owned(),
        ));
    }
    candidates
        .into_iter()
        .filter_map(|candidate| match candidate {
            Value::Bool(_) => None,
            Value::Number(number) => number.as_f64(),
            Value::String(value) => value.trim().parse::<f64>().ok().or_else(|| {
                chrono::DateTime::parse_from_rfc2822(value.trim())
                    .ok()
                    .map(|date| date.timestamp() as f64 - wall_now())
            }),
            _ => None,
        })
        .filter(|value| value.is_finite())
        .fold(0.0, f64::max)
}

#[cfg(test)]
pub(super) fn test_http(journal: &Path, interval: (f64, f64)) -> RelayHttp {
    RelayHttp {
        opened_at: chrono::Utc::now(),
        inner: Arc::new(Inner {
            journal: journal.to_path_buf(),
            state: Mutex::new(State::default()),
            write: Mutex::new(()),
            read_attempts: vec![Duration::from_millis(120), Duration::from_millis(250)],
            optional_timeout: Duration::from_millis(120),
            request_timeout: Duration::from_millis(200),
            probe_timeout: Duration::from_millis(120),
            interval,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn retry_after_uses_the_longest_valid_body_or_http_date() {
        let future = SystemTime::now() + Duration::from_secs(120);
        let date = chrono::DateTime::<chrono::Utc>::from(future)
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", date.parse().unwrap());
        let payload = json!({"retry_after":3});
        let delay = retry_after_seconds(Some(&payload), &headers);
        assert!((118.0..=120.0).contains(&delay), "{delay}");
    }

    #[test]
    fn body_rate_limit_markers_and_defaults_match_the_original() {
        let limited = json!({"success":false,"message":"请求过于频繁"});
        let delay = rate_limit_delay(
            200,
            &serde_json::to_vec(&limited).unwrap(),
            &HeaderMap::new(),
        );
        assert_eq!(delay, Some(RATE_LIMIT_FALLBACK_SECONDS));
        let create = json!({"code":"API_KEY_CREATE_RATE_LIMITED"});
        let delay = rate_limit_delay(
            403,
            &serde_json::to_vec(&create).unwrap(),
            &HeaderMap::new(),
        );
        assert_eq!(delay, Some(DEFAULT_CREATE_REFUSAL_SECONDS));
        assert_eq!(rate_limit_delay(200, b"{}", &HeaderMap::new()), None);
    }

    #[test]
    fn restored_cooldowns_expire_and_persist_in_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("router.yaml");
        let journal = journal_path(&config);
        save(
            &journal,
            &json!({"version":1,"operations":[{"id":"op"}],"request_cooldowns":{"https://relay.example.test":wall_now()+60.0}}).to_string(),
        )
        .unwrap();
        let http = RelayHttp::open(&config).unwrap();
        assert!(http.remaining("https://relay.example.test/").ceil() >= 59.0);
        http.record_rate_limit("https://second.example.test", 45.0)
            .unwrap();
        let stored: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
        assert_eq!(stored["operations"], json!([{"id":"op"}]));
        assert!(
            stored["request_cooldowns"]["https://relay.example.test"]
                .as_f64()
                .unwrap()
                > wall_now()
        );
        assert!(
            stored["request_cooldowns"]["https://second.example.test"]
                .as_f64()
                .unwrap()
                > wall_now()
        );
        http.persist_operations(&[]).unwrap();
        let stored: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
        assert_eq!(stored["operations"], json!([]));
        assert!(
            stored["request_cooldowns"]["https://relay.example.test"]
                .as_f64()
                .unwrap()
                > wall_now()
        );
        assert!(
            stored["request_cooldowns"]["https://second.example.test"]
                .as_f64()
                .unwrap()
                > wall_now()
        );
    }

    #[test]
    fn read_and_write_bounds_follow_the_original_attempt_policy() {
        let dir = tempfile::tempdir().unwrap();
        let http = test_http(&dir.path().join("journal.json"), (0.0, 0.0));
        assert_eq!(
            http.request_bounds(&Method::GET, "/api/status"),
            vec![Duration::from_millis(120)]
        );
        assert_eq!(
            http.request_bounds(&Method::GET, "/v1/models"),
            vec![Duration::from_millis(120)]
        );
        assert_eq!(
            http.request_bounds(&Method::GET, "/api/v1/keys?page=1"),
            vec![Duration::from_millis(120), Duration::from_millis(250)]
        );
        assert_eq!(
            http.request_bounds(&Method::POST, "/api/v1/auth/login"),
            vec![Duration::from_millis(200)]
        );
    }

    #[tokio::test]
    async fn dropped_get_is_retried_while_post_is_never_replayed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let get_server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let mut byte = [0_u8; 1];
            let _ = first.read(&mut byte).await;
            drop(first);
            let (mut second, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = second.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
            }
            let body = br#"{"success":true,"data":{}}"#;
            second
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            second.write_all(body).await.unwrap();
            second.shutdown().await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let http = test_http(&dir.path().join("get.json"), (0.0, 0.0));
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let response = http
            .request(
                &client,
                &origin,
                Method::GET,
                "/api/v1/keys?page=1&page_size=100",
                HeaderMap::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        get_server.await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = accepts.clone();
        let post_server = tokio::spawn(async move {
            loop {
                let Ok(Ok((mut stream, _))) =
                    tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
                else {
                    break;
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut byte = [0_u8; 1];
                let _ = stream.read(&mut byte).await;
                drop(stream);
            }
        });
        let result = http
            .request(
                &client,
                &origin,
                Method::POST,
                "/api/token/7/key",
                HeaderMap::new(),
                Some(json!({})),
            )
            .await;
        assert!(result.is_err());
        post_server.await.unwrap();
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn same_origin_requests_are_serial_with_a_gap() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::<(String, Instant)>::new()));
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn({
            let calls = calls.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            async move {
                axum::serve(
                    listener,
                    Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
                        let calls = calls.clone();
                        let active = active.clone();
                        let max_active = max_active.clone();
                        async move {
                            assert!(uri.path().starts_with("/api/"));
                            assert_eq!(headers["accept"], "application/json");
                            assert_eq!(headers["accept-language"], "zh-CN,zh;q=0.9,en;q=0.8");
                            assert_eq!(headers["user-agent"], crate::gateway::browser_user_agent());
                            let now = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            max_active.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                            calls
                                .lock()
                                .unwrap()
                                .push((method.to_string(), Instant::now()));
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                            (StatusCode::OK, Json(json!({"data":{}})).into_response())
                        }
                    }),
                )
                .await
                .unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let http = test_http(&dir.path().join("serial.json"), (0.08, 0.08));
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let send = |method: Method, path: &'static str| {
            let http = &http;
            let client = &client;
            let origin = &origin;
            let body = (method != Method::GET).then(|| json!({}));
            async move {
                http.request(client, origin, method, path, HeaderMap::new(), body)
                    .await
                    .unwrap()
            }
        };
        let (_, _, _, _) = tokio::join!(
            send(Method::GET, "/api/get"),
            send(Method::POST, "/api/post"),
            send(Method::PUT, "/api/put"),
            send(Method::DELETE, "/api/delete"),
        );
        assert_eq!(max_active.load(std::sync::atomic::Ordering::SeqCst), 1);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        for pair in calls.windows(2) {
            assert!(
                pair[1].1.duration_since(pair[0].1) >= Duration::from_millis(70),
                "request gap was too short: {:?}",
                pair[1].1.duration_since(pair[0].1)
            );
        }
        drop(calls);
        upstream.abort();
    }
}
