use super::{HttpError, coded_error, diagnostic_url, looks_like_vercel_checkpoint};
use anyhow::{Context, Result};
use base64::Engine as _;
use chrono::Utc;
use reqwest::{Client as HttpClient, Method, Url};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fmt, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const HTTP_ERROR_BODY_MAX_BYTES: usize = 4 * 1024;
const RESPONSE_HEADER_MAX_BYTES: usize = 64 * 1024;
const REQUEST_RETRY_ATTEMPTS: usize = 3;
const REQUEST_RETRY_DELAY_SECONDS: u64 = 1;
const BLOCK_RETRY_SECONDS: i64 = 6 * 60 * 60;
const MACOS_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.6 Safari/605.1.15";
const ACCEPT_LANGUAGE: &str = "zh-CN,zh;q=0.9,en;q=0.8";

#[derive(Debug)]
pub(super) struct Reply {
    pub(super) status: u16,
    pub(super) reason: String,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) body: Vec<u8>,
}

impl Reply {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

#[derive(Debug)]
struct TransportError {
    method: String,
    url: Url,
    reason: String,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} failed: {}",
            self.method,
            diagnostic_url(&self.url),
            self.reason
        )
    }
}

impl std::error::Error for TransportError {}

#[derive(Clone)]
pub(super) struct Client {
    inner: HttpClient,
    timeout: f64,
    username: String,
    password: String,
    status: PathBuf,
    remote_key: String,
    blocked_key: String,
}

impl Client {
    pub(super) fn new(
        settings: &Value,
        timeout: f64,
        status: &Path,
        remote_key: String,
    ) -> Result<Self> {
        let inner = HttpClient::builder()
            .redirect(reqwest::redirect::Policy::limited(10))
            .connect_timeout(Duration::from_secs_f64(timeout))
            .timeout(Duration::from_secs_f64(timeout))
            .build()?;
        let username = settings["username"].as_str().unwrap_or_default().to_owned();
        let password = settings["password"].as_str().unwrap_or_default().to_owned();
        let base = Url::parse(&remote_key)?;
        let blocked_key = block_key(&base, &username);
        Ok(Self {
            inner,
            timeout,
            username,
            password,
            status: status.to_path_buf(),
            remote_key,
            blocked_key,
        })
    }

    fn ensure_unblocked(&self) -> Result<()> {
        if blocked(&self.status, &self.remote_key, &self.blocked_key) {
            return Err(coded_error(
                "webdav_sync_failed",
                "WebDAV temporarily blocked",
            ));
        }
        Ok(())
    }

