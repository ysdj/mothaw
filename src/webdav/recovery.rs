use super::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const LEASE_SECONDS: u64 = 120;
const LOGIN_ARTIFACT_PREFIXES: [&str; 2] =
    [".young-router-login-probe-", ".young-router-login-owner-"];
const LOGIN_ARTIFACT_STALE: Duration = Duration::from_secs(10 * 60);
const LOGIN_ARTIFACT_SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
const LOGIN_ARTIFACT_SWEEP_RETRY: Duration = Duration::from_secs(5 * 60);
static LOGIN_ARTIFACT_SWEEPS: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
mod move_claim;

#[derive(Clone)]
pub struct Remote {
    client: http::Client,
    bundle: Url,
    sweep_key: String,
}

fn strict<T: DeserializeOwned>(data: &[u8]) -> Result<T> {
    Ok(serde_json::from_value(strict_json(data)?)?)
}

fn http_failure(method: &str, url: &Url, reply: http::Reply) -> anyhow::Error {
    HttpError {
        method: method.to_owned(),
        url: url.clone(),
        status: reply.status,
        reason: reply.reason,
        body: reply.body,
    }
    .into()
}

fn expect_success(method: &str, url: &Url, reply: http::Reply) -> Result<http::Reply> {
    if (200..300).contains(&reply.status) {
        Ok(reply)
    } else {
        Err(http_failure(method, url, reply))
    }
}

fn header(name: &str, value: impl Into<String>) -> (String, String) {
    (name.into(), value.into())
}

enum LockToken {
    Bracketed,
    Bare(String),
}

fn lock_token(reply: &http::Reply) -> Option<LockToken> {
    let value = reply.header("lock-token")?.trim();
    if let Some(token) = value.strip_prefix('<').and_then(|s| s.strip_suffix('>'))
        && valid_token_uri(token)
    {
        return Some(LockToken::Bracketed);
    }
    if valid_token_uri(value) {
        return Some(LockToken::Bare(value.to_owned()));
    }
    None
}

fn valid_token_uri(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        && !rest.is_empty()
        && !rest
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '<' | '>'))
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    pub at: chrono::DateTime<Utc>,
    pub state: AttemptState,
    pub retry_at: i64,
}

#[derive(Serialize, Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum AttemptState {
    Pending,
    SessionLimit,
    Retry,
}

pub struct Lease {
    conditional: Option<Box<ConditionalLease>>,
    remote: Remote,
    url: Url,
    token: Option<reqwest::header::HeaderValue>,
    deadline: Instant,
}

impl Remote {
    pub fn configured(dir: &Path) -> Result<Option<Self>> {
        if !enabled(dir)? {
            return Ok(None);
        }
        let settings = settings(dir)?;
        if settings["url"].as_str().is_none_or(|s| s.trim().is_empty()) {
            return Ok(None);
        }
        let bundle = endpoint(&settings)?;
        let timeout = sync_timeout(&settings)?;
        let status = status_path(dir);
        let client = http::Client::new(&settings, timeout, &status, redacted_url(&bundle))?;
        let sweep_key = format!(
            "{}\0{}",
            collection_url(&bundle)?,
            settings["username"].as_str().unwrap_or_default()
        );
        Ok(Some(Self {
            client,
            bundle,
            sweep_key,
        }))
    }

    async fn send(
        &self,
        method: &str,
        url: &Url,
        data: Option<Vec<u8>>,
        headers: &[(String, String)],
        max_bytes: usize,
    ) -> Result<http::Reply> {
        self.client
            .request_raw(method, url, data, headers, max_bytes)
            .await
    }

