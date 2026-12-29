//! Read-only online usage history for configured relay dashboard accounts.
//!
//! The reader talks only to relay stations already recorded in
//! `relay-accounts.json`. Credentials stay inside request headers or the
//! in-process token cache and never enter a projected record.

use anyhow::{Context, Result, anyhow};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use futures_util::stream::{self, StreamExt};
use reqwest::{Client, Method, StatusCode, Url};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_PAGE_ROWS: usize = 200;
const MAX_PAGE_ROWS: usize = 1_000;
const MAX_ROWS_PER_TARGET: usize = 10_000;
const MAX_TARGETS: usize = 64;
const TOKEN_EXPIRY_MARGIN_SECONDS: f64 = 120.0;

pub const REASON_UNKNOWN_SOURCE: &str = "unknown_source";
pub const REASON_NO_CREDENTIAL: &str = "no_credential";
pub const REASON_UNSUPPORTED: &str = "unsupported";
pub const REASON_NO_ROWS: &str = "no_rows";
pub const REASON_UNAVAILABLE: &str = "unavailable";
pub const REASON_LOGIN_EXPIRED: &str = "login_expired";

const MACOS_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 \
     (KHTML, like Gecko) Version/18.6 Safari/605.1.15";
const WINDOWS_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36 Edg/141.0.0.0";
const ACCEPT_LANGUAGE: &str = "zh-CN,zh;q=0.9,en;q=0.8";
const SESSION_REFUSAL_MARKERS: &[&str] = &[
    "未登录",
    "登录已过期",
    "未登錄",
    "登錄已過期",
    "not logged in",
    "login has expired",
    "login expired",
    "session expired",
    "invalid session",
    "invalid refresh token",
    "refresh token expired",
    "刷新令牌无效",
    "刷新令牌已过期",
    "please log in",
    "please sign in",
    "unauthorized",
    "authentication required",
];

#[derive(Clone)]
struct Target {
    provider: String,
    account: String,
    account_id: String,
    origin: String,
    #[allow(dead_code)]
    api_base: String,
    #[allow(dead_code)]
    api_key: String,
    #[allow(dead_code)]
    fallback_keys: Vec<String>,
    station_type: String,
    user_id: String,
    session: Value,
    source_id: String,
    available: bool,
}

#[derive(Clone)]
struct CachedToken {
    access_token: String,
    expires_at: f64,
}

#[derive(Default)]
struct TokenState {
    access: HashMap<String, CachedToken>,
    refresh: HashMap<String, String>,
}

pub struct Reader {
    client: Client,
    tokens: Mutex<TokenState>,
}