    fn request_headers(
        &self,
        custom: &[(String, String)],
        body_len: Option<usize>,
    ) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        headers.insert("Accept".into(), "*/*".into());
        headers.insert("Accept-Language".into(), ACCEPT_LANGUAGE.into());
        headers.insert("User-Agent".into(), MACOS_USER_AGENT.into());
        for (key, value) in custom {
            if key.eq_ignore_ascii_case("user-agent") {
                continue;
            }
            headers.insert(key.clone(), value.clone());
        }
        if !self.username.is_empty() || !self.password.is_empty() {
            let token = base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", self.username, self.password));
            headers.insert("Authorization".into(), format!("Basic {token}"));
        }
        if let Some(len) = body_len {
            headers.insert("Content-Length".into(), len.to_string());
        }
        headers
    }

    async fn send_once(
        &self,
        method: &str,
        url: &Url,
        data: Option<&[u8]>,
        headers: &[(String, String)],
        max_bytes: usize,
    ) -> Result<Reply> {
        let method_value = Method::from_bytes(method.as_bytes())?;
        let request_headers = self.request_headers(headers, data.map(<[u8]>::len));
        let mut request = self.inner.request(method_value, url.clone());
        for (key, value) in &request_headers {
            request = request.header(key, value);
        }
        if let Some(data) = data {
            request = request.body(data.to_vec());
        }
        let mut response = request.send().await.map_err(|error| TransportError {
            method: method.to_owned(),
            url: url.clone(),
            reason: format!("{:#}", error.without_url()),
        })?;
        let status = response.status().as_u16();
        let reason = response
            .status()
            .canonical_reason()
            .unwrap_or("HTTP Error")
            .to_owned();
        let response_headers: BTreeMap<String, String> = response
            .headers()
            .iter()
            .filter_map(|(key, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (key.as_str().to_ascii_lowercase(), value.to_owned()))
            })
            .collect();
        if (200..300).contains(&status) {
            let body = read_limited(&mut response, max_bytes, method, url, false).await?;
            return Ok(Reply {
                status,
                reason,
                headers: response_headers,
                body,
            });
        }
        let body =
            read_limited(&mut response, HTTP_ERROR_BODY_MAX_BYTES, method, url, true).await?;
        let retry_header = response_headers.get("retry-after").map(String::as_str);
        if should_block(status, &body) {
            let until = block_deadline(retry_header);
            record_block(&self.status, &self.remote_key, &self.blocked_key, until)?;
        }
        Ok(Reply {
            status,
            reason,
            headers: response_headers,
            body,
        })
    }

    pub(super) async fn request_raw(
        &self,
        method: &str,
        url: &Url,
        data: Option<Vec<u8>>,
        headers: &[(String, String)],
        max_bytes: usize,
    ) -> Result<Reply> {
        let mut retryable = None;
        for attempt in 1..=REQUEST_RETRY_ATTEMPTS {
            self.ensure_unblocked()?;
            match self
                .send_once(method, url, data.as_deref(), headers, max_bytes)
                .await
            {
                Ok(reply) if reply.status == 403 && looks_like_vercel_checkpoint(&reply.body) => {
                    let error: anyhow::Error = HttpError {
                        method: method.to_owned(),
                        url: url.clone(),
                        status: reply.status,
                        reason: reply.reason,
                        body: reply.body,
                    }
                    .into();
                    retryable = Some(error);
                    if attempt < REQUEST_RETRY_ATTEMPTS {
                        tokio::time::sleep(Duration::from_secs(
                            REQUEST_RETRY_DELAY_SECONDS * attempt as u64,
                        ))
                        .await;
                        continue;
                    }
                    break;
                }
                Ok(reply) => return Ok(reply),
                Err(error) => {
                    let transport_retry = error
                        .downcast_ref::<TransportError>()
                        .is_some_and(|error| retryable_transport(&error.reason));
                    if transport_retry {
                        retryable = Some(error);
                        if attempt < REQUEST_RETRY_ATTEMPTS {
                            tokio::time::sleep(Duration::from_secs(
                                REQUEST_RETRY_DELAY_SECONDS * attempt as u64,
                            ))
                            .await;
                            continue;
                        }
                        break;
                    }
                    return Err(error);
                }
            }
        }
        let original = retryable.expect("retryable WebDAV error");
        let Some(curl) = curl_binary() else {
            return Err(original);
        };
        self.curl_request(&curl, method, url, data.as_deref(), headers, max_bytes)
            .await
    }

    pub(super) async fn request(
        &self,
        method: &str,
        url: &Url,
        data: Option<Vec<u8>>,
        headers: &[(String, String)],
        max_bytes: usize,
    ) -> Result<Reply> {
        let reply = self
            .request_raw(method, url, data, headers, max_bytes)
            .await?;
        if (200..300).contains(&reply.status) {
            Ok(reply)
        } else {
            Err(HttpError {
                method: method.to_owned(),
                url: url.clone(),
                status: reply.status,
                reason: reply.reason,
                body: reply.body,
            }
            .into())
        }
    }

    pub(super) async fn get(&self, url: &Url, max_bytes: usize) -> Result<Reply> {
        self.request("GET", url, None, &[], max_bytes).await
    }

    pub(super) async fn head(&self, url: &Url) -> Result<Reply> {
        self.request("HEAD", url, None, &[], 4 * 1024).await
    }

    pub(super) async fn put(&self, url: &Url, data: Vec<u8>, content_type: &str) -> Result<Reply> {
        self.request(
            "PUT",
            url,
            Some(data),
            &[("Content-Type".into(), content_type.into())],
            HTTP_ERROR_BODY_MAX_BYTES,
        )
        .await
    }

    pub(super) async fn delete(&self, url: &Url) -> Result<Reply> {
        self.request("DELETE", url, None, &[], HTTP_ERROR_BODY_MAX_BYTES)
            .await
    }

    async fn curl_request(
        &self,
        binary: &Path,
        method: &str,
        url: &Url,
        data: Option<&[u8]>,
        headers: &[(String, String)],
        max_bytes: usize,
    ) -> Result<Reply> {
        let dir = tempfile::Builder::new()
            .prefix("litellm-webdav-")
            .tempdir()?;
        let header_path = dir.path().join("headers.txt");
        let config_path = dir.path().join("curl.conf");
        let body_path = dir.path().join("body.bin");
        fs::write(&header_path, b"")?;
        fs::write(&body_path, b"")?;
        set_private(&header_path)?;
        set_private(&body_path)?;
        let request_headers = self.request_headers(headers, data.map(<[u8]>::len));
        let mut config = vec![
            "silent".to_owned(),
            "show-error".to_owned(),
            "location".to_owned(),
            format!("request = {}", config_quote(method)),
            format!("url = {}", config_quote(url.as_str())),
            format!(
                "connect-timeout = {}",
                config_quote(&python_float(self.timeout.min(120.0).max(1.0)))
            ),
            format!(
                "max-time = {}",
                config_quote(&python_float(self.timeout.min(600.0).max(1.0)))
            ),
            format!(
                "max-filesize = {}",
                config_quote(&max_bytes.saturating_add(1).to_string())
            ),
            format!(
                "dump-header = {}",
                config_quote(&header_path.to_string_lossy())
            ),
            format!("output = {}", config_quote(&body_path.to_string_lossy())),
            "write-out = \"%{http_code}\"".into(),
        ];
        for (key, value) in &request_headers {
            config.push(format!(
                "header = {}",
                config_quote(&format!("{key}: {value}"))
            ));
        }
        if let Some(data) = data {
            let data_path = dir.path().join("data.bin");
            fs::write(&data_path, data)?;
            set_private(&data_path)?;
            config.push(format!("data-binary = @{}", data_path.to_string_lossy()));
        }
        fs::write(&config_path, config.join("\n") + "\n")?;
        set_private(&config_path)?;
        let binary = binary.to_path_buf();
        let config_for_command = config_path.clone();
        let output = tokio::task::spawn_blocking(move || {
            Command::new(binary)
                .arg("--config")
                .arg(config_for_command)
                .output()
        })
        .await
        .context("curl task failed")??;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let status_text: String = stdout
            .trim()
            .chars()
            .rev()
            .take(3)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let status = status_text.parse::<u16>().unwrap_or(0);
        let (header_data, headers_oversized) =
            read_file_limited(&header_path, RESPONSE_HEADER_MAX_BYTES)?;
        if headers_oversized {
            return Err(limit_error(method, url, RESPONSE_HEADER_MAX_BYTES, true));
        }
        let (status_line, response_headers) = parse_curl_header_blocks(&header_data);
        if (200..300).contains(&status) {
            let (body, oversized) = read_file_limited(&body_path, max_bytes)?;
            if oversized || output.status.code() == Some(63) {
                return Err(limit_error(method, url, max_bytes, false));
            }
            if !output.status.success() {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                return Err(coded_error(
                    "webdav_sync_failed",
                    format!(
                        "{} {} failed: {}",
                        method,
                        diagnostic_url(url),
                        if detail.is_empty() {
                            "curl request failed"
                        } else {
                            &detail
                        }
                    ),
                ));
            }
            return Ok(Reply {
                status,
                reason: reqwest::StatusCode::from_u16(status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
                    .unwrap_or("HTTP Error")
                    .to_owned(),
                headers: response_headers,
                body,
            });
        }
        if status != 0 {
            let (body, _) = read_file_limited(&body_path, HTTP_ERROR_BODY_MAX_BYTES)?;
            let retry_header = response_headers.get("retry-after").map(String::as_str);
            if should_block(status, &body) {
                let until = block_deadline(retry_header);
                record_block(&self.status, &self.remote_key, &self.blocked_key, until)?;
            }
            let reason = if let Some(reason) = status_reason(&status_line) {
                reason
            } else {
                reqwest::StatusCode::from_u16(status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
                    .unwrap_or("HTTP Error")
                    .to_owned()
            };
            return Ok(Reply {
                status,
                reason,
                headers: response_headers,
                body,
            });
        }
        if output.status.code() == Some(63) {
            return Err(limit_error(method, url, max_bytes, false));
        }
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(coded_error(
            "webdav_sync_failed",
            format!(
                "{} {} failed: {}",
                method,
                diagnostic_url(url),
                if detail.is_empty() {
                    "curl request failed"
                } else {
                    &detail
                }
            ),
        ))
    }
}

pub(super) fn blocked(status: &Path, remote_key: &str, blocked_key: &str) -> bool {
    let Ok(data) = fs::read(status) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&data) else {
        return false;
    };
    if value["blocked_until"].as_i64().unwrap_or_default() <= Utc::now().timestamp() {
        return false;
    }
    if let Some(stored_key) = value["blocked_key"].as_str() {
        return stored_key == blocked_key;
    }
    let stored = value["remote_url"].as_str().unwrap_or_default();
    if stored == remote_key {
        return true;
    }
    Url::parse(stored).ok().is_some_and(|stored| {
        Url::parse(remote_key).ok().is_some_and(|current| {
            stored.scheme() == current.scheme()
                && stored.host_str() == current.host_str()
                && stored.port_or_known_default() == current.port_or_known_default()
        })
    })
}