    async fn lock(&self, url: &Url) -> Result<http::Reply> {
        let owner = uuid::Uuid::new_v4().simple();
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner><D:href>young-router:{owner}</D:href></D:owner></D:lockinfo>"#
        );
        self.send(
            "LOCK",
            url,
            Some(body.into_bytes()),
            &[
                header("content-type", "application/xml; charset=utf-8"),
                header("depth", "0"),
                header("timeout", format!("Second-{LEASE_SECONDS}")),
            ],
            DEFAULT_RESPONSE_LIMIT,
        )
        .await
    }

    async fn sweep_login_artifacts(&self) {
        let now = Instant::now();
        let collection = match collection_url(&self.bundle) {
            Ok(collection) => collection,
            Err(_) => return,
        };
        {
            let mut sweeps = LOGIN_ARTIFACT_SWEEPS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if sweeps.get(&self.sweep_key).is_some_and(|next| now < *next) {
                return;
            }
            // Recorded before the request so two concurrent acquisitions do
            // not list the collection at once; a failed listing moves it to
            // the shorter retry window.
            sweeps.insert(self.sweep_key.clone(), now + LOGIN_ARTIFACT_SWEEP_INTERVAL);
        }
        let retry_soon = || {
            let mut sweeps = LOGIN_ARTIFACT_SWEEPS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sweeps.insert(self.sweep_key.clone(), now + LOGIN_ARTIFACT_SWEEP_RETRY);
        };
        let body = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:getlastmodified/><D:resourcetype/></D:prop></D:propfind>"#;
        let reply = match self
            .send(
                "PROPFIND",
                &collection,
                Some(body.as_bytes().to_vec()),
                &[
                    header("content-type", "application/xml; charset=utf-8"),
                    header("depth", "1"),
                ],
                512 * 1024,
            )
            .await
        {
            Ok(reply) => reply,
            Err(_) => return retry_soon(),
        };
        if !matches!(reply.status, 200 | 207) {
            return retry_soon();
        }
        let Ok(text) = std::str::from_utf8(&reply.body) else {
            return retry_soon();
        };
        let Ok(document) = roxmltree::Document::parse(text) else {
            return retry_soon();
        };
        let cutoff = Utc::now() - chrono::Duration::from_std(LOGIN_ARTIFACT_STALE).unwrap();
        for response in document.descendants().filter(|node| {
            node.tag_name()
                .namespace()
                .is_some_and(|namespace| namespace == "DAV:")
                && node.tag_name().name() == "response"
        }) {
            let Some(href) = response
                .descendants()
                .find(|node| {
                    node.tag_name()
                        .namespace()
                        .is_some_and(|namespace| namespace == "DAV:")
                        && node.tag_name().name() == "href"
                })
                .and_then(|node| node.text())
            else {
                continue;
            };
            let path = Url::parse(href)
                .map(|url| url.path().to_owned())
                .unwrap_or_else(|_| href.split(['?', '#']).next().unwrap_or(href).to_owned());
            let name = percent_encoding::percent_decode_str(&path)
                .decode_utf8()
                .ok()
                .map(|value| value.rsplit('/').next().unwrap_or_default().to_owned())
                .unwrap_or_default();
            if !name.ends_with(".json")
                || !LOGIN_ARTIFACT_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
            {
                continue;
            }
            let Some(modified) = response
                .descendants()
                .find(|node| {
                    node.tag_name()
                        .namespace()
                        .is_some_and(|namespace| namespace == "DAV:")
                        && node.tag_name().name() == "getlastmodified"
                })
                .and_then(|node| node.text())
            else {
                // Without a date this could be another machine's live probe.
                continue;
            };
            let stamp = match chrono::DateTime::parse_from_rfc2822(modified.trim()) {
                Ok(stamp) => stamp.with_timezone(&Utc),
                Err(_) => match chrono::NaiveDateTime::parse_from_str(
                    modified.trim(),
                    "%a, %d %b %Y %H:%M:%S",
                ) {
                    Ok(stamp) => stamp.and_utc(),
                    Err(_) => continue,
                },
            };
            if stamp > cutoff {
                continue;
            }
            let Ok(target) = sibling_url(&self.bundle, &name) else {
                continue;
            };
            let _ = self
                .send("DELETE", &target, None, &[], DEFAULT_RESPONSE_LIMIT)
                .await;
        }
    }

    fn login_lease_url(&self, identity: &str) -> Result<Url> {
        let name = self
            .bundle
            .path_segments()
            .and_then(Iterator::last)
            .context("missing WebDAV bundle name")?;
        let name = percent_encoding::percent_decode_str(name).decode_utf8()?;
        let id = digest(&format!("{name}\0{identity}"));
        let mut url = self.bundle.clone();
        url.set_fragment(None);
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid WebDAV URL"))?
            .pop()
            .push(&format!(".young-router-login-{id}.json"));
        Ok(url)
    }

    fn login_claim_url(&self, identity: &str) -> Result<Url> {
        let mut url = self.login_lease_url(identity)?;
        let path = url
            .path()
            .strip_suffix(".json")
            .context("invalid lease URL")?;
        url.set_path(&format!("{path}.claim.json"));
        Ok(url)
    }

    pub async fn discard_login_lease(&self, identity: &str) -> bool {
        let Ok(url) = self.login_claim_url(identity) else {
            return false;
        };
        let (data, tag) = match self.read_claim(&url).await {
            Ok(Some(value)) => value,
            Ok(None) => return true,
            Err(_) => return false,
        };
        let Ok(row) = strict::<Claim>(&data) else {
            return false;
        };
        if row.owner.is_empty() || row.expires_at < 0 || row.attempt().is_err() {
            return false;
        }
        let Some(tag) = tag.filter(|tag| !tag.is_empty()) else {
            return false;
        };
        if row.expires_at > Utc::now().timestamp() {
            return false;
        }
        match self
            .send(
                "DELETE",
                &url,
                None,
                &[header("if-match", tag)],
                DEFAULT_RESPONSE_LIMIT,
            )
            .await
        {
            Ok(response) => response.status == 404 || (200..300).contains(&response.status),
            Err(_) => false,
        }
    }

    pub async fn acquire(&self, identity: &str) -> Result<Option<Lease>> {
        let url = self.login_lease_url(identity)?;
        let start = Instant::now();
        let response = self.lock(&url).await?;
        match response.status {
            423 => return Ok(None),
            403 | 405 | 409 | 501 => return self.conditional(url).await,
            200 | 201 => (),
            status if (200..300).contains(&status) => return self.conditional(url).await,
            _ => return Err(http_failure("LOCK", &url, response)),
        }
        match lock_token(&response) {
            Some(LockToken::Bracketed) => (),
            Some(LockToken::Bare(token)) => {
                if let Ok(token) = reqwest::header::HeaderValue::from_str(&token) {
                    unlock(self, url.clone(), token).await;
                }
                self.discard_empty_lease(&url).await?;
                return self.conditional(url).await;
            }
            None => {
                self.discard_empty_lease(&url).await?;
                return self.conditional(url).await;
            }
        }
        let lease = self.lease(url.clone(), &response, start)?;
        let probe = self.lock(&url).await?;
        // A second grant means the server accepted LOCK as a no-op. Release
        // both grants before attempting the independently verified ETag path.
        if probe.status != 423 {
            if (200..300).contains(&probe.status) {
                match lock_token(&probe) {
                    Some(LockToken::Bracketed) => {
                        if let Ok(extra) = self.lease(url.clone(), &probe, start) {
                            extra.release().await;
                        }
                    }
                    Some(LockToken::Bare(token)) => {
                        if let Ok(token) = reqwest::header::HeaderValue::from_str(&token) {
                            unlock(self, url.clone(), token).await;
                        }
                    }
                    None => (),
                }
            } else if !matches!(probe.status, 403 | 405 | 409 | 501) {
                lease.release().await;
                return Err(http_failure("LOCK", &url, probe));
            }
            lease.release().await;
            self.discard_empty_lease(&url).await?;
            return self.conditional(url).await;
        }
        Ok(Some(lease))
    }

    // LOCK may materialize a zero-byte object. Never delete an attempt record
    // or a replacement another device wrote after the read.
    async fn discard_empty_lease(&self, url: &Url) -> Result<()> {
        let Ok(response) = self
            .send(
                "GET",
                url,
                None,
                &[header("cache-control", "no-cache")],
                1024,
            )
            .await
        else {
            return Ok(());
        };
        if response.status != 200 {
            return Ok(());
        }
        // A released lock may leave whitespace or an explicit unlock marker.
        // Reject duplicate fields, extra recovery metadata and oversized records.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Released {
            unlocked: bool,
        }
        if !response.body.iter().all(u8::is_ascii_whitespace)
            && !serde_json::from_slice::<Released>(&response.body).is_ok_and(|row| row.unlocked)
        {
            return Ok(());
        }
        let headers = response
            .header("etag")
            .map(|tag| vec![header("if-match", tag)])
            .unwrap_or_default();
        let _ = self
            .send("DELETE", url, None, &headers, DEFAULT_RESPONSE_LIMIT)
            .await;
        Ok(())
    }

    fn lease(&self, url: Url, response: &http::Reply, started: Instant) -> Result<Lease> {
        let token = response
            .header("lock-token")
            .filter(|v| {
                v.strip_prefix('<')
                    .and_then(|s| s.strip_suffix('>'))
                    .is_some_and(|s| {
                        s.contains(':')
                            && !s
                                .chars()
                                .any(|c| c.is_whitespace() || matches!(c, '<' | '>'))
                    })
            })
            .context("WebDAV response missing lock token")?
            .to_owned();
        let timeout = response
            .header("timeout")
            .and_then(|s| s.strip_prefix("Second-"))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(LEASE_SECONDS)
            .min(LEASE_SECONDS);
        Ok(Lease {
            remote: self.clone(),
            url,
            token: Some(reqwest::header::HeaderValue::from_str(&token)?),
            conditional: None,
            deadline: started + Duration::from_secs(timeout),
        })
    }

    async fn bundle(&self) -> Result<Option<(Documents, Option<reqwest::header::HeaderValue>)>> {
        let response = self
            .send(
                "GET",
                &self.bundle,
                None,
                &[header("cache-control", "no-cache")],
                LIMIT,
            )
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        let response = expect_success("GET", &self.bundle, response)?;
        let etag = response
            .header("etag")
            .filter(|s| s.starts_with('"') && s.ends_with('"'))
            .and_then(|s| reqwest::header::HeaderValue::from_str(s).ok());
        Ok(Some((decode(&response.body)?, etag)))
    }

    pub async fn relay(&self) -> Result<Option<Value>> {
        let Some((mut documents, _)) = self.bundle().await? else {
            return Ok(None);
        };
        let Some(raw) = documents.remove(NAMES[2]) else {
            return Ok(None);
        };
        let document: Value = strict(raw.as_bytes())?;
        ensure!(
            document.is_object() && document["accounts"].is_array(),
            "WebDAV relay accounts are invalid"
        );
        Ok(Some(document))
    }

    pub async fn publish(
        &self,
        config: &Path,
        update: impl Fn(&mut Value) -> Result<()>,
    ) -> Result<()> {
        // Only a failed precondition proves the write did not commit. Reapply
        // the session change to a fresh bundle, preserving concurrent edits.
        for attempt in 0..3 {
            let (mut docs, etag) = match self.bundle().await? {
                Some((docs, etag)) => (
                    docs,
                    Some(etag.context("WebDAV did not return a strong bundle ETag")?),
                ),
                None => (read(config)?, None),
            };
            let mut relay = if let Some(raw) = docs.get(NAMES[2]) {
                strict(raw.as_bytes())?
            } else {
                json!({"version":3,"stations":[],"accounts":[],"pending_credential_cleanups":[]})
            };
            update(&mut relay)?;
            docs.insert(NAMES[2].into(), serde_json::to_string_pretty(&relay)?);
            let data = encode(&docs)?;
            let mut headers = vec![header("content-type", "application/json; charset=utf-8")];
            if let Some(etag) = etag {
                headers.push(header("if-match", etag.to_str()?));
            } else {
                headers.push(header("if-none-match", "*"));
            }
            let response = self
                .send(
                    "PUT",
                    &self.bundle,
                    Some(data.into_bytes()),
                    &headers,
                    DEFAULT_RESPONSE_LIMIT,
                )
                .await?;
            if response.status == 412 && attempt < 2 {
                continue;
            }
            let response = expect_success("PUT", &self.bundle, response)?;
            ensure!(
                matches!(response.status, 200 | 201 | 204),
                "WebDAV did not commit the bundle"
            );
            return Ok(());
        }
        unreachable!()
    }
}