impl Default for Reader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader {
    pub fn new() -> Self {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(15))
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .expect("online usage HTTP client");
        Self {
            client,
            tokens: Mutex::new(TokenState::default()),
        }
    }

    /// Selectable relay logins for a configuration. The result is safe to put
    /// in IPC: it contains only stable ids, labels and availability.
    pub fn sources(&self, config: &Path) -> Vec<Value> {
        targets(config)
            .into_iter()
            .map(|target| {
                json!({
                    "id": target.source_id,
                    "label": format!("{} · {}", target.provider, target.account),
                    "available": target.available,
                })
            })
            .collect()
    }

    /// Read one page from one selected relay login. Passing `None` reads every
    /// configured login; an empty id means no relay has been selected yet.
    #[allow(dead_code)]
    pub async fn collect(
        &self,
        config: &Path,
        source_id: Option<&str>,
        page: usize,
        rows_per_page: Option<usize>,
    ) -> Value {
        self.collect_mode(config, source_id, page, rows_per_page, true)
            .await
            .0
    }

    /// Core owns the relay session write lane.  A page read only reports a
    /// refused login; the caller may restore it, reload the account document
    /// and then read again, exactly once.
    pub async fn collect_managed(
        &self,
        config: &Path,
        source_id: Option<&str>,
        page: usize,
        rows_per_page: Option<usize>,
    ) -> (Value, Vec<String>) {
        self.collect_mode(config, source_id, page, rows_per_page, false)
            .await
    }

    async fn collect_mode(
        &self,
        config: &Path,
        source_id: Option<&str>,
        page: usize,
        rows_per_page: Option<usize>,
        standalone: bool,
    ) -> (Value, Vec<String>) {
        let all = targets(config);
        let source_id = source_id.filter(|source_id| !source_id.is_empty());
        let selected: Vec<Target> = match source_id {
            Some(id) => all
                .into_iter()
                .filter(|target| target.source_id == id)
                .collect(),
            None => all,
        };
        if selected.is_empty() {
            return (
                page_json(
                    Vec::new(),
                    if source_id.is_some() {
                        REASON_UNKNOWN_SOURCE
                    } else {
                        REASON_NO_CREDENTIAL
                    },
                    Vec::new(),
                    0,
                    0,
                    page,
                    rows_per_page.unwrap_or(DEFAULT_PAGE_ROWS),
                ),
                Vec::new(),
            );
        }
        let requested = rows_per_page
            .unwrap_or(DEFAULT_PAGE_ROWS)
            .clamp(1, MAX_PAGE_ROWS);
        let page = page.max(1);
        let mut records = Vec::new();
        let mut source_ids = Vec::new();
        let mut total = 0usize;
        let mut applied_rows = 0usize;
        let mut readable = false;
        let mut unavailable = false;
        let mut expired = false;
        let mut expired_accounts: Vec<String> = Vec::new();
        let mut answers: Vec<(usize, Target, TargetPage)> =
            stream::iter(selected.into_iter().enumerate())
                .map(|(index, target)| async move {
                    let answer = self.read_target(&target, page, requested, standalone).await;
                    (index, target, answer)
                })
                .buffer_unordered(4)
                .collect()
                .await;
        answers.sort_by_key(|(index, _, _)| *index);
        for (_, target, answer) in answers {
            match answer {
                TargetPage::Read {
                    records: rows,
                    total: station_total,
                    page_rows,
                } => {
                    readable = true;
                    total = total.saturating_add(station_total.max(rows.len()));
                    applied_rows = applied_rows.max(page_rows);
                    records.extend(rows);
                    source_ids.push(target.source_id);
                }
                TargetPage::Expired => {
                    expired = true;
                    if !target.account_id.is_empty()
                        && !expired_accounts.contains(&target.account_id)
                    {
                        expired_accounts.push(target.account_id);
                    }
                }
                TargetPage::Unavailable => unavailable = true,
                TargetPage::Unsupported => {}
            }
        }
        records = deduplicate(records);
        records.truncate(MAX_ROWS_PER_TARGET);
        let reason = if readable {
            if records.is_empty() {
                REASON_NO_ROWS
            } else {
                ""
            }
        } else if expired {
            REASON_LOGIN_EXPIRED
        } else if unavailable {
            REASON_UNAVAILABLE
        } else {
            REASON_UNSUPPORTED
        };
        (
            page_json(
                records,
                reason,
                source_ids,
                total,
                applied_rows,
                page,
                requested,
            ),
            expired_accounts,
        )
    }

    async fn read_target(
        &self,
        target: &Target,
        page: usize,
        rows: usize,
        standalone: bool,
    ) -> TargetPage {
        if !target.available {
            return TargetPage::Unavailable;
        }
        match target.station_type.as_str() {
            "sub2api" => self.read_sub2api(target, page, rows, standalone).await,
            "newapi" => self.read_newapi(target, page, rows).await,
            _ => TargetPage::Unsupported,
        }
    }

    async fn read_sub2api(
        &self,
        target: &Target,
        page: usize,
        rows: usize,
        standalone: bool,
    ) -> TargetPage {
        let mut headers = if standalone {
            match self.live_headers(target, false).await {
                Some(headers) => headers,
                None => return TargetPage::Expired,
            }
        } else {
            stored_headers(target)
        };
        if headers.is_empty() {
            return TargetPage::Unavailable;
        }
        let url = format!(
            "{}/api/v1/usage?page={}&page_size={}&sort_by=created_at&sort_order=desc",
            target.origin,
            page.max(1),
            rows
        );
        let mut answer = self.get_json(&url, &headers).await;
        if matches!(answer, Fetch::Refused) && standalone {
            self.forget_access(&target.account_id);
            let Some(retry) = self.live_headers(target, true).await else {
                return TargetPage::Expired;
            };
            headers = retry;
            answer = self.get_json(&url, &headers).await;
        }
        match answer {
            Fetch::Ok(payload) => page_from_payload(&payload, target, "sub2api", rows),
            Fetch::Unsupported => TargetPage::Unsupported,
            Fetch::Refused => TargetPage::Expired,
            Fetch::Failed => TargetPage::Unavailable,
        }
    }

    async fn read_newapi(&self, target: &Target, page: usize, rows: usize) -> TargetPage {
        let headers = stored_headers(target);
        if headers.is_empty() {
            return TargetPage::Unavailable;
        }
        let Some(root) = control_api_root(&target.origin) else {
            return TargetPage::Unavailable;
        };
        let url = format!("{root}/log/self?p={}&page_size={}", page.max(1), rows);
        match self.get_json(&url, &headers).await {
            Fetch::Ok(payload) => {
                let quota_unit = if payload_has_quota(&payload) {
                    self.quota_unit(&target.origin).await
                } else {
                    0.0
                };
                page_from_payload_with_quota(&payload, target, "newapi", rows, quota_unit)
            }
            Fetch::Unsupported => TargetPage::Unsupported,
            Fetch::Refused => TargetPage::Expired,
            Fetch::Failed => TargetPage::Unavailable,
        }
    }

    async fn quota_unit(&self, origin: &str) -> f64 {
        if let Some(value) = crate::relay::quota::cached(origin) {
            return value;
        }
        let Some(root) = control_api_root(origin) else {
            return 0.0;
        };
        let url = format!("{root}/status");
        let value = match self.get_json(&url, &BTreeMap::new()).await {
            Fetch::Ok(payload) => number(&payload["data"]["quota_per_unit"])
                .filter(|value| *value > 0.0)
                .unwrap_or(0.0),
            _ => 0.0,
        };
        if value > 0.0 {
            crate::relay::quota::remember(origin, value);
        }
        value
    }

    async fn live_headers(
        &self,
        target: &Target,
        skip_stored: bool,
    ) -> Option<BTreeMap<String, String>> {
        let mut headers = stored_headers(target);
        let authorization_key = headers
            .keys()
            .find(|key| key.eq_ignore_ascii_case("authorization"))
            .cloned();
        let Some(authorization_key) = authorization_key else {
            return (!headers.is_empty()).then_some(headers);
        };
        let token = self
            .live_access_token(target, skip_stored)
            .await
            .unwrap_or_default();
        if token.is_empty() {
            return None;
        }
        headers.insert(authorization_key, format!("Bearer {token}"));
        Some(headers)
    }

    async fn live_access_token(&self, target: &Target, skip_stored: bool) -> Result<String> {
        {
            let state = self.tokens.lock().unwrap();
            if let Some(cached) = state.access.get(&target.account_id)
                && cached.usable()
            {
                return Ok(cached.access_token.clone());
            }
        }
        if !skip_stored && let Some(token) = stored_access_token(&target.session) {
            return Ok(token);
        }
        let refresh = {
            let state = self.tokens.lock().unwrap();
            state
                .refresh
                .get(&target.account_id)
                .cloned()
                .or_else(|| string_at(&target.session, "refresh_token").into())
        };
        let Some(refresh) = refresh.filter(|value| !value.is_empty()) else {
            return Ok(String::new());
        };
        self.exchange_refresh(&target.account_id, &target.origin, &refresh)
            .await
    }

    async fn exchange_refresh(
        &self,
        account_id: &str,
        origin: &str,
        refresh_token: &str,
    ) -> Result<String> {
        let url = format!("{}/api/v1/auth/refresh", origin.trim_end_matches('/'));
        let response = self
            .browser_request(Method::POST, &url)
            .header("content-type", "application/json")
            .header("x-user-ui-request", "1")
            .json(&json!({"refresh_token":refresh_token}))
            .send()
            .await
            .context("refresh relay usage session")?;
        let payload = read_json(response).await?;
        let access = string_at(&payload["data"], "access_token");
        if access.is_empty() {
            return Err(anyhow!("relay did not issue an access token"));
        }
        let rotated = string_at(&payload["data"], "refresh_token");
        let seconds = number(&payload["data"]["expires_in"]).unwrap_or(0.0);
        let mut state = self.tokens.lock().unwrap();
        state.access.insert(
            account_id.to_owned(),
            CachedToken {
                access_token: access.clone(),
                expires_at: monotonic_seconds() + seconds.max(0.0),
            },
        );
        if !rotated.is_empty() {
            state.refresh.insert(account_id.to_owned(), rotated);
        }
        Ok(access)
    }

    fn forget_access(&self, account_id: &str) {
        self.tokens.lock().unwrap().access.remove(account_id);
    }

    async fn get_json(&self, url: &str, headers: &BTreeMap<String, String>) -> Fetch {
        // Retry a stalled GET once. A session refresh POST can rotate credentials.
        let read = || self.get_json_once(url, headers);
        match read().await {
            Ok(answer) => answer,
            Err(error)
                if error
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout) =>
            {
                read().await.unwrap_or(Fetch::Failed)
            }
            Err(_) => Fetch::Failed,
        }
    }

    async fn get_json_once(&self, url: &str, headers: &BTreeMap<String, String>) -> Result<Fetch> {
        let mut request = self
            .browser_request(Method::GET, url)
            .header(reqwest::header::ACCEPT_ENCODING, "gzip");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request.send().await?;
        let status = response.status();
        if matches!(
            status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ) {
            return Ok(Fetch::Unsupported);
        }
        let bytes = read_limited(response).await?;
        let payload: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)?
        };
        if rejects_account_header(&payload) {
            return Ok(Fetch::Failed);
        }
        if payload_refuses_session(&payload) || status == StatusCode::UNAUTHORIZED {
            return Ok(Fetch::Refused);
        }
        if !status.is_success() || payload["success"] == false {
            return Ok(Fetch::Failed);
        }
        if let Some(code) = payload.get("code")
            && !matches!(code.as_i64(), Some(0 | 200))
            && !matches!(code.as_str(), Some("0" | "200"))
            && !code.is_null()
        {
            return Ok(Fetch::Failed);
        }
        Ok(Fetch::Ok(payload))
    }

    fn browser_request(&self, method: Method, url: &str) -> reqwest::RequestBuilder {
        let mut request = self.client.request(method, url);
        for (name, value) in browser_headers() {
            request = request.header(name, value);
        }
        request
    }
}

impl CachedToken {
    fn usable(&self) -> bool {
        !self.access_token.is_empty()
            && monotonic_seconds() + TOKEN_EXPIRY_MARGIN_SECONDS < self.expires_at
    }
}

enum Fetch {
    Ok(Value),
    Unsupported,
    Refused,
    Failed,
}

enum TargetPage {
    Read {
        records: Vec<Value>,
        total: usize,
        page_rows: usize,
    },
    Expired,
    Unsupported,
    Unavailable,
}