fn block_key(url: &Url, username: &str) -> String {
    let mut authority = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if let Some(port) = url.port() {
        authority.push(':');
        authority.push_str(&port.to_string());
    }
    format!(
        "{}|{}|{}",
        url.scheme().to_ascii_lowercase(),
        authority,
        username
    )
}

pub(super) fn record_block(
    status: &Path,
    remote_key: &str,
    blocked_key: &str,
    until: i64,
) -> Result<()> {
    let mut value: Value = fs::read(status)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    value["remote_url"] = remote_key.into();
    value["blocked_key"] = blocked_key.into();
    value["blocked_until"] = until.into();
    crate::config::save(status, &value.to_string())
}

async fn read_limited(
    response: &mut reqwest::Response,
    max_bytes: usize,
    method: &str,
    url: &Url,
    prefix: bool,
) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while prefix && body.len() >= max_bytes {
        break;
    }
    loop {
        let Some(chunk) = response.chunk().await.map_err(|error| TransportError {
            method: method.to_owned(),
            url: url.clone(),
            reason: format!("{:#}", error.without_url()),
        })?
        else {
            break;
        };
        if prefix {
            let take = chunk.len().min(max_bytes.saturating_sub(body.len()));
            body.extend_from_slice(&chunk[..take]);
            if body.len() >= max_bytes {
                break;
            }
        } else {
            if body.len().saturating_add(chunk.len()) > max_bytes {
                return Err(limit_error(method, url, max_bytes, false));
            }
            body.extend_from_slice(&chunk);
        }
    }
    Ok(body)
}