impl Lease {
    pub async fn attempt(&self) -> Result<Option<Attempt>> {
        if let Some(lease) = &self.conditional {
            return lease.current().await?.0.attempt();
        }
        let response = self
            .remote
            .send(
                "GET",
                &self.url,
                None,
                &[header("cache-control", "no-cache")],
                1024,
            )
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        if !matches!(response.status, 200 | 204) {
            return Err(http_failure("GET", &self.url, response));
        }
        if response.body.is_empty() {
            return Ok(None);
        }
        let attempt: Attempt = strict(&response.body)?;
        ensure!(attempt.retry_at >= 0, "invalid WebDAV login record");
        Ok(Some(attempt))
    }

    pub async fn record(&self, attempt: &Attempt) -> Result<()> {
        if let Some(lease) = &self.conditional {
            return lease.record(attempt).await;
        }
        self.write("PUT", Some(serde_json::to_string(attempt)?))
            .await?;
        ensure!(
            self.deadline.saturating_duration_since(Instant::now()) >= Duration::from_secs(16),
            "WebDAV lease expires before station request can complete"
        );
        Ok(())
    }

    async fn write(&self, method: &str, body: Option<String>) -> Result<()> {
        ensure!(Instant::now() < self.deadline, "WebDAV lease expired");
        let token = self
            .token
            .as_ref()
            .context("WebDAV lease released")?
            .to_str()?;
        let mut headers = vec![header("if", format!("({token})"))];
        if body.is_some() {
            headers.push(header("content-type", "application/json"));
        }
        let response = self
            .remote
            .send(
                method,
                &self.url,
                body.map(String::into_bytes),
                &headers,
                DEFAULT_RESPONSE_LIMIT,
            )
            .await?;
        let response = expect_success(method, &self.url, response)?;
        ensure!(
            matches!(response.status, 200 | 201 | 204),
            "WebDAV did not commit the login record"
        );
        Ok(())
    }