fn targets(config: &Path) -> Vec<Target> {
    let Ok(raw_config) = fs::read_to_string(config) else {
        return Vec::new();
    };
    let Ok(config_document) = serde_yaml::from_str::<Value>(&raw_config) else {
        return Vec::new();
    };
    let relay_path = crate::relay::data_path(config, "relay-accounts.json");
    let relay_document = fs::read_to_string(relay_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null);

    #[derive(Clone)]
    struct StationRow {
        kind: String,
    }
    #[derive(Clone)]
    struct AccountRow {
        id: String,
        label: String,
        station_id: String,
        origin: String,
        kind: String,
        user_id: Value,
        session: Value,
    }
    #[derive(Clone)]
    struct KeyRow {
        id: String,
        name: String,
        value: String,
        account: String,
        station: String,
    }

    fn trim_text(value: &Value) -> String {
        value.as_str().unwrap_or_default().trim().to_owned()
    }
    fn credential_value(value: &Value) -> String {
        let raw = value.as_str().unwrap_or_default().trim();
        if let Some(variable) = raw.strip_prefix("os.environ/") {
            let variable = variable.trim();
            let mut characters = variable.chars();
            let valid_first = characters
                .next()
                .is_some_and(|value| value.is_ascii_alphabetic() || value == '_');
            if !valid_first
                || !characters.all(|value| value.is_ascii_alphanumeric() || value == '_')
            {
                return String::new();
            }
            let resolved = std::env::var(variable).unwrap_or_default();
            if resolved.contains('\n') || resolved.contains('\r') {
                return String::new();
            }
            resolved.trim().to_owned()
        } else if raw.contains('\n') || raw.contains('\r') {
            String::new()
        } else {
            raw.to_owned()
        }
    }
    fn service_root_for_station(origin: &str) -> String {
        let with_version = format!("{}/v1", origin.trim_end_matches('/'));
        service_root(&with_version).unwrap_or_else(|| origin.trim_end_matches('/').to_owned())
    }

    let raw_stations = relay_document["stations"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut stations_by_root: HashMap<String, StationRow> = HashMap::new();
    let mut station_ids: HashSet<String> = HashSet::new();
    for station in raw_stations {
        let origin = trim_text(&station["origin"]);
        if origin.is_empty() {
            continue;
        }
        let root = service_root_for_station(&origin);
        let id = trim_text(&station["id"]);
        if !id.is_empty() {
            station_ids.insert(id.clone());
        }
        stations_by_root.insert(
            root,
            StationRow {
                kind: trim_text(&station["type"]),
            },
        );
    }

    let mut account_rows: Vec<AccountRow> = Vec::new();
    let mut seen_accounts: HashSet<String> = HashSet::new();
    for account in relay_document["accounts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let id = trim_text(&account["id"]);
        if id.is_empty() || !seen_accounts.insert(id.clone()) {
            continue;
        }
        let station_id = trim_text(&account["station_id"]);
        let station = raw_stations.iter().find(|station| {
            let station_key = trim_text(&station["id"]);
            !station_key.is_empty() && station_key == station_id
        });
        let origin = {
            let value = trim_text(&account["origin"]);
            if value.is_empty() {
                station
                    .map(|row| trim_text(&row["origin"]))
                    .unwrap_or_default()
            } else {
                value
            }
        };
        let kind = {
            let value = trim_text(&account["type"]);
            if value.is_empty() {
                station
                    .map(|row| trim_text(&row["type"]))
                    .unwrap_or_default()
            } else {
                value
            }
        };
        let username = trim_text(&account["username"]);
        let first = username
            .split('@')
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let mut label = if !first.is_empty() {
            first
        } else if !username.is_empty() {
            username
        } else {
            trim_text(&account["label"])
        };
        if label.chars().count() > 64 {
            label = label.chars().take(64).collect();
        }
        let session = account
            .get("session")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        account_rows.push(AccountRow {
            id,
            label,
            station_id,
            origin,
            kind,
            user_id: account.get("user_id").cloned().unwrap_or(Value::Null),
            session,
        });
    }

    let mut station_roots: HashSet<String> = stations_by_root.keys().cloned().collect();
    for account in &account_rows {
        if !account.origin.is_empty() {
            station_roots.insert(service_root_for_station(&account.origin));
        }
    }

    let mut order: Vec<(String, String)> = Vec::new();
    let mut roots_by_scope: HashMap<(String, String), String> = HashMap::new();
    let mut labels_by_scope: HashMap<(String, String), String> = HashMap::new();
    let mut stations_by_scope: HashMap<(String, String), HashSet<String>> = HashMap::new();
    let mut provider_names_by_root: HashMap<String, String> = HashMap::new();
    let mut provider_names_by_station: HashMap<String, String> = HashMap::new();
    let mut credentials_by_scope: HashMap<(String, String), Vec<String>> = HashMap::new();

    let providers = config_document["providers"].as_object();
    let model_rows = config_document["model_list"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if let Some(providers) = providers {
        for (provider_name, provider) in providers {
            if !provider.is_object() {
                continue;
            }
            let provider_base = trim_text(&provider["api_base"]);
            let provider_station = {
                let direct = trim_text(&provider["relay_station_id"]);
                if direct.is_empty() {
                    trim_text(&provider["x-young-router-provider-source"]["station_id"])
                } else {
                    direct
                }
            };

            let mut slots_by_name: HashMap<String, Value> = HashMap::new();
            for slot in provider["x-young-router-relay-keys"]["slots"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let name = trim_text(&slot["api_key_name"]);
                if !name.is_empty() {
                    slots_by_name.insert(name, slot.clone());
                }
            }
            let mut keys: Vec<KeyRow> = Vec::new();
            let mut seen_names: HashSet<String> = HashSet::new();
            for (index, item) in provider["api_keys"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if !item.is_object() {
                    continue;
                }
                let mut name = trim_text(&item["name"]);
                if name.is_empty() {
                    name = format!("key-{}", index + 1);
                }
                let value = credential_value(&item["value"]);
                if value.is_empty() || !seen_names.insert(name.clone()) {
                    continue;
                }
                let slot = slots_by_name.get(&name);
                let id = {
                    let item_id = trim_text(&item["id"]);
                    if item_id.is_empty() {
                        slot.map(|slot| trim_text(&slot["id"])).unwrap_or_default()
                    } else {
                        item_id
                    }
                };
                let source = slot.map(|slot| &slot["source"]);
                let (account, station) = if source
                    .map(|source| trim_text(&source["kind"]))
                    .as_deref()
                    == Some("relay")
                {
                    let source = source.expect("checked above");
                    (
                        trim_text(&source["account_id"]),
                        trim_text(&source["station_id"]),
                    )
                } else {
                    (String::new(), String::new())
                };
                keys.push(KeyRow {
                    id,
                    name,
                    value,
                    account,
                    station,
                });
            }

            for model in model_rows {
                if !model.is_object() {
                    continue;
                }
                let model_provider = trim_text(&model["model_info"]["provider"]);
                if !model_provider.is_empty() && model_provider != *provider_name {
                    continue;
                }
                let raw_base = {
                    let own = trim_text(&model["litellm_params"]["api_base"]);
                    if own.is_empty() {
                        provider_base.clone()
                    } else {
                        own
                    }
                };
                let Some(root) = service_root(&raw_base) else {
                    continue;
                };
                let direct = {
                    let params = trim_text(&model["litellm_params"]["api_key"]);
                    if params.is_empty() {
                        trim_text(&model["api_key"])
                    } else {
                        params
                    }
                };
                let key_id = {
                    let info = trim_text(&model["model_info"]["x-young-router-provider-key-id"]);
                    if info.is_empty() {
                        trim_text(&model["provider_key_id"])
                    } else {
                        info
                    }
                };
                let preferred_name = {
                    let info = trim_text(&model["model_info"]["api_key_name"]);
                    if info.is_empty() {
                        trim_text(&model["api_key_name"])
                    } else {
                        info
                    }
                };
                let mut chosen: Option<&KeyRow> = None;
                let mut account_id = String::new();
                let mut slot_station_id = String::new();
                if !key_id.is_empty() {
                    chosen = keys.iter().find(|key| key.id == key_id);
                    if let Some(chosen) = chosen {
                        account_id = chosen.account.clone();
                        slot_station_id = chosen.station.clone();
                    }
                } else if !preferred_name.is_empty() {
                    chosen = keys.iter().find(|key| key.name == preferred_name);
                    if let Some(chosen) = chosen {
                        account_id = chosen.account.clone();
                        slot_station_id = chosen.station.clone();
                    }
                } else if let Some(default) = keys.iter().find(|key| key.name == "default") {
                    chosen = Some(default);
                } else if keys.len() == 1 {
                    chosen = keys.first();
                }
                let api_key = if !direct.is_empty() {
                    direct
                } else {
                    chosen.map(|key| key.value.clone()).unwrap_or_default()
                };
                let scope = (root.clone(), account_id.clone());
                if !roots_by_scope.contains_key(&scope) {
                    order.push(scope.clone());
                    roots_by_scope.insert(scope.clone(), raw_base.clone());
                    labels_by_scope.insert(scope.clone(), provider_name.clone());
                    provider_names_by_root.insert(root.clone(), provider_name.clone());
                    credentials_by_scope.insert(scope.clone(), Vec::new());
                }
                let station_id = if !slot_station_id.is_empty() {
                    slot_station_id
                } else {
                    provider_station.clone()
                };
                if !station_id.is_empty() {
                    stations_by_scope
                        .entry(scope.clone())
                        .or_default()
                        .insert(station_id.clone());
                    provider_names_by_station
                        .entry(station_id)
                        .or_insert_with(|| provider_name.clone());
                }
                if !api_key.is_empty() {
                    let credentials = credentials_by_scope.entry(scope).or_default();
                    if !credentials.contains(&api_key) {
                        credentials.push(api_key);
                    }
                }
            }
        }
    }

    let listed: HashSet<String> = order
        .iter()
        .filter_map(|(_, account_id)| (!account_id.is_empty()).then(|| account_id.clone()))
        .collect();
    for account in &account_rows {
        if account.id.is_empty() || account.origin.is_empty() || listed.contains(&account.id) {
            continue;
        }
        let root = service_root_for_station(&account.origin);
        let scope = (root.clone(), account.id.clone());
        if roots_by_scope.contains_key(&scope) {
            continue;
        }
        order.push(scope.clone());
        roots_by_scope.insert(scope.clone(), account.origin.clone());
        let station_label = Url::parse(&account.origin)
            .ok()
            .and_then(|url| {
                let host = url.host_str()?.to_lowercase();
                let host = host.strip_prefix("www.").unwrap_or(&host).to_owned();
                Some(match url.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host,
                })
            })
            .unwrap_or_default();
        let label = provider_names_by_root
            .get(&root)
            .cloned()
            .or_else(|| provider_names_by_station.get(&account.station_id).cloned())
            .filter(|value| !value.is_empty())
            .or_else(|| (!station_label.is_empty()).then_some(station_label))
            .or_else(|| (!account.label.is_empty()).then(|| account.label.clone()))
            .unwrap_or_else(|| account.origin.clone());
        labels_by_scope.insert(scope.clone(), label);
        credentials_by_scope.insert(scope, Vec::new());
    }

    let mut output = Vec::new();
    for scope in order {
        let relay = station_roots.contains(&scope.0)
            || stations_by_scope
                .get(&scope)
                .is_some_and(|ids| ids.iter().any(|id| station_ids.contains(id)));
        if !relay || scope.1.is_empty() {
            continue;
        }
        let account = account_rows.iter().find(|account| account.id == scope.1);
        let account_label = account
            .map(|account| account.label.clone())
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| scope.1.clone());
        let station_type = account
            .map(|account| account.kind.clone())
            .filter(|kind| !kind.is_empty())
            .or_else(|| {
                stations_by_root
                    .get(&scope.0)
                    .map(|station| station.kind.clone())
                    .filter(|kind| !kind.is_empty())
            })
            .unwrap_or_default();
        let session = account
            .map(|account| account.session.clone())
            .unwrap_or_else(|| json!({}));
        let available = session
            .as_object()
            .is_some_and(|session| !session.is_empty());
        let identity = format!("{}\x1f{}", scope.0, scope.1);
        let source_id = format!("{:x}", Sha256::digest(identity.as_bytes()));
        let credentials = credentials_by_scope
            .get(&scope)
            .cloned()
            .unwrap_or_default();
        let api_key = credentials.first().cloned().unwrap_or_default();
        let fallback_keys = credentials.iter().skip(1).cloned().collect();
        output.push(Target {
            provider: labels_by_scope.get(&scope).cloned().unwrap_or_default(),
            account: account_label,
            account_id: scope.1.clone(),
            origin: scope.0.clone(),
            api_base: roots_by_scope
                .get(&scope)
                .cloned()
                .unwrap_or_else(|| scope.0.clone()),
            api_key,
            fallback_keys,
            station_type,
            user_id: account
                .and_then(|account| account.user_id.as_str())
                .unwrap_or_default()
                .trim()
                .to_owned(),
            session,
            source_id: source_id[..16].to_owned(),
            available,
        });
        if output.len() >= MAX_TARGETS {
            break;
        }
    }
    output
}