fn limit_error(method: &str, url: &Url, max_bytes: usize, headers: bool) -> anyhow::Error {
    let kind = if headers {
        "response headers"
    } else {
        "response"
    };
    coded_error(
        "webdav_sync_failed",
        format!(
            "{} {} failed: {kind} exceeds the {max_bytes}-byte limit",
            method,
            diagnostic_url(url)
        ),
    )
}

fn should_block(status: u16, body: &[u8]) -> bool {
    // Only the sync host's documented 503 marker starts the long cooldown;
    // ordinary 429/503 answers stay regular HTTP errors.
    if status != 503 {
        return false;
    }
    let text = String::from_utf8_lossy(body);
    [
        "BlockedTemporarily",
        "Too many requests are received recently",
        "访问太频繁",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

fn block_deadline(retry_header: Option<&str>) -> i64 {
    // The host supplies numeric seconds. Any other value uses the full window.
    let now = Utc::now().timestamp();
    let seconds = retry_header
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|seconds| *seconds > 0.0)
        .map(|seconds| seconds.clamp(60.0, BLOCK_RETRY_SECONDS as f64).ceil() as i64)
        .unwrap_or(BLOCK_RETRY_SECONDS);
    now.saturating_add(seconds)
}

fn retryable_transport(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    [
        "unexpected_eof",
        "eof occurred in violation of protocol",
        "connection reset",
        "connection aborted",
        "remote end closed",
        "temporarily unavailable",
        "timed out",
        "timeout",
    ]
    .iter()
    .any(|marker| reason.contains(marker))
}

fn curl_binary() -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os("LITELLM_WEBDAV_CURL") {
        let configured = configured.to_string_lossy().trim().to_owned();
        if !configured.is_empty() {
            let path = PathBuf::from(configured);
            return executable(&path).then_some(path);
        }
    }
    let paths = std::env::var_os("PATH").unwrap_or_default();
    for directory in std::env::split_paths(&paths) {
        let candidate = directory.join("curl");
        if executable(&candidate) {
            return Some(candidate);
        }
    }
    let fallback = PathBuf::from("/usr/bin/curl");
    executable(&fallback).then_some(fallback)
}