    pub async fn release(mut self) {
        if let Some(lease) = self.conditional.take() {
            let _ = lease.release().await;
        }
        if let Some(token) = self.token.take() {
            unlock(&self.remote, self.url.clone(), token).await;
        }
    }
}

async fn unlock(remote: &Remote, url: Url, token: reqwest::header::HeaderValue) {
    if let Ok(response) = remote
        .send(
            "UNLOCK",
            &url,
            None,
            &[header("lock-token", token.to_str().unwrap_or_default())],
            DEFAULT_RESPONSE_LIMIT,
        )
        .await
        && response.status != 404
    {
        let _ = response;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(lease) = self.conditional.take() {
            tokio::spawn(async move {
                let _ = lease.release().await;
            });
        }
        if let Some(token) = self.token.take() {
            let remote = self.remote.clone();
            let url = self.url.clone();
            tokio::spawn(async move { unlock(&remote, url, token).await });
        }
    }
}

// Conditional leases use the same claim object as the Python client. The
// server must enforce creation AND reject updates using a stale strong ETag.
struct ConditionalLease {
    atomic_move: bool,
    remote: Remote,
    url: Url,
    owner: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    owner: String,
    expires_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<chrono::DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<AttemptState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_at: Option<i64>,
}

impl Claim {
    fn attempt(&self) -> Result<Option<Attempt>> {
        match (self.at, self.state, self.retry_at) {
            (None, None, None) => Ok(None),
            (Some(at), Some(state), Some(retry_at)) if retry_at >= 0 => Ok(Some(Attempt {
                at,
                state,
                retry_at,
            })),
            _ => anyhow::bail!("invalid WebDAV recovery claim"),
        }
    }
}