fn stored_headers(target: &Target) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    let cookie = string_at(&target.session, "cookie");
    let access = string_at(&target.session, "access_token");
    if !cookie.is_empty() {
        headers.insert("Cookie".into(), cookie);
    }
    if !access.is_empty() {
        headers.insert("Authorization".into(), format!("Bearer {access}"));
    }
    if !headers.is_empty()
        && target.station_type == "newapi"
        && !target.user_id.is_empty()
        && target.user_id.bytes().all(|byte| byte.is_ascii_digit())
    {
        headers.insert("New-Api-User".into(), target.user_id.clone());
    }
    headers
}

fn stored_access_token(session: &Value) -> Option<String> {
    let token = string_at(session, "access_token");
    if token.is_empty() {
        return None;
    }
    match jwt_expiry(&token) {
        Some(expiry) if unix_seconds() + TOKEN_EXPIRY_MARGIN_SECONDS >= expiry => None,
        _ => Some(token),
    }
}

fn jwt_expiry(token: &str) -> Option<f64> {
    let encoded = token.split('.').nth(1)?.trim_end_matches('=');
    let decoded = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    number(&claims["exp"])
}

fn browser_headers() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([
        ("Accept", "application/json"),
        ("Accept-Language", ACCEPT_LANGUAGE),
        (
            "User-Agent",
            if cfg!(target_os = "windows") {
                WINDOWS_USER_AGENT
            } else {
                MACOS_USER_AGENT
            },
        ),
    ])
}

async fn read_limited(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let gzip = response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"gzip"));
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(anyhow!("relay answer too large"));
    }
    let mut bytes = Vec::new();
    while let Some(part) = response.chunk().await? {
        if bytes.len() + part.len() > MAX_RESPONSE_BYTES {
            return Err(anyhow!("relay answer too large"));
        }
        bytes.extend_from_slice(&part);
    }
    if gzip {
        use std::io::Read;
        let mut decoded = Vec::new();
        flate2::read::MultiGzDecoder::new(bytes.as_slice())
            .take(MAX_RESPONSE_BYTES as u64 + 1)
            .read_to_end(&mut decoded)?;
        if decoded.len() > MAX_RESPONSE_BYTES {
            return Err(anyhow!("relay answer too large"));
        }
        return Ok(decoded);
    }
    Ok(bytes)
}

async fn read_json(response: reqwest::Response) -> Result<Value> {
    if !response.status().is_success() {
        return Err(anyhow!("relay answered {}", response.status()));
    }
    serde_json::from_slice(&read_limited(response).await?).context("relay JSON")
}

fn payload_refuses_session(payload: &Value) -> bool {
    let Some(payload) = payload.as_object() else {
        return false;
    };
    let failed = payload.get("success") == Some(&Value::Bool(false))
        || matches!(
            payload.get("code"),
            Some(Value::Number(number))
                if matches!(number.as_i64(), Some(401 | 403))
        )
        || matches!(payload.get("code"), Some(Value::String(code)) if matches!(code.as_str(), "401" | "403"));
    if !failed {
        return false;
    }
    let message = ["message", "error", "msg"]
        .into_iter()
        .filter_map(|key| payload.get(key).and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    SESSION_REFUSAL_MARKERS
        .iter()
        .any(|marker| message.contains(marker))
}

fn rejects_account_header(payload: &Value) -> bool {
    ["message", "error", "msg"].into_iter().any(|key| {
        payload[key]
            .as_str()
            .is_some_and(|message| message.to_lowercase().contains("new-api-user"))
    })
}

fn control_api_root(origin: &str) -> Option<String> {
    let mut url = Url::parse(origin).ok()?;
    let path = url.path().trim_end_matches('/');
    if !path.to_lowercase().ends_with("/api") {
        url.set_path(&format!("{path}/api"));
    }
    Some(url.as_str().trim_end_matches('/').to_owned())
}

fn page_from_payload(
    payload: &Value,
    target: &Target,
    family: &str,
    requested: usize,
) -> TargetPage {
    page_from_payload_with_quota(payload, target, family, requested, 0.0)
}

fn page_from_payload_with_quota(
    payload: &Value,
    target: &Target,
    family: &str,
    requested: usize,
    quota_unit: f64,
) -> TargetPage {
    let data = &payload["data"];
    let Some(items) = data["items"].as_array() else {
        return TargetPage::Unavailable;
    };
    let total = data["total"]
        .as_u64()
        .map(|value| value as usize)
        .unwrap_or(0);
    let applied = data["page_size"]
        .as_u64()
        .map(|value| value as usize)
        .filter(|value| *value > 0)
        .unwrap_or(requested);
    let fallback = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let records = deduplicate(
        items
            .iter()
            .filter_map(|row| project_row(row, target, family, &fallback, quota_unit))
            .collect(),
    );
    TargetPage::Read {
        total: total.max(records.len()),
        page_rows: applied,
        records,
    }
}

fn payload_has_quota(payload: &Value) -> bool {
    payload["data"]["items"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| !item["quota"].is_null()))
}