fn executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn config_quote(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], "");
    format!("\"{escaped}\"")
}

fn python_float(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

fn set_private(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn read_file_limited(path: &Path, max_bytes: usize) -> Result<(Vec<u8>, bool)> {
    use std::io::Read;
    if !path.try_exists()? {
        return Ok((Vec::new(), false));
    }
    let size_oversized = fs::metadata(path)?.len() > max_bytes as u64;
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut data)?;
    let oversized = size_oversized || data.len() > max_bytes;
    data.truncate(max_bytes);
    Ok((data, oversized))
}

fn parse_curl_header_blocks(data: &[u8]) -> (String, BTreeMap<String, String>) {
    let text = String::from_utf8_lossy(data).replace("\r\n", "\n");
    let blocks: Vec<&str> = text
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .collect();
    let Some(block) = blocks.last() else {
        return (String::new(), BTreeMap::new());
    };
    let mut lines = block.lines();
    let status_line = lines.next().unwrap_or_default().trim().to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    (status_line, headers)
}

fn status_reason(status_line: &str) -> Option<String> {
    let mut parts = status_line.splitn(3, char::is_whitespace);
    let _protocol = parts.next()?;
    let _status = parts.next()?;
    parts
        .next()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn success_body_limit_stops_at_one_byte_past_the_limit() {
        let response = axum::http::Response::builder()
            .status(200)
            .body(reqwest::Body::from(vec![b'x'; 1_000_000]))
            .unwrap();
        let mut response = reqwest::Response::from(response);
        let error = read_limited(
            &mut response,
            4,
            "GET",
            &Url::parse("https://example.com/dav/file.json").unwrap(),
            false,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("4-byte limit"));
    }

    #[tokio::test]
    async fn error_body_reader_takes_only_the_checkpoint_prefix() {
        let response = axum::http::Response::builder()
            .status(500)
            .body(reqwest::Body::from(vec![b'e'; 1_000_000]))
            .unwrap();
        let mut response = reqwest::Response::from(response);
        let body = read_limited(
            &mut response,
            4096,
            "GET",
            &Url::parse("https://example.com/dav/file.json").unwrap(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(body.len(), 4096);
    }

    #[test]
    fn curl_config_quote_removes_line_breaks_and_escapes_quotes() {
        assert_eq!(config_quote("a\"b\\c\r\nd"), "\"a\\\"b\\\\cd\"");
    }

    #[test]
    fn blocked_accounts_are_scoped_by_origin_port_and_username() {
        let dir = tempfile::tempdir().unwrap();
        let status = dir.path().join("status.json");
        let url = Url::parse("https://example.com:8443/dav/config.json").unwrap();
        let account = block_key(&url, "alice");
        assert_eq!(account, "https|example.com:8443|alice");
        record_block(
            &status,
            &super::super::redacted_url(&url),
            &account,
            Utc::now().timestamp() + 3600,
        )
        .unwrap();
        assert!(blocked(
            &status,
            &super::super::redacted_url(&url),
            &block_key(&url, "alice")
        ));
        assert!(!blocked(
            &status,
            &super::super::redacted_url(&url),
            &block_key(&url, "bob")
        ));
        assert!(!blocked(
            &status,
            &super::super::redacted_url(&url),
            "https|example.com:9443|alice"
        ));
    }

    #[test]
    fn only_documented_rate_limit_answers_enter_cooldown() {
        assert!(should_block(
            503,
            b"<s:exception>BlockedTemporarily</s:exception>"
        ));
        assert!(should_block(
            503,
            b"Too many requests are received recently"
        ));
        assert!(should_block(503, "访问太频繁".as_bytes()));
        assert!(!should_block(503, b""));
        assert!(!should_block(503, b"Service Unavailable"));
        assert!(!should_block(503, b"blockedtemporarily"));
        assert!(!should_block(
            429,
            b"Too many requests are received recently"
        ));
    }

    #[test]
    fn retry_after_accepts_only_bounded_seconds() {
        for (header, expected) in [
            ("5", 60),
            ("43200", BLOCK_RETRY_SECONDS),
            ("0", BLOCK_RETRY_SECONDS),
            ("Wed, 21 Oct 2026 07:28:00 GMT", BLOCK_RETRY_SECONDS),
        ] {
            let before = Utc::now().timestamp();
            let deadline = block_deadline(Some(header));
            let after = Utc::now().timestamp();
            assert!(
                deadline >= before + expected && deadline <= after + expected,
                "{header}: {deadline} not around {before}..{after} + {expected}"
            );
        }
    }

    #[tokio::test]
    async fn request_retries_vercel_checkpoint_then_succeeds() {
        use axum::{Router, http::StatusCode, response::IntoResponse};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::SeqCst},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let app = Router::new().fallback(move || {
            let seen = seen.clone();
            async move {
                if seen.fetch_add(1, SeqCst) == 0 {
                    (
                        StatusCode::FORBIDDEN,
                        "<title>Vercel Security Checkpoint</title>",
                    )
                        .into_response()
                } else {
                    (StatusCode::OK, "ok").into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let url = Url::parse(&format!("http://{address}/file.json")).unwrap();
        let client = Client::new(
            &json!({"username":"webdav","password":"token"}),
            30.0,
            &dir.path().join("status.json"),
            super::super::redacted_url(&url),
        )
        .unwrap();
        let reply = client.get(&url, 1024).await.unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, b"ok");
        assert_eq!(calls.load(SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn generic_rate_limit_responses_do_not_block_the_account() {
        use axum::{Router, http::StatusCode, response::IntoResponse};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::SeqCst},
        };
        for (status, retry_after, body) in [
            (
                StatusCode::TOO_MANY_REQUESTS,
                Some("43200"),
                "Too Many Requests",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("43200"),
                "Service Unavailable",
            ),
            (StatusCode::SERVICE_UNAVAILABLE, None, "try again soon"),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let app = Router::new().fallback(move || {
                let seen = seen.clone();
                async move {
                    seen.fetch_add(1, SeqCst);
                    let mut reply = (status, body).into_response();
                    if let Some(retry_after) = retry_after {
                        reply
                            .headers_mut()
                            .insert("retry-after", retry_after.parse().unwrap());
                    }
                    reply
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let dir = tempfile::tempdir().unwrap();
            let status_path = dir.path().join("status.json");
            let url = Url::parse(&format!("http://{address}/file.json")).unwrap();
            let client = Client::new(
                &json!({}),
                30.0,
                &status_path,
                super::super::redacted_url(&url),
            )
            .unwrap();
            for expected in 1..=2 {
                let error = client.get(&url, 1024).await.unwrap_err();
                assert_eq!(http_status_for_test(&error), Some(status.as_u16()));
                assert!(!status_path.exists());
                assert_eq!(calls.load(SeqCst), expected);
            }
            server.abort();
        }
    }

    fn http_status_for_test(error: &anyhow::Error) -> Option<u16> {
        error.downcast_ref::<HttpError>().map(|error| error.status)
    }

    #[tokio::test]
    async fn request_follows_redirects_like_urllib() {
        use axum::{
            Router,
            http::{StatusCode, header},
            response::IntoResponse,
        };
        let app = Router::new().fallback(|uri: axum::http::Uri| async move {
            if uri.path() == "/start" {
                (StatusCode::FOUND, [(header::LOCATION, "/final")], "").into_response()
            } else if uri.path() == "/final" {
                (StatusCode::OK, "ok").into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let url = Url::parse(&format!("http://{address}/start")).unwrap();
        let client = Client::new(
            &json!({}),
            30.0,
            &dir.path().join("status.json"),
            super::super::redacted_url(&url),
        )
        .unwrap();
        let reply = client.get(&url, 1024).await.unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, b"ok");
        server.abort();
    }

    #[tokio::test]
    async fn curl_fallback_rejects_response_limit_exit_and_uses_max_plus_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("curl");
        fs::write(
            &fake,
            "#!/bin/sh\ngrep -q 'max-filesize = \"5\"' \"$2\" || exit 2\nprintf '200'\nexit 63\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let url = Url::parse("https://example.com/dav/resource/file.json").unwrap();
        let client = Client::new(
            &json!({}),
            30.0,
            &dir.path().join("status.json"),
            super::super::redacted_url(&url),
        )
        .unwrap();
        let error = client
            .curl_request(&fake, "GET", &url, None, &[], 4)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("4-byte limit"));
    }

    #[tokio::test]
    async fn curl_fallback_rejects_oversized_headers() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("curl");
        fs::write(
            &fake,
            r#"#!/bin/sh
conf="$2"
hdr=$(sed -n 's/^dump-header = "\(.*\)"$/\1/p' "$conf")
head -c 65537 /dev/zero | tr '\0' 'x' > "$hdr"
printf '200'
"#,
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let url = Url::parse("https://example.com/dav/resource/file.json").unwrap();
        let client = Client::new(
            &json!({}),
            30.0,
            &dir.path().join("status.json"),
            super::super::redacted_url(&url),
        )
        .unwrap();
        let error = client
            .curl_request(&fake, "GET", &url, None, &[], 1024)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("response headers exceeds the 65536-byte limit")
        );
    }

    #[tokio::test]
    async fn curl_fallback_rejects_oversized_body_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("curl");
        fs::write(
            &fake,
            r#"#!/bin/sh
conf="$2"
out=$(sed -n 's/^output = "\(.*\)"$/\1/p' "$conf")
printf '12345' > "$out"
printf '200'
"#,
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let url = Url::parse("https://example.com/dav/resource/file.json").unwrap();
        let client = Client::new(
            &json!({}),
            30.0,
            &dir.path().join("status.json"),
            super::super::redacted_url(&url),
        )
        .unwrap();
        let error = client
            .curl_request(&fake, "GET", &url, None, &[], 4)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("4-byte limit"));
    }
}