impl Remote {
    async fn versioned(&self, url: &Url) -> Result<Option<(Vec<u8>, String)>> {
        let Some((data, tag)) = self.read_claim(url).await? else {
            return Ok(None);
        };
        Ok(Some((data, tag.context("strong WebDAV ETag required")?)))
    }
    async fn read_claim(&self, url: &Url) -> Result<Option<(Vec<u8>, Option<String>)>> {
        let response = self
            .send(
                "GET",
                url,
                None,
                &[header("cache-control", "no-cache")],
                1024,
            )
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        if response.status != 200 {
            return Err(http_failure("GET", url, response));
        }
        let tag = response
            .header("etag")
            .filter(|s| {
                s.len() >= 2
                    && s.starts_with('"')
                    && s.ends_with('"')
                    && !s[1..s.len() - 1].contains('"')
            })
            .map(str::to_owned);
        Ok(Some((response.body, tag)))
    }

    async fn compare_write(&self, url: &Url, tag: Option<&str>, data: Vec<u8>) -> Result<bool> {
        let mut headers = vec![header("content-type", "application/json")];
        if let Some(tag) = tag {
            headers.push(header("if-match", tag));
        } else {
            headers.push(header("if-none-match", "*"));
        }
        let response = self
            .send("PUT", url, Some(data), &headers, DEFAULT_RESPONSE_LIMIT)
            .await?;
        if response.status == 412 {
            return Ok(false);
        }
        let response = expect_success("PUT", url, response)?;
        ensure!(
            if tag.is_some() {
                matches!(response.status, 200 | 204)
            } else {
                response.status == 201
            },
            "WebDAV conditional write not committed"
        );
        Ok(true)
    }

    async fn verify_conditions(&self) -> Result<bool> {
        self.sweep_login_artifacts().await;
        let mut url = self.bundle.clone();
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid WebDAV URL"))?
            .pop()
            .push(&format!(
                ".young-router-login-probe-{}.json",
                uuid::Uuid::new_v4().simple()
            ));
        let first = json!({"probe":"first"}).to_string().into_bytes();
        let second = json!({"probe":"second"}).to_string().into_bytes();
        let result = async {
            ensure!(
                self.compare_write(&url, None, first.clone()).await?,
                "WebDAV probe already exists"
            );
            let (body, tag) = self
                .read_claim(&url)
                .await?
                .context("missing WebDAV probe")?;
            ensure!(body == first, "probe content mismatch");
            let Some(tag) = tag else { return Ok(false) };
            ensure!(
                !self.compare_write(&url, None, second.clone()).await?,
                "WebDAV ignores If-None-Match"
            );
            ensure!(
                self.compare_write(&url, Some(&tag), second).await?,
                "WebDAV cannot update probe"
            );
            ensure!(
                !self.compare_write(&url, Some(&tag), first).await?,
                "WebDAV ignores If-Match"
            );
            Ok::<bool, anyhow::Error>(true)
        }
        .await;
        let _ = self
            .send("DELETE", &url, None, &[], DEFAULT_RESPONSE_LIMIT)
            .await;
        // A server that rejects or ignores the preconditions, or exposes no
        // strong ETag, must still get the independently verified MOVE path.
        Ok(result.unwrap_or(false))
    }