fn project_row(
    row: &Value,
    target: &Target,
    family: &str,
    fallback_timestamp: &str,
    quota_unit: f64,
) -> Option<Value> {
    let timestamp = ["created_at", "createdAt", "timestamp"]
        .into_iter()
        .find_map(|key| safe_timestamp(&row[key]))
        .unwrap_or_else(|| fallback_timestamp.to_owned());
    let envelope = usage_envelope(row);
    let cache_read = first_number(row, &["cache_read_tokens", "cached_tokens"])
        .or_else(|| envelope.get("cache_tokens").and_then(number));
    let cache_write = first_number(row, &["cache_creation_tokens", "cache_write_tokens"]);
    let prompt = number(&row["prompt_tokens"]).or_else(|| {
        let parts = [number(&row["input_tokens"]), cache_read, cache_write];
        parts
            .iter()
            .any(Option::is_some)
            .then(|| parts.into_iter().flatten().sum())
    });
    let completion = first_number(row, &["completion_tokens", "output_tokens"])
        .or_else(|| number(&row["output_tokens"]));
    let model = ["model_name", "model", "requested_model"]
        .into_iter()
        .map(|key| safe_text(&row[key], 96))
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    let total_tokens =
        first_number(row, &["total_tokens", "token_count", "tokens"]).or_else(|| {
            (prompt.is_some() || completion.is_some())
                .then(|| prompt.unwrap_or(0.0) + completion.unwrap_or(0.0))
        });
    if model.is_empty() && total_tokens.is_none() {
        return None;
    }
    let mut record = Map::new();
    record.insert("timestamp".into(), timestamp.into());
    record.insert("source".into(), family.into());
    record.insert("source_id".into(), target.source_id.clone().into());
    record.insert("source_label".into(), target.provider.clone().into());
    record.insert("source_account".into(), target.account.clone().into());
    record.insert("account_id".into(), target.account_id.clone().into());
    record.insert(
        "source_family".into(),
        if family == "sub2api" {
            "Sub2API".into()
        } else {
            "NewAPI".into()
        },
    );
    let mut insert_text = |key: &str, value: String| {
        if !value.is_empty() {
            record.insert(key.to_owned(), value.into());
        }
    };
    insert_text("model", model);
    insert_text("status", safe_text(&row["status"], 32));
    insert_text("channel", first_text(row, &["channel_name", "channel"], 64));
    insert_text(
        "group",
        first_named_text(row, &["group", "group_name", "group_title"], 64),
    );
    insert_text(
        "key_name",
        first_named_text(row, &["token_name", "key_name", "api_key"], 64),
    );
    insert_text("duration", duration_milliseconds(row));
    insert_text("prompt_tokens", prompt.map(number_text).unwrap_or_default());
    insert_text(
        "completion_tokens",
        completion.map(number_text).unwrap_or_default(),
    );
    insert_text(
        "cache_read_tokens",
        cache_read.map(number_text).unwrap_or_default(),
    );
    insert_text(
        "cache_write_tokens",
        cache_write.map(number_text).unwrap_or_default(),
    );
    insert_text(
        "total_tokens",
        total_tokens.map(number_text).unwrap_or_default(),
    );
    insert_text("cost", row_cost(row, quota_unit));
    Some(Value::Object(record))
}

fn deduplicate(records: Vec<Value>) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut output = Vec::new();
    for record in records {
        let identity = [
            "account_id",
            "timestamp",
            "model",
            "status",
            "prompt_tokens",
            "completion_tokens",
            "total_tokens",
            "key_name",
        ]
        .map(|key| record[key].to_string());
        if seen.insert(identity) {
            output.push(record);
        }
    }
    output
}

fn usage_envelope(row: &Value) -> Map<String, Value> {
    match &row["other"] {
        Value::Object(map) => map.clone(),
        Value::String(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default(),
        _ => Map::new(),
    }
}

fn row_cost(row: &Value, quota_unit: f64) -> String {
    for key in ["actual_cost", "total_cost"] {
        if let Some(value) = number(&row[key]) {
            return number_text(value);
        }
    }
    if let Some(quota) = number(&row["quota"])
        && quota_unit > 0.0
    {
        return number_text(quota / quota_unit);
    }
    number(&row["cost"])
        .or_else(|| number(&row["amount"]))
        .map(number_text)
        .unwrap_or_default()
}

fn duration_milliseconds(row: &Value) -> String {
    for key in ["duration_ms", "latency_ms"] {
        if let Some(value) = number(&row[key]) {
            return number_text(value);
        }
    }
    for key in ["use_time", "duration"] {
        if let Some(value) = number(&row[key]) {
            return number_text((value * 1000.0).round());
        }
    }
    String::new()
}

fn first_number(row: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| number(&row[*key]))
}