    async fn conditional(&self, mut url: Url) -> Result<Option<Lease>> {
        let atomic_move = !self.verify_conditions().await?;
        let path = format!(
            "{}.claim.json",
            url.path()
                .strip_suffix(".json")
                .context("invalid lease URL")?
        );
        url.set_path(&path);
        let owner = format!("young-router:{}", uuid::Uuid::new_v4().simple());
        let lease = ConditionalLease {
            remote: self.clone(),
            url,
            owner,
            atomic_move,
        };
        if atomic_move {
            return lease.acquire_move().await;
        }
        let now = Utc::now().timestamp();
        let (mut row, tag) = if let Some((bytes, tag)) = self.versioned(&lease.url).await? {
            let row: Claim = strict(&bytes)?;
            ensure!(
                !row.owner.is_empty() && row.expires_at >= 0,
                "invalid lease"
            );
            row.attempt()?;
            if row.expires_at > now {
                return Ok(None);
            }
            (row, Some(tag))
        } else {
            (
                Claim {
                    owner: String::new(),
                    expires_at: 0,
                    at: None,
                    state: None,
                    retry_at: None,
                },
                None,
            )
        };
        row.owner = lease.owner.clone();
        row.expires_at = now + LEASE_SECONDS as i64;
        let deadline = Instant::now() + Duration::from_secs(LEASE_SECONDS);
        if !self
            .compare_write(&lease.url, tag.as_deref(), serde_json::to_vec(&row)?)
            .await?
        {
            return Ok(None);
        }
        lease.current().await?;
        Ok(Some(Lease {
            remote: self.clone(),
            url: lease.url.clone(),
            token: None,
            deadline,
            conditional: Some(Box::new(lease)),
        }))
    }
}