fn first_text(row: &Value, keys: &[&str], limit: usize) -> String {
    keys.iter()
        .map(|key| safe_text(&row[*key], limit))
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

fn first_named_text(row: &Value, keys: &[&str], limit: usize) -> String {
    keys.iter()
        .map(|key| named_text(&row[*key], limit))
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

fn named_text(value: &Value, limit: usize) -> String {
    if value.is_string() {
        return safe_text(value, limit);
    }
    if let Some(object) = value.as_object() {
        for key in ["name", "title", "label", "group_name", "model_name"] {
            let text = safe_text(&object[key], limit);
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

fn safe_text(value: &Value, limit: usize) -> String {
    let Some(text) = value.as_str() else {
        return String::new();
    };
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    normalized.chars().take(limit).collect()
}

fn safe_timestamp(value: &Value) -> Option<String> {
    if let Some(raw) = value.as_f64() {
        if !raw.is_finite() {
            return None;
        }
        let mut seconds = raw;
        if seconds > 10_000_000_000.0 {
            seconds /= 1000.0;
        }
        if !(946_684_800.0..=4_102_444_800.0).contains(&seconds) {
            return None;
        }
        return Utc
            .timestamp_opt(seconds as i64, 0)
            .single()
            .map(|time| time.to_rfc3339_opts(SecondsFormat::Secs, true));
    }
    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(time) = DateTime::parse_from_rfc3339(&text.replace('Z', "+00:00")) {
        return Some(
            time.with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Secs, true),
        );
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
    ] {
        if let Ok(time) = NaiveDateTime::parse_from_str(text, format) {
            return Some(time.and_utc().to_rfc3339_opts(SecondsFormat::Secs, true));
        }
    }
    None
}

fn number(value: &Value) -> Option<f64> {
    if value.is_boolean() {
        return None;
    }
    value.as_f64().filter(|number| number.is_finite())
}

fn number_text(number: f64) -> String {
    if number.fract() == 0.0 {
        format!("{number:.0}")
    } else {
        // Python's ``.4g`` means four significant digits, not four
        // characters after the decimal point.  Relay ledger costs are often
        // fractions of a cent (0.01147704), where the fixed-point spelling
        // overstated every value by more than three percent.
        let exponent = number.abs().log10().floor() as i32;
        if exponent < -4 || exponent >= 4 {
            let raw = format!("{number:.3e}");
            if let Some((mantissa, power)) = raw.split_once('e') {
                let power = power.parse::<i32>().unwrap_or(0);
                let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
                return format!(
                    "{mantissa}e{}{:02}",
                    if power < 0 { '-' } else { '+' },
                    power.abs()
                );
            }
        }
        let decimals = (3 - exponent).max(0) as usize;
        format!("{number:.decimals$}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

fn string_at(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().trim().to_owned()
}

fn service_root(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let parts: Vec<&str> = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect();
    let mut keep = parts.len();
    const SUFFIXES: &[&[&str]] = &[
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
    for suffix in SUFFIXES {
        if parts.len() >= suffix.len()
            && parts[parts.len() - suffix.len()..]
                .iter()
                .zip(*suffix)
                .all(|(left, right)| left.eq_ignore_ascii_case(right))
        {
            keep = parts.len() - suffix.len();
            break;
        }
    }
    if keep == parts.len()
        && parts
            .last()
            .is_some_and(|part| part.eq_ignore_ascii_case("v1"))
    {
        keep -= 1;
    }
    url.set_path(
        &parts[..keep]
            .iter()
            .map(|part| format!("/{part}"))
            .collect::<String>(),
    );
    url.set_query(None);
    url.set_fragment(None);
    Some(url.as_str().trim_end_matches('/').to_owned())
}

fn page_json(
    records: Vec<Value>,
    reason: &str,
    sources: Vec<String>,
    total: usize,
    applied_rows: usize,
    page: usize,
    requested_rows: usize,
) -> Value {
    let page_rows = if applied_rows > 0 {
        applied_rows
    } else if total > 0 {
        records.len().max(1)
    } else {
        requested_rows
    };
    let page_count = if page_rows == 0 {
        0
    } else {
        total.div_ceil(page_rows)
    };
    json!({
        "records": records,
        "reason": reason,
        "source_id": sources.first().cloned().unwrap_or_default(),
        "source_ids": sources,
        "total": total,
        "remaining": total.saturating_sub(page.saturating_mul(page_rows)),
        "page": page.max(1),
        "page_count": page_count,
        "page_rows": page_rows,
        "complete": page.saturating_mul(page_rows) >= total,
    })
}

fn monotonic_seconds() -> f64 {
    // The cache only compares deadlines created in this process, so a local
    // epoch keeps the arithmetic monotonic enough while avoiding wall-clock
    // jumps from extending an expired token.
    static START: OnceLock<Instant> = OnceLock::new();
    Instant::now()
        .saturating_duration_since(*START.get_or_init(Instant::now))
        .as_secs_f64()
}

fn unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Apply the log view's time range and text filter without exposing new keys.
pub fn filter_records(
    records: &[Value],
    filter: &str,
    since: Option<f64>,
    until: Option<f64>,
    time_zone: Option<chrono_tz::Tz>,
) -> Vec<Value> {
    let since = since.and_then(epoch_seconds);
    let until = until.and_then(epoch_seconds);
    if since.is_some_and(|value| until.is_some_and(|end| value > end)) {
        return Vec::new();
    }
    let needle = filter.trim().to_lowercase();
    records
        .iter()
        .filter(|record| {
            if since.is_some() || until.is_some() {
                let Some(moment) = record["timestamp"].as_str().and_then(record_seconds) else {
                    return false;
                };
                if since.is_some_and(|value| moment < value)
                    || until.is_some_and(|value| moment > value)
                {
                    return false;
                }
            }
            needle.is_empty() || crate::activity::logs::matches_log_text(record, &needle, time_zone)
        })
        .cloned()
        .collect()
}

fn epoch_seconds(value: f64) -> Option<f64> {
    value.is_finite().then_some(if value > 10_000_000_000.0 {
        value / 1000.0
    } else {
        value
    })
}

fn record_seconds(timestamp: &str) -> Option<f64> {
    DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|time| time.timestamp() as f64)
}

pub fn sources(config: &Path) -> Vec<Value> {
    global_reader().sources(config)
}

#[allow(dead_code)]
pub async fn collect(
    config: &Path,
    source_id: Option<&str>,
    page: usize,
    rows_per_page: Option<usize>,
) -> Value {
    global_reader()
        .collect(config, source_id, page, rows_per_page)
        .await
}

pub async fn collect_managed(
    config: &Path,
    source_id: Option<&str>,
    page: usize,
    rows_per_page: Option<usize>,
) -> (Value, Vec<String>) {
    global_reader()
        .collect_managed(config, source_id, page, rows_per_page)
        .await
}

fn global_reader() -> &'static Reader {
    static READER: OnceLock<Reader> = OnceLock::new();
    READER.get_or_init(Reader::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn fixture(
        origin: &str,
        kind: &str,
        session: Value,
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("router.yaml");
        fs::write(&config, "model_list: []\n").unwrap();
        let runtime = dir.path().join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(
            runtime.join("relay-accounts.json"),
            json!({
                "version": 3,
                "stations": [{
                    "id": "station-a",
                    "name": "Relay Alpha",
                    "type": kind,
                    "origin": origin
                }],
                "accounts": [{
                    "id": "account-a",
                    "station_id": "station-a",
                    "type": kind,
                    "label": "tester",
                    "username": "person@example.test",
                    "user_id": "7",
                    "session": session
                }, {
                    "id": "account-b",
                    "station_id": "station-a",
                    "type": kind,
                    "label": "second",
                    "username": "second@example.test",
                    "session": {}
                }]
            })
            .to_string(),
        )
        .unwrap();
        (dir, config)
    }

    #[test]
    fn sources_are_stable_account_scoped_and_never_include_credentials() {
        let (dir, config) = fixture(
            "https://relay.example.test",
            "newapi",
            json!({"cookie":"secret-cookie","access_token":"secret-token"}),
        );
        let values = Reader::new().sources(&config);
        assert_eq!(values.len(), 2);
        assert_eq!(values[0]["label"], "relay.example.test · person");
        assert_eq!(values[0]["available"], true);
        assert_eq!(values[1]["label"], "relay.example.test · second");
        assert_eq!(values[1]["available"], false);
        let id = values[0]["id"].as_str().unwrap();
        assert_eq!(id.len(), 16);
        assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let serialized = Value::Array(values).to_string();
        assert!(!serialized.contains("secret-cookie"));
        assert!(!serialized.contains("secret-token"));
        drop(dir);
    }

    fn write_relay_document(config: &Path, document: Value) {
        let path = crate::relay::data_path(config, "relay-accounts.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, document.to_string()).unwrap();
    }

    #[test]
    fn usage_targets_follow_provider_slots_and_account_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        fs::write(
            &config,
            r#"
providers:
  relay:
    api_base: https://relay.example.test/v1
    api_keys:
      - id: slot-a
        name: a
        value: replace-me-a
      - id: slot-b
        name: b
        value: replace-me-b
    x-young-router-relay-keys:
      version: 1
      slots:
        - id: slot-a
          api_key_name: a
          source:
            kind: relay
            station_id: station-one
            account_id: login-a
            resource_id: newapi-1
        - id: slot-b
          api_key_name: b
          source:
            kind: relay
            station_id: station-one
            account_id: login-b
            resource_id: newapi-2
model_list:
  - model_name: one
    litellm_params:
      model: openai/one
      api_base: https://relay.example.test/v1
    model_info:
      id: a1b2c3d4
      provider: relay
      api_key_name: a
      x-young-router-provider-key-id: slot-a
  - model_name: two
    litellm_params:
      model: openai/two
      api_base: https://relay.example.test/v1
    model_info:
      id: e5f6a7b8
      provider: relay
      api_key_name: b
      x-young-router-provider-key-id: slot-b
"#,
        )
        .unwrap();
        write_relay_document(
            &config,
            json!({
                "version": 3,
                "stations": [{"id":"station-one","name":"relay","origin":"https://relay.example.test","type":"newapi"}],
                "accounts": []
            }),
        );

        let targets = targets(&config);
        assert_eq!(targets.len(), 2);
        assert_eq!(
            targets
                .iter()
                .map(|target| (target.account_id.as_str(), target.api_key.as_str()))
                .collect::<Vec<_>>(),
            [("login-a", "replace-me-a"), ("login-b", "replace-me-b")]
        );
        assert_eq!(targets[0].provider, "relay");
        assert_eq!(targets[0].api_base, "https://relay.example.test/v1");
        assert!(targets[0].fallback_keys.is_empty());
        assert_ne!(targets[0].source_id, targets[1].source_id);
    }

    #[test]
    fn usage_targets_keep_a_moved_relay_under_its_provider_name() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        fs::write(
            &config,
            r#"
providers:
  relay:
    api_base: https://api.relay.test/v1
    x-young-router-provider-source:
      kind: relay
      station_id: station-test
    api_keys:
      - id: slot-a
        name: default
        value: replace-me
    x-young-router-relay-keys:
      version: 1
      slots:
        - id: slot-a
          api_key_name: default
          source:
            kind: relay
            station_id: station-test
            account_id: login-test
            resource_id: newapi-1
  vendor:
    api_base: https://api.vendor.test/v1
    api_keys:
      - name: default
        value: replace-vendor
model_list:
  - model_name: moved
    litellm_params:
      model: openai/moved
      api_base: https://api.relay.test/v1
    model_info:
      id: a1b2c3d4
      provider: relay
      api_key_name: default
      x-young-router-provider-key-id: slot-a
  - model_name: vendor-chat
    litellm_params:
      model: openai/vendor-chat
      api_base: https://api.vendor.test/v1
    model_info:
      id: e5f6a7b8
      provider: vendor
      api_key_name: default
"#,
        )
        .unwrap();
        write_relay_document(
            &config,
            json!({
                "version": 3,
                "stations": [{"id":"station-test","name":"relay","origin":"https://relay-moved.test","type":"newapi"}],
                "accounts": [{"id":"login-test","station_id":"station-test","type":"newapi","label":"tester","origin":"https://relay-moved.test","username":"tester@example.test","session":{"access_token":"session-token"}}]
            }),
        );

        let targets = targets(&config);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].provider, "relay");
        assert_eq!(targets[0].api_base, "https://api.relay.test/v1");
        assert_eq!(targets[0].account, "tester");
        assert!(targets[0].available);
        let sources = Reader::new().sources(&config);
        assert_eq!(sources[0]["label"], "relay · tester");
    }

    #[test]
    fn usage_numbers_keep_four_significant_digits_like_the_original() {
        assert_eq!(number_text(0.01147704), "0.01148");
        assert_eq!(number_text(0.002468), "0.002468");
        assert_eq!(number_text(0.000123456), "0.0001235");
        assert_eq!(number_text(12345.5), "1.235e+04");
        let target = Target {
            provider: "relay".into(),
            account: "tester".into(),
            account_id: "login".into(),
            origin: "https://relay.example.test".into(),
            api_base: "https://relay.example.test/v1".into(),
            api_key: String::new(),
            fallback_keys: Vec::new(),
            station_type: "sub2api".into(),
            user_id: String::new(),
            session: json!({}),
            source_id: "0000000000000000".into(),
            available: false,
        };
        let row = project_row(
            &json!({
                "model": "claude-opus-5-5",
                "input_tokens": 2,
                "output_tokens": 305,
                "cache_read_tokens": 31,
                "cache_creation_tokens": 690,
                "actual_cost": 0.01147704
            }),
            &target,
            "sub2api",
            "2026-01-01T00:00:00Z",
            0.0,
        )
        .unwrap();
        assert_eq!(row["prompt_tokens"], "723");
        assert_eq!(row["cost"], "0.01148");
    }

    #[tokio::test]
    async fn newapi_reads_the_account_feed_with_quota_and_private_headers() {
        #[derive(Clone)]
        struct StateHeaders {
            calls: Arc<AtomicUsize>,
        }
        let headers_seen = StateHeaders {
            calls: Arc::new(AtomicUsize::new(0)),
        };
        let seen = headers_seen.clone();
        let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let seen = seen.clone();
            async move {
                match uri.path() {
                    "/api/log/self" => {
                        assert_eq!(uri.query(), Some("p=2&page_size=50"));
                        assert_eq!(headers["cookie"], "fixture=session");
                        assert_eq!(headers["authorization"], "Bearer api-access");
                        assert_eq!(headers["new-api-user"], "7");
                        assert!(
                            headers["user-agent"]
                                .to_str()
                                .unwrap()
                                .starts_with("Mozilla/5.0")
                        );
                        seen.calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "success": true,
                            "data": {
                                "items": [{
                                    "created_at": 1_750_000_000,
                                    "model_name": "gpt-usage",
                                    "status": "success",
                                    "channel_name": "primary",
                                    "group": {"name": "team"},
                                    "token_name": "Work key",
                                    "use_time": 2,
                                    "prompt_tokens": 100,
                                    "completion_tokens": 20,
                                    "other": "{\"cache_tokens\":40}",
                                    "quota": 2500
                                }],
                                "total": 101,
                                "page_size": 50
                            }
                        }))
                        .into_response()
                    }
                    "/api/status" => Json(json!({"data":{"quota_per_unit":1000}})).into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_dir, config) = fixture(
            &format!("http://{address}"),
            "newapi",
            json!({"cookie":"fixture=session","access_token":"api-access"}),
        );
        let sources = Reader::new().sources(&config);
        let source = sources[0]["id"].as_str().unwrap();
        let page = Reader::new()
            .collect(&config, Some(source), 2, Some(50))
            .await;
        assert_eq!(page["reason"], "");
        assert_eq!(page["total"], 101);
        assert_eq!(page["page"], 2);
        assert_eq!(page["page_rows"], 50);
        assert_eq!(page["page_count"], 3);
        assert_eq!(page["remaining"], 1);
        let row = &page["records"][0];
        assert_eq!(row["source_family"], "NewAPI");
        assert_eq!(row["model"], "gpt-usage");
        assert_eq!(row["group"], "team");
        assert_eq!(row["key_name"], "Work key");
        assert_eq!(row["duration"], "2000");
        assert_eq!(row["cache_read_tokens"], "40");
        assert_eq!(row["total_tokens"], "120");
        assert_eq!(row["cost"], "2.5");
        assert_eq!(row["timestamp"], "2025-06-15T15:06:40Z");
        let text = page.to_string();
        assert!(!text.contains("fixture=session"));
        assert!(!text.contains("api-access"));
        task.abort();
    }

    #[tokio::test]
    async fn sub2api_refuses_then_refreshes_once_and_projects_safe_rows() {
        #[derive(Clone)]
        struct Calls(Arc<AtomicUsize>);
        let calls = Calls(Arc::new(AtomicUsize::new(0)));
        let shared = calls.clone();
        let app = Router::new().fallback(
            move |method: axum::http::Method, uri: Uri, headers: HeaderMap, body: String| {
                let shared = shared.clone();
                async move {
                    match (method.as_str(), uri.path()) {
                        ("POST", "/api/v1/auth/refresh") => {
                            assert_eq!(headers["x-user-ui-request"], "1");
                            let request: Value = serde_json::from_str(&body).unwrap();
                            assert_eq!(request["refresh_token"], "refresh-old");
                            Json(json!({"data":{
                                "access_token":"access-new",
                                "refresh_token":"refresh-new",
                                "expires_in":3600
                            }}))
                            .into_response()
                        }
                        ("GET", "/api/v1/usage") => {
                            assert_eq!(
                                uri.query(),
                                Some("page=1&page_size=20&sort_by=created_at&sort_order=desc")
                            );
                            assert_eq!(headers["cookie"], "dash=session");
                            assert!(!headers.contains_key("new-api-user"));
                            let call = shared.0.fetch_add(1, Ordering::SeqCst);
                            if call == 0 {
                                assert_eq!(headers["authorization"], "Bearer access-old");
                                return (
                                    StatusCode::UNAUTHORIZED,
                                    Json(json!({"success":false,"message":"session expired"})),
                                )
                                    .into_response();
                            }
                            assert_eq!(headers["authorization"], "Bearer access-new");
                            Json(json!({
                                "data": {
                                    "items": [{
                                        "created_at": "2025-06-15T15:06:40Z",
                                        "model": "claude-usage",
                                        "status": "completed",
                                        "group": {"id":21,"name":"Mixed"},
                                        "token_name": "Sub key",
                                        "duration_ms": 1250,
                                        "input_tokens": 80,
                                        "cache_read_tokens": 20,
                                        "cache_write_tokens": 5,
                                        "output_tokens": 15,
                                    "actual_cost": 0.0125
                                    }],
                                    "total": 1,
                                    "page_size": 20
                                }
                            }))
                            .into_response()
                        }
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_dir, config) = fixture(
            &format!("http://{address}"),
            "sub2api",
            json!({
                "cookie":"dash=session",
                "access_token":"access-old",
                "refresh_token":"refresh-old"
            }),
        );
        let sources = Reader::new().sources(&config);
        let source = sources[0]["id"].as_str().unwrap();
        let page = Reader::new()
            .collect(&config, Some(source), 1, Some(20))
            .await;
        assert_eq!(calls.0.load(Ordering::SeqCst), 2);
        assert_eq!(page["reason"], "");
        assert_eq!(page["records"].as_array().unwrap().len(), 1);
        let row = &page["records"][0];
        assert_eq!(row["source_family"], "Sub2API");
        assert_eq!(row["model"], "claude-usage");
        assert_eq!(row["group"], "Mixed");
        assert_eq!(row["prompt_tokens"], "105");
        assert_eq!(row["completion_tokens"], "15");
        assert_eq!(row["total_tokens"], "120");
        assert_eq!(row["cost"], "0.0125");
        let text = page.to_string();
        assert!(!text.contains("access-old"));
        assert!(!text.contains("access-new"));
        assert!(!text.contains("refresh-old"));
        assert!(!text.contains("refresh-new"));
        task.abort();
    }

    #[tokio::test]
    async fn stalled_usage_get_retries_once_but_http_failures_do_not_retry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().fallback(move || {
            let attempt = count.fetch_add(1, Ordering::SeqCst);
            async move {
                match attempt {
                    0 => std::future::pending().await,
                    1 => Json(json!({"code":0})).into_response(),
                    _ => StatusCode::TOO_MANY_REQUESTS.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/v1/usage", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut reader = Reader::new();
        reader.client = Client::builder()
            .no_proxy()
            .read_timeout(Duration::from_millis(500))
            .build()
            .unwrap();
        let headers = BTreeMap::new();
        assert!(matches!(
            reader.get_json(&url, &headers).await,
            Fetch::Ok(_)
        ));
        assert!(matches!(
            reader.get_json(&url, &headers).await,
            Fetch::Failed
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        task.abort();
    }

    #[tokio::test]
    async fn managed_usage_reads_gzip_and_distinguishes_oversize_from_missing_endpoint() {
        use std::io::Write;
        let app = Router::new().route(
            "/api/v1/usage",
            axum::routing::get(|uri: Uri, headers: HeaderMap| async move {
                assert_eq!(headers["accept-encoding"], "gzip");
                let mut body =
                    json!({"data":{"items":[{"model":"compressed","input_tokens":7}]}}).to_string();
                match uri.query().unwrap().split('&').next().unwrap() {
                    "page=1" => {}
                    "page=2" => body.push_str(&" ".repeat(MAX_RESPONSE_BYTES)),
                    _ => return StatusCode::NOT_FOUND.into_response(),
                }
                let mut gzip =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                gzip.write_all(body.as_bytes()).unwrap();
                ([("content-encoding", "gzip")], gzip.finish().unwrap()).into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_dir, config) = fixture(
            &format!("http://{address}"),
            "sub2api",
            json!({"cookie":"dash=session"}),
        );
        let sources = sources(&config);
        let source = sources[0]["id"].as_str().unwrap();
        let read = |page| collect_managed(&config, Some(source), page, Some(300));
        assert_eq!(read(1).await.0["records"][0]["model"], "compressed");
        assert_eq!(read(2).await.0["reason"], REASON_UNAVAILABLE);
        assert_eq!(read(3).await.0["reason"], REASON_UNSUPPORTED);
        task.abort();
    }

    #[tokio::test]
    async fn expired_or_unknown_sources_return_stable_reasons() {
        let app = Router::new().fallback(|| async {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"success":false,"message":"login expired"})),
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_dir, config) = fixture(
            &format!("http://{address}"),
            "sub2api",
            json!({"cookie":"dash=session"}),
        );
        let source = sources(&config)[0]["id"].as_str().unwrap().to_owned();
        let unknown = collect(&config, Some("not-a-source"), 1, None).await;
        assert_eq!(unknown["reason"], REASON_UNKNOWN_SOURCE);
        let expired = collect(&config, Some(&source), 1, None).await;
        assert_eq!(expired["reason"], REASON_LOGIN_EXPIRED);
        task.abort();
    }

    #[test]
    fn filter_records_applies_time_range_and_case_insensitive_text() {
        let records = vec![
            json!({"timestamp":"2025-06-15T15:06:40Z","model":"Alpha"}),
            json!({"timestamp":"2025-06-15T16:00:00Z","model":"Beta"}),
        ];
        assert_eq!(filter_records(&records, "alpha", None, None, None).len(), 1);
        assert_eq!(
            filter_records(
                &records,
                "",
                Some(1_750_000_000.0),
                Some(1_750_003_000.0),
                None
            )
            .len(),
            1
        );
        assert_eq!(
            filter_records(
                &records,
                "",
                Some(1_750_000_000_000.0),
                Some(1_750_003_000_000.0),
                None
            )
            .len(),
            1
        );
        let zone = Some(chrono_tz::Asia::Shanghai);
        assert_eq!(
            filter_records(&records, "2025-06-15 23:06:40", None, None, zone),
            records[..1]
        );
        assert!(filter_records(&records, "15:06:40", None, None, zone).is_empty());
    }

    #[tokio::test]
    async fn targets_are_read_concurrently_and_keep_their_document_order() {
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let gate = gate.clone();
            async move {
                if uri.path() != "/api/log/self" {
                    return StatusCode::NOT_FOUND.into_response();
                }
                gate.wait().await;
                let cookie = headers["cookie"].to_str().unwrap();
                let model = if cookie.contains("who=a") {
                    "model-a"
                } else {
                    "model-b"
                };
                Json(json!({
                    "success": true,
                    "data": {
                        "items": [{"created_at": 1_750_000_000, "model_name": model, "status": "success"}],
                        "total": 1
                    }
                }))
                .into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        fs::write(&config, "model_list: []\n").unwrap();
        write_relay_document(
            &config,
            json!({
                "version": 3,
                "stations": [{"id": "s", "name": "Relay", "type": "newapi", "origin": format!("http://{address}")}],
                "accounts": [
                    {"id": "a", "station_id": "s", "type": "newapi", "label": "a", "username": "a", "user_id": "7", "session": {"cookie": "who=a"}},
                    {"id": "b", "station_id": "s", "type": "newapi", "label": "b", "username": "b", "user_id": "8", "session": {"cookie": "who=b"}}
                ]
            }),
        );
        let source_ids: Vec<Value> = sources(&config)
            .into_iter()
            .map(|source| source["id"].clone())
            .collect();
        assert_eq!(source_ids.len(), 2);
        let page = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            Reader::new().collect(&config, None, 1, None),
        )
        .await
        .expect("the second target must not wait for the first to finish");
        assert_eq!(page["reason"], "");
        assert_eq!(page["source_ids"], json!(source_ids));
        let records = page["records"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["source_id"], source_ids[0]);
        assert_eq!(records[1]["source_id"], source_ids[1]);
        task.abort();
        crate::relay::quota::forget(&format!("http://{address}"));
    }

    #[tokio::test]
    async fn quota_unit_is_shared_with_the_account_balance_reader() {
        let status_calls = Arc::new(AtomicUsize::new(0));
        let counter = status_calls.clone();
        let app = Router::new().fallback(move |uri: Uri| {
            let counter = counter.clone();
            async move {
                match uri.path() {
                    "/api/log/self" => Json(json!({
                        "success": true,
                        "data": {"items": [{"created_at": 1_750_000_000, "model_name": "priced", "quota": 1234}], "total": 1}
                    }))
                    .into_response(),
                    "/api/status" => {
                        counter.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"data": {"quota_per_unit": 500_000}})).into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_dir, config) = fixture(
            &origin,
            "newapi",
            json!({"cookie": "fixture=session", "access_token": "api-access"}),
        );
        let source = sources(&config)[0]["id"].as_str().unwrap().to_owned();
        crate::relay::quota::forget(&origin);
        crate::relay::quota::remember(&origin, 500_000.0);
        let cached = Reader::new()
            .collect(&config, Some(&source), 1, Some(20))
            .await;
        assert_eq!(cached["records"][0]["cost"], "0.002468");
        assert_eq!(status_calls.load(Ordering::SeqCst), 0);

        crate::relay::quota::forget(&origin);
        let loaded = Reader::new()
            .collect(&config, Some(&source), 1, Some(20))
            .await;
        assert_eq!(loaded["records"][0]["cost"], "0.002468");
        assert_eq!(status_calls.load(Ordering::SeqCst), 1);
        let _ = Reader::new()
            .collect(&config, Some(&source), 1, Some(20))
            .await;
        assert_eq!(status_calls.load(Ordering::SeqCst), 1);
        task.abort();
        crate::relay::quota::forget(&origin);
    }
}