impl ConditionalLease {
    async fn current(&self) -> Result<(Claim, Option<String>)> {
        let (data, tag) = self
            .remote
            .read_claim(&self.url)
            .await?
            .context("WebDAV lease lost")?;
        let row: Claim = strict(&data)?;
        ensure!(
            row.owner == self.owner && row.expires_at > Utc::now().timestamp(),
            "WebDAV lease lost"
        );
        row.attempt()?;
        Ok((row, tag))
    }
    async fn record(&self, attempt: &Attempt) -> Result<()> {
        let (mut row, tag) = self.current().await?;
        row.at = Some(attempt.at);
        row.state = Some(attempt.state);
        row.retry_at = Some(attempt.retry_at);
        self.save(&row, tag).await?;
        let (saved, _) = self.current().await?;
        ensure!(
            saved.attempt()?.as_ref() == Some(attempt)
                && saved.expires_at > Utc::now().timestamp() + 16,
            "WebDAV claim not saved or expiring"
        );
        Ok(())
    }
    async fn release(self) -> Result<()> {
        let Some((data, tag)) = self.remote.read_claim(&self.url).await? else {
            return Ok(());
        };
        let mut row: Claim = strict(&data)?;
        if row.owner == self.owner && row.expires_at > Utc::now().timestamp() {
            row.expires_at = Utc::now().timestamp();
            self.save(&row, tag).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::{Body, Bytes},
        http::{HeaderMap, Method, StatusCode, Uri},
        response::{IntoResponse, Response},
    };
    use std::{
        collections::BTreeMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::SeqCst},
        },
    };

    #[derive(Default)]
    struct LeaseServer {
        files: BTreeMap<String, (Vec<u8>, String)>,
        modified: BTreeMap<String, chrono::DateTime<Utc>>,
        calls: Vec<(String, String, u16)>,
        etag: u64,
        move_writes: bool,
    }

    fn lease_response(status: StatusCode, tag: Option<&str>, body: Vec<u8>) -> Response {
        let mut response = Response::builder()
            .status(status)
            .header("content-type", "application/json");
        if let Some(tag) = tag {
            response = response.header("etag", tag);
        }
        response.body(Body::from(body)).unwrap()
    }

    async fn lease_fixture(
        move_writes: bool,
    ) -> (
        Remote,
        tempfile::TempDir,
        Arc<std::sync::Mutex<LeaseServer>>,
        tokio::task::JoinHandle<()>,
    ) {
        let state = Arc::new(std::sync::Mutex::new(LeaseServer {
            move_writes,
            ..LeaseServer::default()
        }));
        let state_for_server = state.clone();
        let router = Router::new()
            .fallback(
                move |axum::extract::State(state): axum::extract::State<
                    Arc<std::sync::Mutex<LeaseServer>>,
                >,
                      method: Method,
                      uri: Uri,
                      headers: HeaderMap,
                      body: Bytes| {
                    let state = state.clone();
                    async move {
                        let path = uri.path().to_owned();
                        let mut server = state.lock().unwrap();
                        let response = match method {
                            Method::PUT => {
                                server.etag += 1;
                                let tag = format!("\"fixture-{}\"", server.etag);
                                server
                                    .files
                                    .insert(path.clone(), (body.to_vec(), tag.clone()));
                                server.modified.insert(path.clone(), Utc::now());
                                lease_response(StatusCode::CREATED, Some(&tag), Vec::new())
                            }
                            Method::GET => match server.files.get(&path).cloned() {
                                Some((body, tag)) => {
                                    lease_response(StatusCode::OK, Some(&tag), body)
                                }
                                None => lease_response(StatusCode::NOT_FOUND, None, Vec::new()),
                            },
                            Method::DELETE => {
                                server.files.remove(&path);
                                server.modified.remove(&path);
                                lease_response(StatusCode::NO_CONTENT, None, Vec::new())
                            }
                            _ if method.as_str() == "PROPFIND" => {
                                let prefix = format!("{}/", uri.path().trim_end_matches('/'));
                                let mut rows = String::new();
                                for (path, _) in &server.files {
                                    if !path.starts_with(&prefix) {
                                        continue;
                                    }
                                    let modified = server
                                        .modified
                                        .get(path)
                                        .copied()
                                        .unwrap_or_else(Utc::now);
                                    rows.push_str(&format!(
                                        "<d:response><d:href>{path}</d:href><d:propstat><d:prop><d:getlastmodified>{}</d:getlastmodified><d:resourcetype/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                                        modified.to_rfc2822()
                                    ));
                                }
                                let document = format!(
                                    r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:">{rows}</d:multistatus>"#
                                );
                                Response::builder()
                                    .status(StatusCode::MULTI_STATUS)
                                    .header("content-type", "application/xml; charset=utf-8")
                                    .body(Body::from(document))
                                    .unwrap()
                            }
                            _ if method.as_str() == "MOVE" && server.move_writes => {
                                let destination = headers
                                    .get("destination")
                                    .and_then(|value| value.to_str().ok())
                                    .and_then(|value| Url::parse(value).ok())
                                    .map(|url| url.path().to_owned())
                                    .unwrap_or_default();
                                if server.files.contains_key(&destination) {
                                    lease_response(StatusCode::CONFLICT, None, Vec::new())
                                } else if let Some((body, _)) = server.files.remove(&path) {
                                    server.etag += 1;
                                    let tag = format!("\"fixture-{}\"", server.etag);
                                    server
                                        .files
                                        .insert(destination.clone(), (body, tag.clone()));
                                    server.modified.remove(&path);
                                    server.modified.insert(destination, Utc::now());
                                    lease_response(StatusCode::CREATED, Some(&tag), Vec::new())
                                } else {
                                    lease_response(StatusCode::NOT_FOUND, None, Vec::new())
                                }
                            }
                            _ => lease_response(StatusCode::METHOD_NOT_ALLOWED, None, Vec::new()),
                        };
                        server
                            .calls
                            .push((method.to_string(), path, response.status().as_u16()));
                        response
                    }
                },
            )
            .with_state(state_for_server);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("webdav-sync.enabled"), "1\n").unwrap();
        fs::write(
            root.path().join("webdav-sync.json"),
            json!({"url":format!("http://{address}/dav/config.json"),"sync_interval_minutes":0})
                .to_string(),
        )
        .unwrap();
        let remote = Remote::configured(&runtime).unwrap().unwrap();
        (remote, root, state, task)
    }

    #[tokio::test]
    async fn recovery_relay_retries_a_vercel_checkpoint() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let bundle = Arc::new(
            encode(&Documents::from([
                (
                    NAMES[0].into(),
                    include_str!("../../config.example.yaml").into(),
                ),
                (NAMES[2].into(), "{\"version\":1,\"accounts\":[]}".into()),
            ]))
            .unwrap(),
        );
        let body = bundle.clone();
        let router = Router::new().fallback(move |method: Method, uri: Uri| {
            let seen = seen.clone();
            let body = body.clone();
            async move {
                assert_eq!(method, Method::GET);
                assert_eq!(uri.path(), "/config.json");
                if seen.fetch_add(1, SeqCst) == 0 {
                    (
                        StatusCode::FORBIDDEN,
                        "<title>Vercel Security Checkpoint</title>",
                    )
                        .into_response()
                } else {
                    (StatusCode::OK, body.as_ref().clone()).into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("webdav-sync.enabled"), "1\n").unwrap();
        fs::write(
            root.path().join("webdav-sync.json"),
            json!({"url":format!("http://{address}/config.json"),"sync_interval_minutes":0})
                .to_string(),
        )
        .unwrap();
        let remote = Remote::configured(&runtime).unwrap().unwrap();
        let relay = remote.relay().await.unwrap().unwrap();
        assert_eq!(relay["accounts"], json!([]));
        assert_eq!(calls.load(SeqCst), 2);
        task.abort();
    }

    #[tokio::test]
    async fn discard_login_lease_only_removes_an_expired_versioned_claim() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("webdav-sync.enabled"), "1\n").unwrap();
        fs::write(
            root.path().join("webdav-sync.json"),
            json!({"url":format!("http://{address}/config.json"),"sync_interval_minutes":0})
                .to_string(),
        )
        .unwrap();
        let remote = Remote::configured(&runtime).unwrap().unwrap();
        let claim = remote.login_claim_url("discard-me").unwrap();
        let claim_path = claim.path().to_owned();
        let body = Arc::new(std::sync::Mutex::new(String::new()));
        let body_for_server = body.clone();
        let router = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let body = body_for_server.clone();
            let claim_path = claim_path.clone();
            async move {
                if method == Method::GET && uri.path() == claim_path {
                    let text = body.lock().unwrap().clone();
                    if text.is_empty() {
                        StatusCode::NOT_FOUND.into_response()
                    } else {
                        (StatusCode::OK, [("etag", "\"v1\"")], text).into_response()
                    }
                } else if method == Method::DELETE && uri.path() == claim_path {
                    if headers
                        .get("if-match")
                        .and_then(|value| value.to_str().ok())
                        == Some("\"v1\"")
                    {
                        body.lock().unwrap().clear();
                        StatusCode::NO_CONTENT.into_response()
                    } else {
                        StatusCode::PRECONDITION_FAILED.into_response()
                    }
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let now = Utc::now().timestamp();
        *body.lock().unwrap() = json!({"owner":"other","expires_at":now + 60}).to_string();
        assert!(!remote.discard_login_lease("discard-me").await);
        assert!(remote.login_claim_url("discard-me").is_ok());

        *body.lock().unwrap() = json!({"owner":"other","expires_at":now - 1}).to_string();
        assert!(remote.discard_login_lease("discard-me").await);
        assert!(body.lock().unwrap().is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn login_lease_falls_back_to_atomic_move_when_conditionals_are_ignored() {
        let (remote, _root, state, task) = lease_fixture(true).await;

        let lease = remote
            .acquire("account-a")
            .await
            .expect("atomic MOVE lease acquisition should succeed")
            .expect("lease should be available");
        lease.release().await;
        task.abort();

        let state = state.lock().unwrap();
        assert!(
            state
                .calls
                .iter()
                .any(|(method, _, status)| method == "MOVE" && *status == 201),
            "expected the atomic MOVE fallback: {:?}",
            state.calls
        );
        assert!(state.files.keys().any(|path| path.ends_with(".claim.json")));
        assert!(
            state.files.keys().all(|path| {
                !path.contains(".young-router-login-probe-")
                    && !path.contains(".young-router-login-owner-")
            }),
            "probe and owner files should be cleaned up: {:?}",
            state.files.keys().collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn login_lease_refuses_unverified_coordination_and_cleans_up_probes() {
        let (remote, _root, state, task) = lease_fixture(false).await;

        assert!(remote.acquire("account-a").await.is_err());
        task.abort();

        let state = state.lock().unwrap();
        assert!(
            state
                .files
                .keys()
                .all(|path| !path.ends_with(".claim.json")),
            "no login claim may exist without verified coordination: {:?}",
            state.files.keys().collect::<Vec<_>>()
        );
        assert!(
            state.files.keys().all(|path| {
                !path.contains(".young-router-login-probe-")
                    && !path.contains(".young-router-login-owner-")
            }),
            "failed coordination probes should be cleaned up: {:?}",
            state.files.keys().collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn login_lease_sweep_removes_only_old_artifacts_once_per_window() {
        let (remote, _root, state, task) = lease_fixture(true).await;
        let old = Utc::now() - chrono::Duration::hours(3);
        let stale = [
            "/dav/.young-router-login-probe-old.json",
            "/dav/.young-router-login-probe-old-a.json",
            "/dav/.young-router-login-probe-old-target.json",
            "/dav/.young-router-login-owner-old.json",
        ];
        {
            let mut server = state.lock().unwrap();
            for path in stale {
                server
                    .files
                    .insert(path.to_owned(), (Vec::new(), "\"old\"".into()));
                server.modified.insert(path.to_owned(), old);
            }
            for path in [
                "/dav/.young-router-login-probe-fresh.json",
                "/dav/config.json",
            ] {
                server
                    .files
                    .insert(path.to_owned(), (Vec::new(), "\"fresh\"".into()));
                server.modified.insert(path.to_owned(), Utc::now());
            }
        }

        let lease = remote
            .acquire("account-a")
            .await
            .expect("lease acquisition should succeed")
            .expect("lease should be available");
        lease.release().await;
        remote.sweep_login_artifacts().await;
        task.abort();

        let server = state.lock().unwrap();
        assert_eq!(
            server
                .calls
                .iter()
                .filter(|(method, _, _)| method == "PROPFIND")
                .count(),
            1,
            "the first acquisition sweeps and the immediate second call is throttled"
        );
        assert!(stale.iter().all(|path| !server.files.contains_key(*path)));
        assert!(
            server
                .files
                .contains_key("/dav/.young-router-login-probe-fresh.json")
        );
        assert!(server.files.contains_key("/dav/config.json"));
    }
}
