use crate::{
    config::{save, text},
    core::Failure,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};
pub mod balance;
pub mod browser;
pub(crate) mod quota;
pub mod remote;
const BAD: Failure = ("invalid_action", "Invalid station or account");
const IO: Failure = ("persistence_error", "Cannot read or write relay accounts");
const CONFLICT: Failure = ("revision_conflict", "Relay accounts changed; reload first");
const SECRET: Failure = (
    "invalid_secret",
    "The requested secret field is unavailable",
);
pub(crate) fn data_path(config: &Path, name: &str) -> PathBuf {
    crate::runtime_paths::runtime_directory(config).join(name)
}
#[derive(Clone, Default)]
pub struct Relay {
    operations: Vec<Value>,
    draft: Option<Value>,
    draft_staged: bool,
    import_staged: bool,
    baseline: Option<String>,
    base: u64,
    last_action: Value,
    resource_keys: std::collections::HashMap<(String, String), String>,
    auto_grouping_baselines:
        std::collections::HashMap<String, remote::mutations::AutoGroupingBaseline>,
}
fn read(path: &Path) -> Result<Option<String>, Failure> {
    let file = data_path(path, "relay-accounts.json");
    if file.is_symlink() {
        return Err(IO);
    }
    match fs::read_to_string(file) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(IO),
    }
}
fn parse(raw: Option<&str>) -> Result<Value, Failure> {
    let loaded = if let Some(s) = raw {
        serde_json::from_str(s).map_err(|_| IO)?
    } else {
        json!({"version":1,"accounts":[],"pending_credential_cleanups":[]})
    };
    decode_storage(loaded).map(|(value, _)| value)
}
fn id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
fn field(v: &Value) -> Result<&str, Failure> {
    let s = text(v);
    if s.is_empty() || s.chars().count() > 160 || s.contains(char::is_control) {
        return Err(BAD);
    }
    Ok(s)
}
pub(super) fn normalize_action(v: &Value) -> String {
    text(v)
        .trim()
        .replace(['.', '-', '/'], "_")
        .to_ascii_lowercase()
}
fn origin(v: &Value) -> Result<String, Failure> {
    let raw = text(v);
    if raw.is_empty() || raw.chars().count() > 2048 {
        return Err(BAD);
    }
    let mut url = reqwest::Url::parse(raw)
        .or_else(|_| reqwest::Url::parse(&format!("https://{}", raw.trim_start_matches('/'))))
        .map_err(|_| BAD)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(BAD);
    }
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_lowercase();
    let loopback = host == "localhost"
        || host.ends_with(".localhost")
        || matches!(host.as_str(), "127.0.0.1" | "::1" | "0:0:0:0:0:0:0:1");
    if url.scheme() != "https" && !loopback {
        return Err(BAD);
    }
    url.set_host(Some(&host)).map_err(|_| BAD)?;
    let mut parts: Vec<String> = url
        .path_segments()
        .map(|parts| {
            parts
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    while parts.last().is_some_and(|part| {
        matches!(
            part.to_ascii_lowercase().as_str(),
            "login" | "signin" | "sign-in" | "dashboard" | "v1"
        )
    }) {
        parts.pop();
    }
    let path = if parts.is_empty() {
        String::new()
    } else {
        format!("/{}", parts.join("/"))
    };
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.as_str().trim_end_matches('/').to_string())
}
fn persisted_origin(v: &Value) -> Result<String, Failure> {
    let canonical = origin(v)?;
    let raw = text(v);
    if raw.is_empty() || raw.chars().count() > 2048 {
        return Err(BAD);
    }
    let candidate = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{}", raw.trim_start_matches('/'))
    };
    let scheme_end = candidate.find("://").ok_or(BAD)?;
    let after_scheme = &candidate[scheme_end + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() {
        return Err(BAD);
    }
    let rest = &after_scheme[authority_end..];
    let path_end = rest.find(['?', '#']).unwrap_or(rest.len());
    let mut parts: Vec<&str> = rest[..path_end]
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    while parts.last().is_some_and(|part| {
        part.eq_ignore_ascii_case("login")
            || part.eq_ignore_ascii_case("signin")
            || part.eq_ignore_ascii_case("sign-in")
            || part.eq_ignore_ascii_case("dashboard")
            || part.eq_ignore_ascii_case("v1")
    }) {
        parts.pop();
    }
    let path = if parts.is_empty() {
        String::new()
    } else {
        format!("/{}", parts.join("/"))
    };
    let scheme = canonical
        .split_once("://")
        .map(|(scheme, _)| scheme)
        .ok_or(BAD)?;
    Ok(format!("{scheme}://{authority}{path}"))
}
pub(crate) fn station_origin_key(v: &Value) -> Result<String, Failure> {
    let normalized = origin(v)?;
    let mut url = reqwest::Url::parse(&normalized).map_err(|_| BAD)?;
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    let host = host
        .strip_prefix("www.")
        .filter(|host| !host.is_empty())
        .unwrap_or(host)
        .to_owned();
    url.set_host(Some(&host)).map_err(|_| BAD)?;
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.as_str().trim_end_matches('/').to_owned())
}
pub(crate) fn normalize_relay_origin(v: &Value) -> Result<String, Failure> {
    origin(v)
}

const MAX_RELAY_ACCOUNTS: usize = 64;
const MAX_RELAY_REMOVALS: usize = 128;

const LOGIN_STATUSES: [&str; 4] = ["signed_out", "signed_in", "expired", "unknown"];
const RESOURCE_STATUSES: [&str; 3] = ["idle", "ready", "unavailable"];
const RESOURCE_ERRORS: [&str; 5] = [
    "none",
    "login_expired",
    "no_api_keys",
    "no_models",
    "unavailable",
];

fn private_text(value: Option<&Value>, limit: usize, required: bool) -> Result<String, Failure> {
    let result = value
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if (required && result.is_empty())
        || result.len() > limit
        || result.contains(['\0', '\r', '\n'])
    {
        return Err(IO);
    }
    Ok(result.to_owned())
}

pub(crate) fn normalized_timestamp(value: Option<&Value>, microseconds: bool) -> String {
    let Some(raw) = value.and_then(Value::as_str).map(str::trim) else {
        return String::new();
    };
    if raw.is_empty() || raw.ends_with('z') {
        return String::new();
    }
    let mut normalized = raw.replace(' ', "T");
    let bytes = normalized.as_bytes();
    if bytes.len() >= 6 {
        let offset = bytes.len() - 5;
        if matches!(bytes[offset], b'+' | b'-')
            && bytes[offset + 1..].iter().all(u8::is_ascii_digit)
        {
            normalized.insert(offset + 3, ':');
        }
    }
    chrono::DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|stamp| {
            stamp.with_timezone(&chrono::Utc).to_rfc3339_opts(
                if microseconds {
                    chrono::SecondsFormat::Micros
                } else {
                    chrono::SecondsFormat::Secs
                },
                true,
            )
        })
        .unwrap_or_default()
}

fn private_group_multiplier(value: Option<&Value>) -> Option<f64> {
    let parsed = match value? {
        Value::Bool(_) | Value::Null => return None,
        Value::Number(number) => number.as_f64()?,
        Value::String(value) if !value.trim().is_empty() => value.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (parsed.is_finite() && parsed >= 0.0).then_some(parsed)
}

pub(crate) fn safe_groups(value: Option<&Value>) -> Result<Vec<Value>, Failure> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let rows = value
        .as_array()
        .filter(|rows| rows.len() <= 256)
        .ok_or(IO)?;
    let mut groups = Vec::with_capacity(rows.len());
    let mut ids = std::collections::HashSet::new();
    for row in rows {
        let object = row.as_object().ok_or(IO)?;
        let id_value = object.get("id").or_else(|| object.get("group_id"));
        let id = resource_group_id(id_value)?;
        if id.is_empty() || !ids.insert(id.clone()) {
            return Err(IO);
        }
        let fallback_name = Value::String(id.clone());
        let name_value = object
            .get("name")
            .or_else(|| object.get("group_name"))
            .unwrap_or(&fallback_name);
        let name = resource_name(Some(name_value), &id)?;
        let mut group = json!({"id":id,"name":name});
        let multiplier_value = object
            .get("rate_multiplier")
            .or_else(|| object.get("ratio"))
            .or_else(|| object.get("multiplier"));
        if let Some(multiplier) = private_group_multiplier(multiplier_value) {
            group["multiplier"] = json!(multiplier);
        }
        groups.push(group);
    }
    Ok(groups)
}

fn private_session(raw: &Value, remember_session: bool) -> Result<Value, Failure> {
    let session = match raw.get("session") {
        None | Some(Value::Null) => return Ok(json!({})),
        Some(Value::Object(session)) => session,
        Some(_) => return Err(IO),
    };
    if session
        .keys()
        .any(|key| !matches!(key.as_str(), "cookie" | "access_token" | "refresh_token"))
    {
        return Err(IO);
    }
    let cookie = private_text(session.get("cookie"), 32768, false)?;
    let access_token = private_text(session.get("access_token"), 32768, false)?;
    let refresh_token = private_text(session.get("refresh_token"), 32768, false)?;
    if !remember_session || (cookie.is_empty() && access_token.is_empty()) {
        return Ok(json!({}));
    }
    Ok(json!({
        "cookie":cookie,
        "access_token":access_token,
        "refresh_token":refresh_token,
    }))
}

pub(crate) fn private_string_map(value: Option<&Value>, limit: usize) -> Value {
    let mut output = serde_json::Map::new();
    for (key, value) in value.and_then(Value::as_object).into_iter().flatten() {
        let valid = !key.trim().is_empty()
            && value.as_str().is_some_and(|value| {
                !value.trim().is_empty()
                    && value.len() <= limit
                    && !value.contains(['\0', '\r', '\n'])
            });
        if valid {
            output.insert(key.clone(), value.clone());
        }
    }
    Value::Object(output)
}

pub(crate) fn private_group_map(value: Option<&Value>) -> Value {
    let mut output = serde_json::Map::new();
    for (key, value) in value.and_then(Value::as_object).into_iter().flatten() {
        let normalized = match value {
            Value::String(value) => Some(value.trim().to_owned()),
            Value::Number(value) if value.is_i64() || value.is_u64() => Some(value.to_string()),
            _ => None,
        };
        if let Some(normalized) = normalized
            && !key.trim().is_empty()
            && !normalized.is_empty()
            && normalized.len() <= 160
            && !normalized.contains(['\0', '\r', '\n'])
        {
            output.insert(key.clone(), json!(normalized));
        }
    }
    Value::Object(output)
}

fn private_balance(value: Option<&Value>) -> Result<Value, Failure> {
    match value {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::Bool(_)) => Err(IO),
        Some(Value::Number(value)) => value
            .as_f64()
            .filter(|value| value.is_finite())
            .map(|value| json!(value))
            .ok_or(IO),
        Some(_) => Err(IO),
    }
}

fn private_user_id(value: Option<&Value>) -> String {
    let raw = match value {
        Some(Value::Bool(_)) | None | Some(Value::Null) => return String::new(),
        Some(Value::String(value)) => value.trim().to_owned(),
        Some(Value::Number(value)) if value.is_i64() || value.is_u64() => value.to_string(),
        _ => return String::new(),
    };
    if raw.is_empty()
        || raw.chars().count() > 32
        || !raw.chars().all(|character| character.is_ascii_digit())
    {
        return String::new();
    }
    raw
}

fn private_account(raw: &Value) -> Result<Value, Failure> {
    let object = raw.as_object().ok_or(IO)?;
    let account_type = object
        .get("type")
        .and_then(Value::as_str)
        .filter(|value| matches!(*value, "newapi" | "sub2api"))
        .ok_or(IO)?;
    let id = relay_identifier(
        object.get("id").unwrap_or(&Value::Null),
        RelayIdentifier::Account,
    )
    .map_err(|_| IO)?;
    let station_id = if object.get("station_id").is_some_and(json_truthy) {
        relay_identifier(
            object.get("station_id").unwrap_or(&Value::Null),
            RelayIdentifier::Station,
        )
        .map_err(|_| IO)?
    } else {
        String::new()
    };
    let login_status = object
        .get("login_status")
        .and_then(Value::as_str)
        .filter(|value| LOGIN_STATUSES.contains(value))
        .unwrap_or("unknown");
    let resource_status = object
        .get("resource_status")
        .and_then(Value::as_str)
        .filter(|value| RESOURCE_STATUSES.contains(value))
        .unwrap_or("idle");
    let resource_error = object
        .get("resource_error")
        .and_then(Value::as_str)
        .filter(|value| RESOURCE_ERRORS.contains(value))
        .unwrap_or("none");
    let origin_value = payload_field(raw, "origin", "base_url");
    let origin = if json_truthy(origin_value) {
        persisted_origin(origin_value).map_err(|_| IO)?
    } else {
        String::new()
    };
    let remember_password = object.get("remember_password") == Some(&Value::Bool(true));
    let remember_session = object.get("remember_session") != Some(&Value::Bool(false));
    let auto_grouping = object.get("auto_grouping") == Some(&Value::Bool(true));
    let auto_login_unconfirmed = object.get("auto_login_unconfirmed") == Some(&Value::Bool(true));
    let session = private_session(raw, remember_session)?;
    let label = private_text(object.get("label"), 160, true)?;
    let username = private_text(object.get("username"), 320, false)?;
    let password = if remember_password {
        private_text(object.get("password"), 4096, false)?
    } else {
        String::new()
    };
    Ok(json!({
        "id":id,
        "station_id":station_id,
        "type":account_type,
        "label":label,
        "origin":origin,
        "username":username,
        "login_status":login_status,
        "remember_password":remember_password,
        "remember_session":remember_session,
        "auto_grouping":auto_grouping,
        "password":password,
        "session":session,
        "balance":private_balance(object.get("balance"))?,
        "balance_observed_at":normalized_timestamp(object.get("balance_observed_at"), false),
        "last_updated_at":normalized_timestamp(object.get("last_updated_at"), false),
        "login_observed_at":normalized_timestamp(object.get("login_observed_at"), false),
        "session_issued_at":normalized_timestamp(object.get("session_issued_at"), true),
        "session_limit_at":normalized_timestamp(object.get("session_limit_at"), true),
        "auto_login_unconfirmed":auto_login_unconfirmed,
        "user_id":private_user_id(object.get("user_id")),
        "resource_status":resource_status,
        "resource_error":resource_error,
        "resources":safe_resources(object.get("resources"))?,
        "resource_keys":private_string_map(object.get("resource_keys"), 4096),
        "station_resource_names":private_string_map(object.get("station_resource_names"), 160),
        "station_resource_groups":private_group_map(object.get("station_resource_groups")),
        "groups":safe_groups(object.get("groups"))?,
    }))
}

fn reloaded_account(raw: &Value) -> Result<Value, Failure> {
    let mut account = private_account(raw)?;
    let usable = account["session"].as_object().is_some_and(|session| {
        session
            .get("cookie")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
            || session
                .get("access_token")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
    });
    if account["login_status"] == "signed_in" && !usable {
        account["login_status"] = "unknown".into();
        account["login_observed_at"] = "".into();
    }
    Ok(account)
}

pub(crate) fn durable_document(document: &Value) -> Value {
    let mut output = serde_json::Map::new();
    for key in [
        "version",
        "stations",
        "accounts",
        "removed_stations",
        "removed_accounts",
    ] {
        if let Some(value) = document.get(key) {
            output.insert(key.to_owned(), value.clone());
        }
    }
    let mut accounts = Vec::new();
    for account in document
        .get("accounts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let mut stored = serde_json::Map::new();
        for key in [
            "id",
            "station_id",
            "type",
            "label",
            "username",
            "login_status",
            "remember_password",
            "remember_session",
            "auto_grouping",
            "password",
            "session",
            "balance",
            "balance_observed_at",
            "last_updated_at",
            "login_observed_at",
            "session_limit_at",
            "session_issued_at",
            "auto_login_unconfirmed",
            "user_id",
            "resource_status",
            "resource_error",
            "resources",
            "resource_keys",
            "station_resource_groups",
            "groups",
        ] {
            if let Some(value) = account.get(key) {
                stored.insert(key.to_owned(), value.clone());
            }
        }
        accounts.push(Value::Object(stored));
    }
    output.insert("accounts".to_owned(), Value::Array(accounts));
    output.insert(
        "pending_credential_cleanups".to_owned(),
        document
            .get("pending_credential_cleanups")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    Value::Object(output)
}

fn normalized_removed_at(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw.trim()).ok())
        .map(|stamp| {
            stamp
                .with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn decode_removal_rows(
    raw: Option<&Value>,
    present: &std::collections::HashSet<String>,
) -> Result<(Vec<Value>, bool), Failure> {
    let Some(raw) = raw.filter(|value| !value.is_null()) else {
        return Ok((Vec::new(), false));
    };
    let rows = raw
        .as_array()
        .filter(|rows| rows.len() <= MAX_RELAY_REMOVALS)
        .ok_or(IO)?;
    let mut raw_ids = Vec::with_capacity(rows.len());
    let mut kept_ids = Vec::new();
    let mut kept = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let object = row.as_object().ok_or(IO)?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.len() <= 96 && !id.contains(['\0', '\r', '\n']))
            .ok_or(IO)?
            .to_owned();
        raw_ids.push(id.clone());
        if !seen.insert(id.clone()) || present.contains(&id) {
            continue;
        }
        kept_ids.push(id.clone());
        kept.push(json!({
            "id":id,
            "removed_at":normalized_removed_at(object.get("removed_at")),
        }));
    }
    Ok((kept, raw_ids != kept_ids))
}

fn decode_pending_cleanups(
    raw: Option<&Value>,
    account_ids: &std::collections::HashSet<String>,
) -> Result<Vec<Value>, Failure> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let rows = raw
        .as_array()
        .filter(|rows| rows.len() <= MAX_RELAY_ACCOUNTS)
        .ok_or(IO)?;
    let mut cleanups = Vec::with_capacity(rows.len());
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let object = row.as_object().ok_or(IO)?;
        let kind = object
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind != "credentials" {
            return Err(IO);
        }
        let account_id = relay_identifier(
            object.get("account_id").unwrap_or(&Value::Null),
            RelayIdentifier::Account,
        )
        .map_err(|_| IO)?;
        let label = object
            .get("label")
            .and_then(Value::as_str)
            .ok_or(IO)?
            .trim();
        if label.is_empty()
            || label.len() > 160
            || label.contains(['\0', '\r', '\n'])
            || !seen.insert((account_id.clone(), kind.to_owned()))
            || account_ids.contains(&account_id)
        {
            return Err(IO);
        }
        cleanups.push(json!({
            "account_id":account_id,
            "label":label,
            "kind":kind,
        }));
    }
    Ok(cleanups)
}

fn decode_storage(mut loaded: Value) -> Result<(Value, bool), Failure> {
    if !loaded.is_object() {
        return Err(IO);
    }
    let raw_version = loaded.get("version").cloned().unwrap_or_else(|| json!(1));
    if raw_version != 1 && raw_version != 3 {
        return Err(IO);
    }
    let had_stations = loaded.get("stations").is_some();
    let raw_stations_value = loaded.get("stations").cloned().unwrap_or_else(|| json!([]));
    let raw_accounts_value = loaded.get("accounts").cloned().unwrap_or_else(|| json!([]));
    let raw_stations = raw_stations_value
        .as_array()
        .filter(|rows| rows.len() <= MAX_RELAY_ACCOUNTS)
        .ok_or(IO)?;
    let raw_accounts = raw_accounts_value
        .as_array()
        .filter(|rows| rows.len() <= MAX_RELAY_ACCOUNTS)
        .ok_or(IO)?;
    if raw_stations.iter().any(|row| !row.is_object())
        || raw_accounts.iter().any(|row| !row.is_object())
    {
        return Err(IO);
    }
    for key in [
        "pending_credential_cleanups",
        "removed_stations",
        "removed_accounts",
    ] {
        if let Some(value) = loaded.get(key)
            && !value.is_array()
        {
            return Err(IO);
        }
    }
    if loaded
        .get("pending_credential_cleanups")
        .and_then(Value::as_array)
        .is_some_and(|rows| rows.len() > MAX_RELAY_ACCOUNTS)
    {
        return Err(IO);
    }

    let mut private_accounts = Vec::with_capacity(raw_accounts.len());
    let mut account_origin_keys = Vec::with_capacity(raw_accounts.len());
    for account in raw_accounts {
        let account = reloaded_account(account)?;
        if text(&account["origin"]).is_empty() {
            account_origin_keys.push(None);
        } else {
            let key = station_origin_key(&account["origin"]).map_err(|_| IO)?;
            account_origin_keys.push(Some(key));
        }
        private_accounts.push(account);
    }

    let mut stations: Vec<Value> = Vec::new();
    let mut station_by_id: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut station_by_origin: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut station_aliases: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for raw in raw_stations {
        let origin_value = payload_field(raw, "origin", "base_url");
        if text(origin_value).trim().is_empty() {
            return Err(IO);
        }
        let origin_value = persisted_origin(origin_value).map_err(|_| IO)?;
        let origin_key = station_origin_key(&json!(origin_value)).map_err(|_| IO)?;
        let fallback_type = account_origin_keys
            .iter()
            .enumerate()
            .find_map(|(index, key)| {
                (key.as_deref() == Some(origin_key.as_str()))
                    .then(|| text(&private_accounts[index]["type"]).to_owned())
            })
            .unwrap_or_else(|| "newapi".to_owned());
        let station_type = match raw.get("type").or_else(|| raw.get("station_type")) {
            Some(value) => text(value).to_owned(),
            None => fallback_type,
        };
        if !matches!(station_type.as_str(), "newapi" | "sub2api") {
            return Err(IO);
        }
        let station_id = relay_identifier(
            raw.get("id").unwrap_or(&Value::Null),
            RelayIdentifier::Station,
        )
        .map_err(|_| IO)?;
        let name_value = if let Some(name) = raw.get("name") {
            name
        } else if let Some(label) = raw.get("label") {
            label
        } else {
            &Value::Null
        };
        let mut name = name_value.as_str().unwrap_or_default().trim().to_owned();
        if name.is_empty() {
            name = station_display_name(&origin_value);
        }
        if name.is_empty() || name.len() > 160 || name.contains(['\0', '\r', '\n']) {
            return Err(IO);
        }
        if station_by_id.contains_key(&station_id) {
            return Err(IO);
        }
        if let Some(&existing) = station_by_origin.get(&origin_key) {
            station_aliases.insert(station_id, text(&stations[existing]["id"]).to_owned());
            continue;
        }
        let station = json!({
            "id":station_id,
            "name":name,
            "origin":origin_value,
            "type":station_type,
        });
        let position = stations.len();
        station_by_id.insert(text(&station["id"]).to_owned(), position);
        station_by_origin.insert(origin_key, position);
        stations.push(station);
    }

    let raw_station_count = raw_stations.len();
    let mut accounts = Vec::with_capacity(raw_accounts.len());
    let mut account_ids = std::collections::HashSet::new();
    let mut created_station = false;
    let mut relinked_account = false;
    for (index, (raw, private)) in raw_accounts.iter().zip(private_accounts.iter()).enumerate() {
        let account_id = text(&private["id"]).to_owned();
        if account_id.is_empty() || !account_ids.insert(account_id) {
            return Err(IO);
        }
        let raw_station_id = text(&private["station_id"]).trim();
        let mut selected = None;
        if !raw_station_id.is_empty() {
            let resolved = station_aliases
                .get(raw_station_id)
                .map(String::as_str)
                .unwrap_or(raw_station_id);
            selected = station_by_id.get(resolved).copied();
        }
        if selected.is_none() {
            let origin_key = account_origin_keys[index].as_ref().ok_or(IO)?;
            selected = station_by_origin.get(origin_key).copied();
        }
        if selected.is_none() {
            if stations.len() >= MAX_RELAY_ACCOUNTS {
                return Err(IO);
            }
            let origin_value = text(&private["origin"]).to_owned();
            if origin_value.is_empty() {
                return Err(IO);
            }
            let origin_key = station_origin_key(&json!(origin_value)).map_err(|_| IO)?;
            let account_type = text(&private["type"]).to_owned();
            if !matches!(account_type.as_str(), "newapi" | "sub2api") {
                return Err(IO);
            }
            let name_value = payload_field(raw, "station_name", "label");
            let mut name = text(name_value).trim().to_owned();
            if name.is_empty() {
                name = station_display_name(&origin_value);
            }
            if name.is_empty() || name.len() > 160 || name.contains(['\0', '\r', '\n']) {
                return Err(IO);
            }
            let station_id = loop {
                let candidate = format!("station-{}", uuid::Uuid::new_v4().simple());
                if !station_by_id.contains_key(&candidate) {
                    break candidate;
                }
            };
            let station = json!({
                "id":station_id,
                "name":name,
                "origin":origin_value,
                "type":account_type,
            });
            let position = stations.len();
            station_by_id.insert(text(&station["id"]).to_owned(), position);
            station_by_origin.insert(origin_key, position);
            stations.push(station);
            selected = Some(position);
            created_station = true;
        }

        let station = &stations[selected.unwrap()];
        let selected_id = text(&station["id"]).to_owned();
        if raw_station_id != selected_id {
            relinked_account = true;
        }
        if raw.get("origin").is_some() || raw.get("base_url").is_some() {
            relinked_account = true;
        }
        let mut account = private.clone();
        account["station_id"] = json!(selected_id);
        if let Some(object) = account.as_object_mut() {
            object.remove("origin");
            object.remove("base_url");
        }
        let label = text(&account["label"]).trim().to_owned();
        let repaired = account_label_for_station(&json!(label), station);
        if repaired != label {
            relinked_account = true;
        }
        account["label"] = json!(repaired);
        accounts.push(account);
    }

    let pending_cleanups =
        decode_pending_cleanups(loaded.get("pending_credential_cleanups"), &account_ids)?;
    let present_stations: std::collections::HashSet<String> = station_by_id.into_keys().collect();
    let present_accounts = account_ids;
    let (removed_stations, changed_stations) =
        decode_removal_rows(loaded.get("removed_stations"), &present_stations)?;
    let (removed_accounts, changed_accounts) =
        decode_removal_rows(loaded.get("removed_accounts"), &present_accounts)?;

    let migrated = raw_version != 3
        || !had_stations
        || created_station
        || relinked_account
        || raw_accounts.iter().any(|account| {
            account
                .get("station_id")
                .and_then(Value::as_str)
                .is_none_or(|station_id| station_id.is_empty())
        })
        || stations.len() != raw_station_count
        || raw_accounts
            .iter()
            .any(|account| account.get("origin").is_some() || account.get("base_url").is_some())
        || changed_stations
        || changed_accounts;
    let output = loaded
        .as_object_mut()
        .map(|object| {
            object.insert("version".to_owned(), json!(3));
            object.insert("stations".to_owned(), Value::Array(stations));
            object.insert("accounts".to_owned(), Value::Array(accounts));
            object.insert(
                "pending_credential_cleanups".to_owned(),
                Value::Array(pending_cleanups),
            );
            object.insert(
                "removed_stations".to_owned(),
                Value::Array(removed_stations),
            );
            object.insert(
                "removed_accounts".to_owned(),
                Value::Array(removed_accounts),
            );
        })
        .map(|_| loaded)
        .ok_or(IO)?;
    Ok((output, migrated))
}

fn migrate_storage(path: &Path) -> Result<(), Failure> {
    let Some(raw) = read(path)? else {
        return Ok(());
    };
    let loaded: Value = serde_json::from_str(&raw).map_err(|_| IO)?;
    let (document, migrated) = decode_storage(loaded)?;
    if migrated {
        let document = durable_document(&document);
        save(
            &data_path(path, "relay-accounts.json"),
            &serde_json::to_string_pretty(&document).map_err(|_| IO)?,
        )
        .map_err(|_| IO)?;
    }
    Ok(())
}

fn site_key(value: &str) -> Option<(String, String, Option<u16>)> {
    let raw = value.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(raw)
        .or_else(|_| reqwest::Url::parse(&format!("https://{}", raw.trim_start_matches('/'))))
        .ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }
    let mut host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if let Some(stripped) = host.strip_prefix("www.")
        && !stripped.is_empty()
    {
        host = stripped.to_owned();
    }
    Some((scheme, host, parsed.port()))
}
fn browser_account(
    config: &Path,
    account_id: &str,
    kind: &str,
    stated_origin: &str,
) -> Option<Value> {
    let raw = read(config).ok()?;
    let doc = parse(raw.as_deref()).ok()?;
    let expected = origin(&json!(stated_origin)).ok()?;
    let account = rows(&doc, "accounts")
        .iter()
        .find(|account| account["id"] == account_id && account["type"] == kind)?;
    // Provider matching can fold www aliases. Passwords and cookies must stay on the exact station.
    rows(&doc, "stations").iter().find(|station| {
        station["id"] == account["station_id"]
            && station["type"] == kind
            && origin(&station["origin"]).ok().as_ref() == Some(&expected)
    })?;
    Some(account.clone())
}
#[cfg(test)]
pub(crate) fn browser_account_matches(
    config: &Path,
    account_id: &str,
    kind: &str,
    stated_origin: &str,
) -> bool {
    browser_account(config, account_id, kind, stated_origin).is_some()
}
fn rows<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key].as_array().unwrap()
}
fn list<'a>(v: &'a mut Value, key: &str) -> &'a mut Vec<Value> {
    v[key].as_array_mut().unwrap()
}

type RelayBindings = std::collections::HashMap<(String, String, String), usize>;

fn slot_multiplier(relay: &Value, slots: &Value, key: &Value) -> Option<f64> {
    let id = key.as_str().filter(|id| !id.is_empty())?;
    let slot = slots.as_array()?.iter().find(|slot| slot["id"] == id)?;
    let source = &slot["source"];
    if source["kind"] != "relay" {
        return None;
    }
    let account = relay["accounts"].as_array()?.iter().find(|account| {
        account["id"] == source["account_id"] && account["station_id"] == source["station_id"]
    })?;
    let resource = account["resources"]
        .as_array()?
        .iter()
        .find(|resource| resource["id"] == source["resource_id"])?;
    let group = account["groups"]
        .as_array()?
        .iter()
        .find(|group| group["id"] == resource["group_id"])?;
    private_group_multiplier(group.get("multiplier"))
}

fn project_route_orders(relay: &Value, providers: &mut [Value]) {
    for provider in providers {
        let rates = provider["key_states"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|slot| {
                let id = slot["id"].as_str()?;
                slot_multiplier(relay, &provider["key_states"], &json!(id))
                    .map(|rate| (id.to_owned(), rate))
            })
            .collect::<std::collections::HashMap<_, _>>();
        let Some(models) = provider["models"].as_array_mut() else {
            continue;
        };
        for model in models {
            if model["order_mode"] == "relay_multiplier"
                && let Some(rate) = rates.get(text(&model["provider_key_id"]))
            {
                model["order"] = (*rate).into();
                model["effective_order"] = (*rate).into();
            }
        }
    }
}

#[cfg(test)]
mod route_order_projection_tests {
    use super::*;

    #[test]
    fn followed_routes_project_the_current_bound_multiplier_into_order() {
        let relay = json!({
            "accounts":[{
                "id":"account-a",
                "station_id":"station-a",
                "resources":[{"id":"resource-a","group_id":"group-a"}],
                "groups":[{"id":"group-a","multiplier":0.05}]
            }]
        });
        let mut providers = vec![json!({
            "key_states":[{
                "id":"slot-a",
                "source":{
                    "kind":"relay",
                    "station_id":"station-a",
                    "account_id":"account-a",
                    "resource_id":"resource-a"
                }
            }],
            "models":[
                {"id":"following","provider_key_id":"slot-a","order_mode":"relay_multiplier","order":0,"effective_order":0},
                {"id":"manual","provider_key_id":"slot-a","order_mode":"manual","order":0,"effective_order":0}
            ]
        })];

        project_route_orders(&relay, &mut providers);

        assert_eq!(providers[0]["models"][0]["order"], 0.05);
        assert_eq!(providers[0]["models"][0]["effective_order"], 0.05);
        assert_eq!(providers[0]["models"][1]["order"], 0);
    }
}

fn relay_binding_counts(config: Option<&Value>) -> RelayBindings {
    let mut bindings = RelayBindings::new();
    let Some(config) = config else {
        return bindings;
    };
    let models = config["model_list"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    for (provider_name, provider) in config["providers"].as_object().into_iter().flatten() {
        for slot in provider["x-young-router-relay-keys"]["slots"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if slot["source"]["kind"] != "relay" {
                continue;
            }
            let station_id = text(&slot["source"]["station_id"]).to_owned();
            let account_id = text(&slot["source"]["account_id"]).to_owned();
            let resource_id = text(&slot["source"]["resource_id"]).to_owned();
            if station_id.is_empty() || account_id.is_empty() || resource_id.is_empty() {
                continue;
            }
            let count = models
                .iter()
                .filter(|model| {
                    let info = &model["model_info"];
                    if text(&info["provider"]) != provider_name {
                        return false;
                    }
                    if let Some(id) = slot["id"].as_str().filter(|id| !id.is_empty()) {
                        info["x-young-router-provider-key-id"] == id
                    } else {
                        info["api_key_name"] == slot["api_key_name"]
                    }
                })
                .count();
            *bindings
                .entry((station_id, account_id, resource_id))
                .or_default() += count;
        }
    }
    bindings
}

fn payload_field<'a>(payload: &'a Value, primary: &str, fallback: &str) -> &'a Value {
    payload
        .get(primary)
        .or_else(|| payload.get(fallback))
        .unwrap_or(&Value::Null)
}

#[derive(Clone, Copy)]
enum RelayIdentifier {
    Account,
    Station,
    Resource,
}

impl RelayIdentifier {
    fn invalid(self) -> &'static str {
        match self {
            Self::Account => "Relay account is invalid",
            Self::Station => "Relay station is invalid",
            Self::Resource => "Relay API resource is invalid",
        }
    }
}

fn relay_identifier(value: &Value, kind: RelayIdentifier) -> Result<String, Failure> {
    let raw = value.as_str().unwrap_or_default().trim();
    let (limit, colon) = match kind {
        RelayIdentifier::Account | RelayIdentifier::Station => (96, false),
        RelayIdentifier::Resource => (128, true),
    };
    let valid = !raw.is_empty()
        && raw.len() <= limit
        && raw
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && raw.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'_' | b'-')
                || colon && byte == b':'
        });
    if valid {
        Ok(raw.to_owned())
    } else {
        Err(("domain_error", kind.invalid()))
    }
}

fn relay_account<'a>(document: &'a Value, account_id: &str) -> Result<&'a Value, Failure> {
    rows(document, "accounts")
        .iter()
        .find(|account| text(&account["id"]) == account_id)
        .ok_or(("domain_error", "Relay account is unavailable"))
}

fn relay_selected_resource<'a>(
    account: &'a Value,
    resource_id: &str,
) -> Result<&'a Value, Failure> {
    let resources = account
        .get("resources")
        .and_then(Value::as_array)
        .ok_or(("domain_error", "Relay API resources are unavailable"))?;
    resources
        .iter()
        .filter(|resource| resource.is_object())
        .find(|resource| text(&resource["id"]) == resource_id)
        .ok_or((
            "domain_error",
            "The selected relay API resource is unavailable",
        ))
}

fn removal_preview(
    document: &Value,
    action: &str,
    payload: &Value,
    configs: &[&Value],
) -> Result<Option<Value>, Failure> {
    let kind = match action {
        "station_remove_preview" | "relay_station_remove_preview" => "station",
        "account_remove_preview" | "relay_account_remove_preview" => "account",
        "api_key_delete_preview" | "relay_api_key_delete_preview" => "api_key",
        _ => return Ok(None),
    };
    let bindings = relay_binding_counts(configs.last().copied());
    if kind == "api_key" {
        let account_id = relay_identifier(
            payload_field(payload, "account_id", "id"),
            RelayIdentifier::Account,
        )?;
        let account = relay_account(document, &account_id)?;
        let resource_id = relay_identifier(
            payload_field(payload, "resource_id", "key_id"),
            RelayIdentifier::Resource,
        )?;
        let resource = relay_selected_resource(account, &resource_id)?;
        let station_id = text(&account["station_id"]).to_owned();
        let linked = bindings
            .get(&(
                station_id.clone(),
                account_id.clone(),
                text(&resource["id"]).to_owned(),
            ))
            .copied()
            .unwrap_or(0);
        return Ok(Some(json!({
            "kind":"api_key_delete_preview",
            "account_id":account_id,
            "station_id":station_id,
            "resource_id":resource_id,
            "linked_model_count":linked,
            "dependency_policies":["delete_models","rebind","detach_disabled","detach"],
        })));
    }

    let (station_id, accounts): (String, Vec<&Value>) = if kind == "station" {
        let station_id = relay_identifier(
            payload_field(payload, "id", "station_id"),
            RelayIdentifier::Station,
        )?;
        let station = rows(document, "stations")
            .iter()
            .find(|station| text(&station["id"]) == station_id)
            .ok_or(("domain_error", "Relay station is unavailable"))?;
        let station_id = text(&station["id"]).to_owned();
        let accounts = rows(document, "accounts")
            .iter()
            .filter(|account| text(&account["station_id"]) == station_id)
            .collect();
        (station_id, accounts)
    } else {
        let account_id = relay_identifier(
            payload_field(payload, "id", "account_id"),
            RelayIdentifier::Account,
        )?;
        let account = relay_account(document, &account_id)?;
        (text(&account["station_id"]).to_owned(), vec![account])
    };

    let mut resources = Vec::new();
    let mut linked_model_count = 0usize;
    for account in &accounts {
        let account_id = text(&account["id"]).to_owned();
        for resource in account["resources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|resource| resource.is_object())
        {
            let resource_id = text(&resource["id"]).to_owned();
            let linked = bindings
                .get(&(station_id.clone(), account_id.clone(), resource_id.clone()))
                .copied()
                .unwrap_or(0);
            linked_model_count += linked;
            resources.push(json!({
                "station_id":station_id.clone(),
                "account_id":account_id.clone(),
                "resource_id":resource_id,
                "linked_model_count":linked,
            }));
        }
    }
    let mut result = json!({
        "kind":format!("{kind}_remove_preview"),
        "account_count":accounts.len(),
        "resource_count":resources.len(),
        "linked_model_count":linked_model_count,
        "dependency_policies":["delete_models","detach","rebind"],
        "resources":resources,
    });
    if kind == "account" {
        result["account_id"] = accounts[0]["id"].clone();
    }
    result["station_id"] = station_id.into();
    Ok(Some(result))
}

fn detach_api_key(
    document: &Value,
    operations: &mut Vec<Value>,
    payload: &Value,
) -> Result<Value, Failure> {
    let account_id = relay_identifier(
        payload_field(payload, "account_id", "id"),
        RelayIdentifier::Account,
    )?;
    let account = relay_account(document, &account_id)?;
    if account["auto_grouping"] == true {
        return Err((
            "domain_error",
            "Relay API keys are managed by automatic grouping",
        ));
    }
    let resource_id = relay_identifier(
        payload_field(payload, "resource_id", "key_id"),
        RelayIdentifier::Resource,
    )?;
    relay_selected_resource(account, &resource_id)?;
    let pending = operations.iter().position(|operation| {
        text(&operation["account_id"]) == account_id
            && (text(&operation["resource_id"]) == resource_id
                || text(&operation["remote_resource_id"]) == resource_id)
            && text(&operation["kind"]) == "api_key_delete"
            && text(&operation["state"]) != "completed"
    });
    if let Some(index) = pending {
        if text(&operations[index]["state"]) != "staged" {
            return Err((
                "domain_error",
                "The remote relay API key deletion has already started",
            ));
        }
        operations.remove(index);
    }
    let station_id = text(&account["station_id"]).to_owned();
    Ok(json!({
        "kind":"api_key_detach",
        "account_id":account_id.clone(),
        "station_id":station_id.clone(),
        "resource_id":resource_id,
        "dependency_policy":"detach",
        "resources":[{
            "station_id":station_id,
            "account_id":account_id,
            "resource_id":resource_id,
        }],
    }))
}
fn tombstone(v: &mut Value, key: &str, id: &Value) {
    let a = list(v, key);
    if !a.iter().any(|r| r["id"] == *id) {
        a.push(json!({"id":id,"removed_at":chrono::Utc::now().to_rfc3339()}));
        if a.len() > 128 {
            a.remove(0);
        }
    }
}
fn same_station_origin(left: &str, right: &str) -> bool {
    match (
        station_origin_key(&json!(left)),
        station_origin_key(&json!(right)),
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => !left.is_empty() && left == right,
    }
}
fn station_display_name(origin: &str) -> String {
    reqwest::Url::parse(origin)
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|host| host.trim_end_matches('.').to_owned())
        })
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| origin.to_owned())
}
fn label_is_station_origin(label: &str, origin: &str) -> bool {
    let label = label.trim();
    let origin = origin.trim();
    if label.is_empty() || origin.is_empty() {
        return false;
    }
    let candidate = if label.contains("://") {
        label.to_owned()
    } else {
        format!("https://{}", label.trim_start_matches('/'))
    };
    let Ok(parsed) = reqwest::Url::parse(&candidate) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.path().trim_matches('/').is_empty()
    {
        return false;
    }
    same_station_origin(&candidate, origin)
}
fn account_label_for_station(label: &Value, station: &Value) -> String {
    let value = text(label).to_owned();
    let origin = text(&station["origin"]);
    if !label_is_station_origin(&value, origin) {
        return value;
    }
    let station_name = text(&station["name"]);
    if !station_name.is_empty() && !label_is_station_origin(station_name, origin) {
        return station_name.to_owned();
    }
    station_display_name(origin)
}

fn resource_name(value: Option<&Value>, fallback: &str) -> Result<String, Failure> {
    let mut name = value
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() {
        name = fallback.to_owned();
    }
    if name.len() > 160 || name.contains(['\0', '\r', '\n']) {
        return Err(IO);
    }
    Ok(name)
}

fn resource_group_id(value: Option<&Value>) -> Result<String, Failure> {
    let group_id = match value {
        Some(Value::Bool(_)) => String::new(),
        Some(Value::String(value)) => value.trim().to_owned(),
        Some(Value::Number(value)) if value.is_i64() || value.is_u64() => value.to_string(),
        _ => String::new(),
    };
    if group_id.len() > 160 || group_id.contains(['\0', '\r', '\n']) {
        return Err(IO);
    }
    Ok(group_id)
}

fn resource_api_base(value: Option<&Value>) -> Result<String, Failure> {
    let Some(value) = value.filter(|value| json_truthy(value)) else {
        return Ok(String::new());
    };
    let raw = value.as_str().ok_or(IO)?.trim();
    if raw.is_empty() || raw.len() > 2048 || raw.contains(['\0', '\r', '\n']) {
        return Err(IO);
    }
    let candidate = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{}", raw.trim_start_matches('/'))
    };
    let path = candidate
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let had_v1 = path.trim_end_matches('/').ends_with("/v1");
    let origin = persisted_origin(&json!(raw)).map_err(|_| IO)?;
    Ok(if had_v1 {
        format!("{origin}/v1")
    } else {
        origin
    })
}

fn resource_models(value: Option<&Value>) -> Vec<String> {
    let mut current = value.unwrap_or(&Value::Null);
    for _ in 0..3 {
        let Some(object) = current.as_object() else {
            break;
        };
        let Some(data) = object.get("data") else {
            break;
        };
        current = data;
    }
    if let Some(object) = current.as_object() {
        current = if let Some(models) = object.get("models") {
            models
        } else if let Some(items) = object.get("items") {
            items
        } else {
            return Vec::new();
        };
    }
    let Some(candidates) = current.as_array() else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    for candidate in candidates {
        let value = match candidate {
            Value::Object(object) => {
                if let Some(value) = object.get("id") {
                    Some(value)
                } else if let Some(value) = object.get("name") {
                    Some(value)
                } else {
                    object.get("model")
                }
            }
            value => Some(value),
        };
        let Some(value) = value.and_then(Value::as_str) else {
            continue;
        };
        let model = value.trim();
        if model.is_empty()
            || model.len() > 256
            || model.chars().any(|character| (character as u32) < 32)
            || !seen.insert(model.to_owned())
        {
            continue;
        }
        models.push(model.to_owned());
        if models.len() >= 512 {
            break;
        }
    }
    models
}

fn normalized_resource_timestamp(value: Option<&Value>) -> String {
    let Some(raw) = value.and_then(Value::as_str).map(str::trim) else {
        return String::new();
    };
    if raw.is_empty() {
        return String::new();
    }
    let normalized = raw.replace(' ', "T");
    chrono::DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|stamp| {
            stamp
                .with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
        .unwrap_or_default()
}

fn safe_resource(raw: &Value) -> Result<Value, Failure> {
    let object = raw.as_object().ok_or(IO)?;
    let id = relay_identifier(
        object.get("id").unwrap_or(&Value::Null),
        RelayIdentifier::Resource,
    )
    .map_err(|_| IO)?;
    let fallback = format!("API {}", id.rsplit('-').next().unwrap_or_default());
    let name_value = if let Some(value) = object.get("name") {
        Some(value)
    } else if let Some(value) = object.get("api_name") {
        Some(value)
    } else {
        object.get("key_name")
    };
    let name = resource_name(name_value, &fallback)?;
    let api_base = resource_api_base(object.get("api_base"))?;
    let models = resource_models(object.get("models"));
    let mut hint = "";
    for field in ["key_hint", "key_name"] {
        if let Some(candidate) = object.get(field).and_then(Value::as_str) {
            let candidate = candidate.trim();
            if !candidate.is_empty() {
                hint = candidate;
                break;
            }
        }
    }
    if hint.len() > 160 || hint.contains(['\0', '\r', '\n']) {
        hint = "";
    }
    let group_id = resource_group_id(object.get("group_id"))?;
    let group_name = if group_id.is_empty() {
        String::new()
    } else {
        resource_name(object.get("group_name"), &group_id)?
    };
    let models_group_id = resource_group_id(object.get("models_group_id"))?;
    Ok(json!({
        "id":id,
        "name":name,
        "api_name":name,
        "api_base":api_base,
        "key_hint":hint,
        "enabled":object.get("enabled") != Some(&Value::Bool(false)),
        "models":models,
        "models_observed_at":normalized_resource_timestamp(object.get("models_observed_at")),
        "models_group_id":models_group_id,
        "group_id":group_id,
        "group_name":group_name,
    }))
}

pub(crate) fn safe_resources(value: Option<&Value>) -> Result<Vec<Value>, Failure> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let rows = value
        .as_array()
        .filter(|rows| rows.len() <= 256)
        .ok_or(IO)?;
    let mut resources = Vec::with_capacity(rows.len());
    let mut ids = std::collections::HashSet::new();
    for row in rows {
        let resource = safe_resource(row)?;
        let id = text(&resource["id"]).to_owned();
        if !ids.insert(id) {
            return Err(IO);
        }
        resources.push(resource);
    }
    Ok(resources)
}

fn invalidate_account_session(account: &mut Value) {
    account["login_status"] = "signed_out".into();
    account["password"] = "".into();
    account["session"] = json!({});
    account["session_issued_at"] = "".into();
    account["session_limit_at"] = "".into();
    account["auto_login_unconfirmed"] = false.into();
    account["user_id"] = "".into();
    account["balance"] = Value::Null;
    account["balance_observed_at"] = "".into();
    account["last_updated_at"] = "".into();
    account["resource_status"] = "idle".into();
    account["resource_error"] = "none".into();
    account["resources"] = json!([]);
    account["groups"] = json!([]);
}
fn account_station_index(v: &Value, account: &Value) -> Option<usize> {
    rows(v, "stations")
        .iter()
        .position(|station| station["id"] == account["station_id"])
}
fn move_account_to_station(v: &mut Value, account_index: usize, station_index: usize) {
    let account = list(v, "accounts")[account_index].clone();
    let destination = rows(v, "stations")[station_index].clone();
    let old_station_id = account["station_id"].clone();
    let old_origin = account_station_index(v, &account)
        .map(|index| text(&rows(v, "stations")[index]["origin"]).to_owned())
        .unwrap_or_else(|| text(&account["origin"]).to_owned());
    let new_origin = text(&destination["origin"]).to_owned();
    let origin_changed = !same_station_origin(&old_origin, &new_origin);
    let mut account = account;
    account["station_id"] = destination["id"].clone();
    if let Some(object) = account.as_object_mut() {
        object.remove("origin");
    }
    if origin_changed {
        invalidate_account_session(&mut account);
    }
    account["label"] = account_label_for_station(&account["label"], &destination).into();
    list(v, "accounts")[account_index] = account;
    let station_id = destination["id"].clone();
    if old_station_id != station_id
        && !rows(v, "accounts")
            .iter()
            .any(|account| account["station_id"] == old_station_id)
    {
        list(v, "stations").retain(|station| station["id"] != old_station_id);
        tombstone(v, "removed_stations", &old_station_id);
    }
}
fn update_station(v: &mut Value, p: &Value, sid: &Value) -> Result<Value, Failure> {
    let station_index = rows(v, "stations")
        .iter()
        .position(|station| station["id"] == *sid)
        .ok_or(BAD)?;
    let current = rows(v, "stations")[station_index].clone();
    let old_origin = text(&current["origin"]).to_owned();
    let new_origin = persisted_origin(
        p.get("origin")
            .or_else(|| p.get("base_url"))
            .unwrap_or(&current["origin"]),
    )?;
    let fallback_name = if text(&current["name"]).is_empty() {
        station_display_name(&old_origin)
    } else {
        text(&current["name"]).to_owned()
    };
    let name = match p
        .get("name")
        .or_else(|| p.get("station_name"))
        .or_else(|| p.get("display_name"))
        .or_else(|| p.get("label"))
    {
        Some(value) if !text(value).is_empty() => field(value)?.to_owned(),
        _ => fallback_name,
    };
    let station_type = match p
        .get("type")
        .or_else(|| p.get("station_type"))
        .or_else(|| p.get("account_type"))
        .unwrap_or(&current["type"])
        .as_str()
    {
        Some(value @ ("newapi" | "sub2api")) => value.to_owned(),
        _ => return Err(BAD),
    };
    let duplicate = rows(v, "stations")
        .iter()
        .enumerate()
        .find(|(index, station)| {
            *index != station_index && same_station_origin(&text(&station["origin"]), &new_origin)
        })
        .map(|(index, _)| index);
    if let Some(target_index) = duplicate {
        let source_id = current["id"].clone();
        let target_id = rows(v, "stations")[target_index]["id"].clone();
        let target_origin = text(&rows(v, "stations")[target_index]["origin"]).to_owned();
        let mut target = rows(v, "stations")[target_index].clone();
        target["name"] = name.into();
        target["type"] = station_type.clone().into();
        list(v, "stations")[target_index] = target.clone();
        list(v, "stations").retain(|station| station["id"] != source_id);
        for account in list(v, "accounts") {
            let from_source = account["station_id"] == source_id;
            let from_target = account["station_id"] == target_id;
            if !from_source && !from_target {
                continue;
            }
            let old_site = if from_source {
                old_origin.as_str()
            } else {
                target_origin.as_str()
            };
            let invalidate = !same_station_origin(old_site, &target_origin)
                || text(&account["type"]) != station_type;
            account["station_id"] = target_id.clone();
            account["type"] = station_type.clone().into();
            if let Some(object) = account.as_object_mut() {
                object.remove("origin");
            }
            if invalidate {
                invalidate_account_session(account);
            }
            account["label"] = account_label_for_station(&account["label"], &target).into();
        }
        tombstone(v, "removed_stations", &source_id);
        return Ok(json!({"kind":"station_update","station_id":source_id}));
    }
    let mut station = current;
    station["name"] = name.into();
    station["origin"] = new_origin.clone().into();
    station["type"] = station_type.clone().into();
    list(v, "stations")[station_index] = station.clone();
    for account in list(v, "accounts") {
        if account["station_id"] != station["id"] {
            continue;
        }
        let invalidate = !same_station_origin(&old_origin, &new_origin)
            || text(&account["type"]) != station_type;
        account["type"] = station_type.clone().into();
        if let Some(object) = account.as_object_mut() {
            object.remove("origin");
        }
        if invalidate {
            invalidate_account_session(account);
        }
        account["label"] = account_label_for_station(&account["label"], &station).into();
    }
    Ok(json!({"kind":"station_update","station_id":station["id"]}))
}
fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
    }
}

pub(crate) fn normalized_dependency_policy(
    value: &Value,
    default: &str,
) -> Result<String, Failure> {
    let normalized = if json_truthy(value) {
        match value {
            Value::String(value) => value.trim().to_ascii_lowercase().replace('-', "_"),
            _ => return Err(("domain_error", "Relay dependency policy is invalid")),
        }
    } else {
        default.to_owned()
    };
    if matches!(
        normalized.as_str(),
        "delete_models" | "detach" | "detach_disabled" | "rebind"
    ) {
        Ok(normalized)
    } else {
        Err(("domain_error", "Relay dependency policy is invalid"))
    }
}

pub(crate) fn payload_dependency_policy(payload: &Value, default: &str) -> Result<String, Failure> {
    let value = if let Some(value) = payload.get("dependency_policy") {
        value
    } else if let Some(value) = payload.get("policy") {
        value
    } else {
        &Value::Null
    };
    normalized_dependency_policy(value, default)
}

fn dispatch_applies_dependency_policy(action: &str) -> bool {
    matches!(
        action,
        "station_remove"
            | "relay_station_remove"
            | "remove_station"
            | "station_delete"
            | "delete"
            | "account_delete"
            | "account_remove"
            | "relay_delete"
            | "relay_account_remove"
            | "remove_account"
            | "api_key_delete"
            | "relay_api_key_delete"
            | "account_api_key_delete"
            | "api_key_detach"
            | "relay_api_key_detach"
            | "account_api_key_detach"
            | "api_key_set_auto_grouping"
            | "relay_api_key_set_auto_grouping"
            | "account_api_key_set_auto_grouping"
            | "account_set_auto_grouping"
            | "relay_account_set_auto_grouping"
            | "api_key_auto_group_align"
            | "relay_api_key_auto_group_align"
            | "account_auto_group_align"
            | "relay_account_auto_group_align"
            | "station_update"
            | "relay_station_update"
            | "update_station"
    )
}

fn resolve_account_station(v: &mut Value, p: &Value, account_type: &str) -> Result<usize, Failure> {
    let nested = p.get("station").filter(|value| value.is_object());
    let station_id = p
        .get("station_id")
        .or_else(|| nested.and_then(|station| station.get("id")));
    let selected = match station_id {
        None | Some(Value::Null) | Some(Value::Bool(false)) => None,
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => None,
        Some(Value::String(value)) if value.is_empty() => None,
        Some(Value::String(value)) => {
            let value = value.trim();
            if value.is_empty() {
                return Err(BAD);
            }
            Some(value.to_owned())
        }
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::Bool(true)) => Some("True".to_owned()),
        Some(Value::Array(values)) if values.is_empty() => None,
        Some(Value::Object(values)) if values.is_empty() => None,
        Some(Value::Array(_) | Value::Object(_)) => return Err(BAD),
    };
    if let Some(station_id) = selected {
        let index = rows(v, "stations")
            .iter()
            .position(|station| text(&station["id"]) == station_id)
            .ok_or(BAD)?;
        let station_origin = text(&rows(v, "stations")[index]["origin"]).to_owned();
        let account_origin_value = p
            .get("origin")
            .cloned()
            .unwrap_or_else(|| json!(station_origin));
        let account_origin = persisted_origin(&account_origin_value)?;
        if !same_station_origin(&account_origin, &station_origin) {
            return Err(BAD);
        }
        return Ok(index);
    }
    let station_origin_value = p
        .get("station_origin")
        .or_else(|| nested.and_then(|station| station.get("origin")))
        .or_else(|| nested.and_then(|station| station.get("base_url")))
        .or_else(|| p.get("base_url"));
    let account_origin = persisted_origin(p.get("origin").or(station_origin_value).ok_or(BAD)?)?;
    let candidate_origin = match station_origin_value.filter(|value| json_truthy(value)) {
        Some(value) => {
            let candidate = persisted_origin(value)?;
            if !same_station_origin(&candidate, &account_origin) {
                return Err(BAD);
            }
            candidate
        }
        None => account_origin,
    };
    if let Some(index) = rows(v, "stations")
        .iter()
        .position(|station| same_station_origin(&text(&station["origin"]), &candidate_origin))
    {
        return Ok(index);
    }
    let station_type = match p
        .get("station_type")
        .or_else(|| nested.and_then(|station| station.get("type")))
    {
        None => account_type.to_owned(),
        Some(value) => match value.as_str() {
            Some(value @ ("newapi" | "sub2api")) => value.to_owned(),
            _ => return Err(BAD),
        },
    };
    let station_name_value = p
        .get("station_name")
        .or_else(|| nested.and_then(|station| station.get("name")))
        .or_else(|| p.get("name"));
    let mut station_name = text(station_name_value.unwrap_or(&Value::Null)).to_owned();
    if station_name.is_empty() {
        station_name = if station_name_value.is_some_and(json_truthy) {
            station_display_name(&candidate_origin)
        } else {
            p.get("label")
                .map(text)
                .filter(|label| !label.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| station_display_name(&candidate_origin))
        };
    }
    let name_value = json!(station_name);
    let station_name = field(&name_value)?;
    if rows(v, "stations").len() >= 64 {
        return Err(BAD);
    }
    list(v, "stations").push(json!({
        "id":id(),
        "name":station_name,
        "origin":candidate_origin,
        "type":station_type
    }));
    Ok(rows(v, "stations").len() - 1)
}
fn edit(v: &mut Value, a: &Value) -> Result<Value, Failure> {
    let p = &a["payload"];
    let kind = normalize_action(&a["type"]);
    let aid = p.get("account_id").unwrap_or(&p["id"]);
    let mut result = json!({"kind":kind});
    if v["version"] != 3 {
        return Err(("invalid_config", "This relay document requires migration"));
    }
    match kind.as_str() {
        "station_add" | "relay_station_add" | "add_station" => {
            let new_origin =
                persisted_origin(p.get("origin").or_else(|| p.get("base_url")).ok_or(BAD)?)?;
            let requested_name = p
                .get("name")
                .or_else(|| p.get("station_name"))
                .or_else(|| p.get("label"));
            let name = match requested_name.filter(|value| !text(value).is_empty()) {
                Some(value) => field(value)?.to_owned(),
                None => station_display_name(&new_origin),
            };
            let station_type = match p
                .get("type")
                .or_else(|| p.get("station_type"))
                .map(Value::as_str)
            {
                None | Some(Some("newapi")) => "newapi",
                Some(Some("sub2api")) => "sub2api",
                _ => return Err(BAD),
            };
            if rows(v, "stations").len() >= 64
                || rows(v, "stations")
                    .iter()
                    .any(|station| same_station_origin(&text(&station["origin"]), &new_origin))
            {
                return Err(BAD);
            }
            let station = json!({"id":id(),"name":name,"origin":new_origin,"type":station_type});
            result["kind"] = "station_add".into();
            result["station_id"] = station["id"].clone();
            list(v, "stations").push(station);
        }
        "station_update" | "relay_station_update" | "update_station" => {
            let station_id = p.get("id").or_else(|| p.get("station_id")).ok_or(BAD)?;
            result = update_station(v, p, station_id)?;
        }
        "add" | "account_add" | "relay_add" => {
            result["kind"] = "account_add".into();
            if rows(v, "accounts").len() >= 64 {
                return Err(BAD);
            }
            let account_type = match p.get("type").and_then(Value::as_str) {
                Some(value @ ("newapi" | "sub2api")) => value.to_owned(),
                _ => return Err(BAD),
            };
            let station_index = resolve_account_station(v, p, &account_type)?;
            let station = rows(v, "stations")[station_index].clone();
            let label = p
                .get("label")
                .or_else(|| p.get("username"))
                .unwrap_or(&station["name"]);
            let label = account_label_for_station(label, &station);
            let label_value = json!(label);
            let label = field(&label_value)?.to_owned();
            let username = text(&p["username"]);
            if username.len() > 320 || username.contains(char::is_control) {
                return Err(BAD);
            }
            let mut account = fresh(&station, &id().into(), &label.into(), &username.into());
            account["type"] = account_type.into();
            account["remember_password"] = p
                .get("remember_password")
                .is_some_and(|value| value == true)
                .into();
            result["account_id"] = account["id"].clone();
            result["station_id"] = station["id"].clone();
            list(v, "accounts").push(account)
        }
        "update" | "account_update" | "relay_update" => {
            result["kind"] = "account_update".into();
            let account_index = rows(v, "accounts")
                .iter()
                .position(|account| account["id"] == *aid)
                .ok_or(BAD)?;
            let target = if p.get("station_id").is_some() {
                let station_id = p.get("station_id").ok_or(BAD)?;
                Some(
                    rows(v, "stations")
                        .iter()
                        .position(|station| station["id"] == *station_id)
                        .ok_or(BAD)?,
                )
            } else if p.get("origin").is_some() || p.get("base_url").is_some() {
                let requested =
                    persisted_origin(p.get("origin").or_else(|| p.get("base_url")).ok_or(BAD)?)?;
                let existing = rows(v, "stations")
                    .iter()
                    .position(|station| same_station_origin(&text(&station["origin"]), &requested));
                if let Some(index) = existing {
                    Some(index)
                } else {
                    if rows(v, "stations").len() >= 64 {
                        return Err(BAD);
                    }
                    let account = rows(v, "accounts")[account_index].clone();
                    let station_name = account_station_index(v, &account)
                        .map(|index| text(&rows(v, "stations")[index]["name"]).to_owned())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| text(&account["label"]).to_owned());
                    let candidate = json!(station_name);
                    let station_name = field(&candidate)?.to_owned();
                    let account_type = match text(&account["type"]) {
                        value @ ("newapi" | "sub2api") => value.to_owned(),
                        _ => return Err(BAD),
                    };
                    list(v, "stations").push(json!({
                        "id":id(),
                        "name":station_name,
                        "origin":requested,
                        "type":account_type
                    }));
                    Some(rows(v, "stations").len() - 1)
                }
            } else {
                None
            };
            if let Some(target) = target {
                move_account_to_station(v, account_index, target);
            }
            let row = &mut list(v, "accounts")[account_index];
            if let Some(label) = p.get("label") {
                row["label"] = field(label)?.into();
            }
            if let Some(username) = p.get("username") {
                let username = text(username);
                if username.len() > 320 || username.contains(char::is_control) {
                    return Err(BAD);
                }
                row["username"] = username.into();
            }
            if let Some(remember) = p.get("remember_password") {
                let remember = remember == true;
                row["remember_password"] = remember.into();
                if !remember {
                    row["password"] = "".into();
                }
            }
            result["account_id"] = aid.clone()
        }
        "station_remove"
        | "relay_station_remove"
        | "remove_station"
        | "station_delete"
        | "delete"
        | "account_delete"
        | "account_remove"
        | "relay_delete"
        | "relay_account_remove"
        | "remove_account" => {
            let deleting_station = matches!(
                kind.as_str(),
                "station_remove" | "relay_station_remove" | "remove_station" | "station_delete"
            );
            let dependency_policy = payload_dependency_policy(p, "delete_models")?;
            let (station, accounts): (Value, Vec<Value>) = if deleting_station {
                let target = relay_identifier(
                    payload_field(p, "id", "station_id"),
                    RelayIdentifier::Station,
                )?;
                let station = rows(v, "stations")
                    .iter()
                    .find(|station| text(&station["id"]) == target)
                    .ok_or(("domain_error", "Relay station is unavailable"))?["id"]
                    .clone();
                let accounts = rows(v, "accounts")
                    .iter()
                    .filter(|account| account["station_id"] == station)
                    .cloned()
                    .collect();
                (station, accounts)
            } else {
                let target = relay_identifier(
                    payload_field(p, "id", "account_id"),
                    RelayIdentifier::Account,
                )?;
                let account = relay_account(v, &target)?.clone();
                (account["station_id"].clone(), vec![account])
            };
            let account_ids: Vec<Value> = accounts
                .iter()
                .map(|account| account["id"].clone())
                .collect();
            let mut resources = Vec::new();
            for account in &accounts {
                for resource in account["resources"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|resource| resource.is_object())
                {
                    resources.push(json!({
                        "station_id":text(&account["station_id"]),
                        "account_id":text(&account["id"]),
                        "resource_id":text(&resource["id"]),
                    }));
                }
            }
            let mut removed = vec![];
            list(v, "accounts").retain(|a| {
                let delete = if deleting_station {
                    a["station_id"] == station
                } else {
                    account_ids.contains(&a["id"])
                };
                if delete {
                    removed.push((a["id"].clone(), a["label"].clone()))
                }
                !delete
            });
            for (id, label) in removed {
                tombstone(v, "removed_accounts", &id);
                let items = list(v, "pending_credential_cleanups");
                items.retain(|r| r["account_id"] != id);
                if items.len() >= 64 {
                    return Err(BAD);
                }
                items.push(json!({"account_id":id,"label":label,"kind":"credentials"}));
            }
            if !rows(v, "accounts")
                .iter()
                .any(|a| a["station_id"] == station)
            {
                list(v, "stations").retain(|s| s["id"] != station);
                tombstone(v, "removed_stations", &station)
            }
            result = if deleting_station {
                json!({
                    "kind":"station_remove",
                    "station_id":station,
                    "account_ids":account_ids,
                    "dependency_policy":dependency_policy,
                    "resources":resources,
                })
            } else {
                json!({
                    "kind":"account_remove",
                    "account_id":account_ids[0],
                    "station_id":station,
                    "dependency_policy":dependency_policy,
                    "resources":resources,
                })
            }
        }
        "credential_cleanup_confirm"
        | "credential_cleanup_confirmed"
        | "relay_credential_cleanup_confirm" => {
            let account = p.get("account_id").unwrap_or(&p["id"]);
            let cleanup_kind = text(&p["kind"]);
            if !matches!(
                cleanup_kind,
                "credentials" | "session" | "password" | "login"
            ) {
                return Err(BAD);
            }
            list(v, "pending_credential_cleanups")
                .retain(|row| row["account_id"] != *account || row["kind"] != cleanup_kind);
            result["kind"] = "credential_cleanup_confirm".into();
            result["account_id"] = account.clone();
        }
        _ => return Err(BAD),
    }
    Ok(result)
}
fn fresh(station: &Value, id: &Value, label: &Value, user: &Value) -> Value {
    json!({
        "id":id,
        "station_id":station["id"],
        "type":station["type"],
        "label":label,
        "username":user,
        "login_status":"signed_out",
        "remember_password":false,
        "remember_session":true,
        "auto_grouping":false,
        "password":"",
        "session":{},
        "balance":null,
        "balance_observed_at":"",
        "last_updated_at":"",
        "login_observed_at":"",
        "session_limit_at":"",
        "session_issued_at":"",
        "auto_login_unconfirmed":false,
        "user_id":"",
        "resource_status":"idle",
        "resource_error":"none",
        "resources":[],
        "resource_keys":{},
        "station_resource_names":{},
        "station_resource_groups":{},
        "groups":[],
    })
}
fn reached_stations(v: &Value, configs: &[&Value]) -> std::collections::BTreeSet<String> {
    let mut reached = std::collections::BTreeSet::new();
    let mut sites = std::collections::HashMap::new();
    for station in rows(v, "stations") {
        if let Some(key) = site_key(text(station.get("origin").unwrap_or(&station["base_url"]))) {
            sites.insert(key, text(&station["id"]).to_owned());
        }
    }
    for provider in configs.iter().flat_map(|c| {
        c["providers"]
            .as_object()
            .into_iter()
            .flat_map(|p| p.values())
    }) {
        for key in [
            &provider["relay_station_id"],
            &provider["x-young-router-provider-source"]["station_id"],
        ] {
            let id = text(key);
            if !id.is_empty() {
                reached.insert(id.to_owned());
            }
        }
        for slot in provider["x-young-router-relay-keys"]["slots"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let id = text(&slot["source"]["station_id"]);
            if !id.is_empty() {
                reached.insert(id.to_owned());
            }
        }
        for key in provider["api_keys"].as_array().into_iter().flatten() {
            let id = text(&key["source"]["station_id"]);
            if !id.is_empty() {
                reached.insert(id.to_owned());
            }
        }
        let address = provider
            .get("api_base")
            .or_else(|| provider.get("endpoint"))
            .map(text)
            .unwrap_or_default();
        if let Some(id) = site_key(address).and_then(|key| sites.get(&key)) {
            reached.insert(id.clone());
        }
    }
    reached
}

pub(crate) struct StationRelease {
    pub(crate) baseline: Option<String>,
    pub(crate) document: Value,
    action: Value,
}
impl Relay {
    pub(crate) fn provider_edit(
        &self,
        path: &Path,
        providers: &mut Value,
        operation: &str,
        payload: &Value,
    ) -> Result<StationRelease, Failure> {
        if self.dirty() {
            return Err(CONFLICT);
        }
        let baseline = read(path)?;
        let mut document = parse(baseline.as_deref())?;
        let action = match operation {
            "provider_relay_station_update" => {
                let id = field(&payload["id"])?;
                let action = update_station(&mut document, payload, &payload["id"])?;
                let station = rows(&document, "stations")
                    .iter()
                    .find(|station| {
                        station["id"] == id
                            || same_station_origin(
                                text(&station["origin"]),
                                text(&payload["origin"]),
                            )
                    })
                    .ok_or(BAD)?;
                crate::providers::sync_relay_station_origin(
                    providers,
                    id,
                    text(&station["id"]),
                    text(&station["origin"]),
                    text(&station["name"]),
                )
                .map_err(|error| {
                    (
                        "domain_error",
                        if error.to_string().contains("already exists") {
                            "A provider with this name already exists"
                        } else {
                            "Relay station is unavailable"
                        },
                    )
                })?;
                action
            }
            "provider_relay_account_remove" if payload["dependency_policy"] == "detach" => {
                let account_id = text(&payload["id"]).trim().to_owned();
                let current = rows(&document, "accounts")
                    .iter()
                    .find(|account| account["id"] == account_id)
                    .cloned()
                    .ok_or(BAD)?;
                let station = rows(&document, "stations")
                    .iter()
                    .find(|station| station["id"] == current["station_id"])
                    .cloned()
                    .ok_or(BAD)?;
                let action = edit(
                    &mut document,
                    &json!({"type":"account_delete","payload":payload}),
                )?;
                let result = crate::providers::apply_relay_dependency_policy(
                    providers,
                    &action["resources"],
                    "detach",
                    None,
                )
                .map_err(|_| {
                    (
                        "domain_error",
                        "Linked model dependency handling is unavailable",
                    )
                })?;
                if result["issues"]
                    .as_array()
                    .is_some_and(|issues| !issues.is_empty())
                {
                    return Err((
                        "domain_error",
                        "Linked model dependency handling could not be completed",
                    ));
                }
                let station_id = text(&station["id"]).to_owned();
                let retained = providers["providers"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .any(|(_, provider)| {
                        provider["x-young-router-provider-source"]["station_id"] == station_id
                            || provider["x-young-router-relay-keys"]["slots"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .any(|slot| slot["source"]["station_id"] == station_id)
                    });
                if retained
                    && !rows(&document, "stations")
                        .iter()
                        .any(|row| row["id"] == station["id"])
                {
                    list(&mut document, "stations").push(station);
                    list(&mut document, "removed_stations").retain(|row| row["id"] != station_id);
                }
                action
            }
            _ => return Err(BAD),
        };
        if operation != "provider_relay_station_update" {
            check_dependencies(&parse(baseline.as_deref())?, &document, &[providers])?;
        }
        Ok(StationRelease {
            baseline,
            document,
            action,
        })
    }

    pub(crate) fn prepare_provider_release(
        &self,
        path: &Path,
        before: &Value,
        after: &Value,
    ) -> Result<Option<StationRelease>, Failure> {
        let baseline = read(path)?;
        let current = parse(baseline.as_deref())?;
        let source = self.draft.as_ref().unwrap_or(&current);
        let old = reached_stations(source, &[before]);
        let new = reached_stations(source, &[after]);
        let mut document = source.clone();
        let mut actions = vec![];
        for id in old.difference(&new) {
            if rows(source, "stations").iter().any(|s| s["id"] == *id) {
                actions.push(edit(&mut document,&json!({"type":"station_remove","payload":{"id":id,"dependency_policy":"detach"}}))?);
            }
        }
        if actions.is_empty() {
            return Ok(None);
        }
        if self.dirty() && baseline != self.baseline {
            return Err(CONFLICT);
        }
        check_dependencies(&current, &document, &[after])?;
        Ok(Some(StationRelease {
            baseline,
            document,
            action: json!({"kind":"provider_station_release","actions":actions}),
        }))
    }
    pub(crate) fn commit_provider_release(
        &mut self,
        path: &Path,
        r: StationRelease,
    ) -> Result<(), Failure> {
        if read(path)? != r.baseline {
            return Err(CONFLICT);
        }
        save(
            &data_path(path, "relay-accounts.json"),
            &serde_json::to_string_pretty(&durable_document(&r.document)).map_err(|_| IO)?,
        )
        .map_err(|_| IO)?;
        self.accept_provider_edit(r);
        Ok(())
    }
    pub(crate) fn accept_provider_edit(&mut self, r: StationRelease) {
        let accounts: std::collections::HashSet<String> = rows(&r.document, "accounts")
            .iter()
            .map(|a| text(&a["id"]).to_owned())
            .collect();
        self.resource_keys
            .retain(|(id, _), _| accounts.contains(id));
        self.auto_grouping_baselines
            .retain(|id, _| accounts.contains(id));
        self.draft = None;
        self.draft_staged = false;
        self.import_staged = false;
        self.baseline = None;
        self.last_action = r.action;
    }
}
impl Relay {
    pub fn prune_orphans(
        &mut self,
        path: &Path,
        payload: &Value,
        configs: &[&Value],
    ) -> Result<Vec<String>, Failure> {
        if payload
            .as_object()
            .is_some_and(|object| object.keys().any(|key| key != "station_ids"))
        {
            return Err(BAD);
        }
        if !self.operations.is_empty() {
            return Err(CONFLICT);
        }
        let current = read(path)?;
        if self.draft.is_some() && current != self.baseline {
            return Err(CONFLICT);
        }
        let mut v = if let Some(draft) = &self.draft {
            draft.clone()
        } else {
            parse(current.as_deref())?
        };
        let requested: Option<std::collections::BTreeSet<String>> = payload
            .get("station_ids")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| match id {
                        Value::String(id) => Some(id.clone()),
                        Value::Number(id) => Some(id.to_string()),
                        Value::Bool(id) => Some(id.to_string()),
                        _ => None,
                    })
                    .collect()
            });
        let reached = reached_stations(&v, configs);
        let available: std::collections::BTreeSet<String> = rows(&v, "stations")
            .iter()
            .map(|station| text(&station["id"]).to_owned())
            .filter(|id| !id.is_empty())
            .collect();
        let candidates = if let Some(mut requested) = requested {
            requested.retain(|id| available.contains(id) && !reached.contains(id));
            requested
        } else {
            let logged_in: std::collections::HashSet<&str> = rows(&v, "accounts")
                .iter()
                .filter(|account| !text(&account["login_observed_at"]).is_empty())
                .map(|account| text(&account["station_id"]))
                .filter(|id| !id.is_empty())
                .collect();
            available
                .into_iter()
                .filter(|id| !reached.contains(id) && !logged_in.contains(id.as_str()))
                .collect()
        };
        if candidates.is_empty() {
            return Ok(vec![]);
        }
        let before = v.clone();
        let mut removed = vec![];
        for id in candidates {
            edit(
                &mut v,
                &json!({
                    "type":"station_remove",
                    "payload":{"id":id,"dependency_policy":"detach"}
                }),
            )?;
            removed.push(id);
        }
        check_dependencies(&before, &v, configs)?;
        let rendered = serde_json::to_string_pretty(&durable_document(&v)).map_err(|_| IO)?;
        save(&data_path(path, "relay-accounts.json"), &rendered).map_err(|_| IO)?;
        self.draft = None;
        self.draft_staged = false;
        self.import_staged = false;
        self.baseline = None;
        self.auto_grouping_baselines.clear();
        self.last_action = json!({"kind":"prune_orphans","removed":removed.clone()});
        Ok(removed)
    }

    pub(crate) fn station_source(&self, path: &Path, station_id: &str) -> Result<Value, Failure> {
        let current = self::read(path)?;
        let durable;
        let doc = if let Some(draft) = &self.draft {
            draft
        } else {
            durable = parse(current.as_deref())?;
            &durable
        };
        let station = rows(doc, "stations")
            .iter()
            .find(|station| station["id"] == station_id)
            .ok_or(("domain_error", "Relay station is unavailable"))?;
        let origin = persisted_origin(&station["origin"])?;
        let name = text(&station["name"]).trim().to_owned();
        let name = if name.is_empty() {
            reqwest::Url::parse(&origin)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .ok_or(("domain_error", "Relay station is unavailable"))?
        } else {
            name
        };
        Ok(json!({
            "station_id": station_id,
            "name": name,
            "api_base": origin,
        }))
    }
    pub(crate) fn binding_source(&self, path: &Path, payload: &Value) -> Result<Value, Failure> {
        let source = payload
            .get("source")
            .filter(|value| value.is_object())
            .unwrap_or(payload);
        if !source.is_object() {
            return Err(("domain_error", "Relay binding source is invalid"));
        }
        let station_id = text(&source["station_id"]).trim().to_owned();
        let account_id = text(&source["account_id"]).trim().to_owned();
        let resource_id = text(&source["resource_id"]).trim().to_owned();
        if resource_id.starts_with("pending-") {
            return Err((
                "domain_error",
                "Apply the relay API key before importing it",
            ));
        }
        if station_id.is_empty() || account_id.is_empty() || resource_id.is_empty() {
            return Err(("domain_error", "Relay binding source is invalid"));
        }
        let current = read(path)?;
        let durable;
        let doc = if let Some(draft) = &self.draft {
            draft
        } else {
            durable = parse(current.as_deref())?;
            &durable
        };
        let station = rows(doc, "stations")
            .iter()
            .find(|station| station["id"] == station_id.as_str())
            .ok_or(("domain_error", "Relay account is unavailable"))?;
        let account = rows(doc, "accounts")
            .iter()
            .find(|account| {
                account["id"] == account_id.as_str() && account["station_id"] == station_id.as_str()
            })
            .ok_or(("domain_error", "Relay account is unavailable"))?;
        let resource = account["resources"]
            .as_array()
            .and_then(|resources| {
                resources
                    .iter()
                    .find(|resource| resource["id"] == resource_id.as_str())
            })
            .cloned()
            .unwrap_or_else(|| {
                let mut fallback = json!({
                    "id": resource_id,
                    "name": source["api_key_name"]
                        .as_str()
                        .or_else(|| source["name"].as_str())
                        .unwrap_or("API"),
                    "api_base": source["api_base"],
                    "enabled": source.get("enabled").is_none_or(|value| value != false),
                    "models": source["source_models"]
                        .as_array()
                        .or_else(|| source["models"].as_array())
                        .cloned()
                        .unwrap_or_default(),
                });
                if text(&fallback["api_base"]).is_empty() {
                    fallback["api_base"] = station["origin"].clone();
                }
                fallback
            });
        if resource["enabled"] != true {
            return Err((
                "domain_error",
                "Enable the relay API key before importing it",
            ));
        }
        let api_base_raw = text(&resource["api_base"]);
        if api_base_raw.is_empty() {
            return Err(("domain_error", "Relay API base is invalid"));
        }
        let api_base_url = reqwest::Url::parse(api_base_raw)
            .or_else(|_| {
                reqwest::Url::parse(&format!("https://{}", api_base_raw.trim_start_matches('/')))
            })
            .map_err(|_| ("domain_error", "Relay API base is invalid"))?;
        if !matches!(api_base_url.scheme(), "http" | "https")
            || api_base_url.host().is_none()
            || !api_base_url.username().is_empty()
            || api_base_url.password().is_some()
            || api_base_url.query().is_some()
            || api_base_url.fragment().is_some()
        {
            return Err(("domain_error", "Relay API base is invalid"));
        }
        let api_base = api_base_url.as_str().trim_end_matches('/').to_owned();
        let name = account["station_resource_names"]
            .get(&resource_id)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                resource["name"]
                    .as_str()
                    .filter(|value| !value.trim().is_empty())
            })
            .unwrap_or("API")
            .trim()
            .to_owned();
        let models: Vec<String> = resource["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect();
        let group_id = text(&resource["group_id"]).to_owned();
        let group_name = resource["group_name"]
            .as_str()
            .or_else(|| {
                account["groups"].as_array().and_then(|groups| {
                    groups
                        .iter()
                        .find(|group| text(&group["id"]) == group_id)
                        .and_then(|group| group["name"].as_str())
                })
            })
            .unwrap_or_default()
            .to_owned();
        let multiplier = account["groups"].as_array().and_then(|groups| {
            groups
                .iter()
                .find(|group| text(&group["id"]) == group_id)
                .and_then(|group| group.get("multiplier"))
                .filter(|value| !value.is_null())
                .cloned()
        });
        let mut resolved = json!({
            "station_id": station_id,
            "account_id": account_id,
            "resource_id": resource_id,
            "provider_name": format!("relay-{}", station["id"].as_str().unwrap_or_default()),
            "api_base": api_base,
            "enabled": true,
            "name": name,
            "api_key_name": name,
            "group_id": group_id,
            "group_name": group_name,
            "models": models,
            "source_models": models.clone(),
        });
        if let Some(multiplier) = multiplier {
            resolved["multiplier"] = multiplier;
        }
        Ok(resolved)
    }
    pub(crate) fn materialization_credentials(
        &self,
        path: &Path,
    ) -> Result<std::collections::HashMap<(String, String), String>, Failure> {
        let current = self::read(path)?;
        let durable;
        let doc = if let Some(draft) = &self.draft {
            draft
        } else {
            durable = parse(current.as_deref())?;
            &durable
        };
        let mut credentials = std::collections::HashMap::new();
        for account in rows(doc, "accounts") {
            let account_id = text(&account["id"]).trim();
            if account_id.is_empty() {
                continue;
            }
            for (resource_id, value) in account["resource_keys"].as_object().into_iter().flatten() {
                let resource_id = resource_id.trim();
                let value = value.as_str().map(str::trim).unwrap_or_default();
                if resource_id.is_empty()
                    || value.is_empty()
                    || resource_id.len() > 160
                    || value.len() > 16384
                    || value.contains(['\0', '\r', '\n'])
                {
                    continue;
                }
                credentials.insert(
                    (account_id.to_owned(), resource_id.to_owned()),
                    value.to_owned(),
                );
            }
        }
        credentials.extend(self.resource_keys.clone());
        Ok(credentials)
    }
    pub(crate) fn remember_resource_key(
        &mut self,
        account_id: String,
        resource_id: String,
        key: String,
    ) {
        self.resource_keys.insert((account_id, resource_id), key);
    }
    pub(crate) fn credential(
        &self,
        path: &Path,
        field: &str,
        target: &str,
        read: bool,
    ) -> Result<(bool, Option<String>), Failure> {
        if target.is_empty() || target.len() > 256 || target.contains(['\0', '\r', '\n']) {
            return Err(SECRET);
        }
        let current = self::read(path)?;
        let durable;
        let doc = if let Some(draft) = &self.draft {
            draft
        } else {
            durable = parse(current.as_deref())?;
            &durable
        };
        match field.trim() {
            "api_key" => {
                let (account_id, resource_id) = target.split_once(':').ok_or(SECRET)?;
                if account_id.is_empty() || resource_id.is_empty() {
                    return Err(SECRET);
                }
                let account = rows(doc, "accounts")
                    .iter()
                    .find(|account| account["id"] == account_id)
                    .ok_or(SECRET)?;
                let resource = account["resources"]
                    .as_array()
                    .and_then(|resources| {
                        resources
                            .iter()
                            .find(|resource| resource["id"] == resource_id)
                    })
                    .ok_or(SECRET)?;
                let stored = self
                    .resource_keys
                    .get(&(account_id.to_owned(), resource_id.to_owned()))
                    .map(String::as_str)
                    .or_else(|| {
                        account["resource_keys"]
                            .get(resource_id)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                    });
                let present = stored.is_some() || !text(&resource["key_hint"]).is_empty();
                if !read {
                    return Ok((present, None));
                }
                let value = stored.ok_or(SECRET)?;
                if value.len() > 16384 || value.contains(['\0', '\r', '\n']) {
                    return Err(SECRET);
                }
                Ok((true, Some(value.to_owned())))
            }
            "password" => {
                let account = rows(doc, "accounts")
                    .iter()
                    .find(|account| account["id"] == target)
                    .ok_or(SECRET)?;
                let value = text(&account["password"]);
                let present = account["remember_password"] == true && !value.is_empty();
                if !read {
                    return Ok((present, None));
                }
                if !present || value.len() > 16384 || value.contains(['\0', '\r', '\n']) {
                    return Err(SECRET);
                }
                Ok((true, Some(value.to_owned())))
            }
            "session" => {
                let account = rows(doc, "accounts")
                    .iter()
                    .find(|account| account["id"] == target)
                    .ok_or(SECRET)?;
                let session = &account["session"];
                let cookie = text(&session["cookie"]);
                let access = text(&session["access_token"]);
                let present = !cookie.is_empty() || !access.is_empty();
                if !read {
                    return Ok((present, None));
                }
                if !present {
                    return Err(SECRET);
                }
                let origin = rows(doc, "stations")
                    .iter()
                    .find(|station| station["id"] == account["station_id"])
                    .and_then(|station| station["origin"].as_str())
                    .unwrap_or_else(|| account["origin"].as_str().unwrap_or_default());
                let expires_at = if access.is_empty() {
                    String::new()
                } else {
                    format!(
                        "{}",
                        (chrono::Utc::now().timestamp_millis() as i64) + 3_600_000
                    )
                };
                let payload = json!({
                    "origin": origin,
                    "type": account["type"],
                    "username": account["username"],
                    "user_id": account["user_id"].as_str().map(str::to_owned)
                        .or_else(|| account["user_id"].as_u64().map(|id| id.to_string()))
                        .unwrap_or_default(),
                    "expires_at": expires_at,
                    "cookie": cookie,
                    "access_token": access,
                    "refresh_token": session["refresh_token"],
                });
                let value = serde_json::to_string(&payload).map_err(|_| SECRET)?;
                Ok((true, Some(value)))
            }
            _ => Err(SECRET),
        }
    }
    pub(crate) fn package_export(&self, path: &Path) -> Result<Value, Failure> {
        let storage = if let Some(draft) = &self.draft {
            durable_document(draft)
        } else {
            durable_document(&parse(read(path)?.as_deref())?)
        };
        Ok(json!({"domain":"relay_accounts","storage":storage}))
    }

    pub(crate) fn package_import(
        &mut self,
        path: &Path,
        payload: &Value,
        revision: u64,
        configs: &[&Value],
    ) -> Result<(), Failure> {
        self.package_validate(path, payload, configs)?;
        let current = read(path)?;
        let storage = payload.get("storage").ok_or(BAD)?;
        let raw = serde_json::to_string(storage).map_err(|_| BAD)?;
        let checked = parse(Some(&raw))?;
        if self.draft.is_none() {
            self.baseline = current;
            self.base = revision;
        }
        self.draft = Some(checked);
        self.import_staged = true;
        Ok(())
    }

    pub(crate) fn package_validate(
        &self,
        path: &Path,
        payload: &Value,
        configs: &[&Value],
    ) -> Result<(), Failure> {
        if !self.operations.is_empty()
            || payload.as_object().is_none_or(|row| {
                row.keys().any(|key| key != "domain" && key != "storage")
                    || row
                        .get("domain")
                        .is_some_and(|domain| domain != "relay_accounts")
            })
        {
            return Err(CONFLICT);
        }
        let storage = payload.get("storage").ok_or(BAD)?;
        let raw = serde_json::to_string(storage).map_err(|_| BAD)?;
        let checked = parse(Some(&raw))?;
        check_dependencies(&parse(read(path)?.as_deref())?, &checked, configs)?;
        Ok(())
    }

    pub fn dirty(&self) -> bool {
        self.draft_staged || self.import_staged || !self.operations.is_empty()
    }

    fn crud_projection(document: &Value) -> Value {
        let stored = durable_document(document);
        json!({
            "stations": stored["stations"],
            "accounts": stored["accounts"],
        })
    }

    fn crud_matches_baseline(&self, draft: &Value) -> Result<bool, Failure> {
        let baseline = parse(self.baseline.as_deref())?;
        Ok(Self::crud_projection(&baseline) == Self::crud_projection(draft))
    }

    pub(crate) fn has_operations_only_over(&self, persisted: &Value) -> bool {
        if self.operations.is_empty() {
            return false;
        }
        let Some(draft) = self.draft.as_ref().map(durable_document) else {
            return false;
        };
        let mut expected = persisted.clone();
        remote::mutations::materialize_draft_operations(&mut expected, &self.operations);
        if draft == durable_document(&expected) {
            return true;
        }
        // A refresh absorbs pending deletes into the observed station shape;
        // subsequent refreshes must keep accepting that same projection.
        let mut absorbed = persisted.clone();
        remote::mutations::materialize_absorbed_operations(&mut absorbed, &self.operations);
        draft == durable_document(&absorbed)
    }

    pub(crate) fn absorb_remote_observation(
        &mut self,
        persisted: &Value,
        observed: Value,
        revision: u64,
    ) -> Result<(), Failure> {
        if !self.has_operations_only_over(persisted) {
            return Err(CONFLICT);
        }
        let baseline =
            serde_json::to_string_pretty(&durable_document(&observed)).map_err(|_| IO)?;
        let raw = serde_json::to_string(&durable_document(&observed)).map_err(|_| IO)?;
        let mut draft = parse(Some(&raw))?;
        remote::mutations::reapply_remote_observation(&mut draft, &mut self.operations);
        self.baseline = Some(baseline);
        self.base = revision;
        self.draft = Some(draft);
        Ok(())
    }

    #[allow(dead_code)]
    pub fn run(
        &mut self,
        path: &Path,
        m: &str,
        p: &Value,
        rev: u64,
        configs: &[&Value],
    ) -> Result<Value, Failure> {
        self.run_at(path, m, p, rev, rev, configs)
    }

    pub(crate) fn run_at(
        &mut self,
        path: &Path,
        m: &str,
        p: &Value,
        rev: u64,
        settings_revision: u64,
        configs: &[&Value],
    ) -> Result<Value, Failure> {
        if !p.get("revision").is_none_or(|revision| {
            crate::core::revision_covers(revision.as_u64(), rev, settings_revision)
        }) {
            return Err(CONFLICT);
        }
        let current = read(path)?;
        let revision = rev + 1;
        match m {
            "dispatch" => {
                let mut v = if let Some(d) = &self.draft {
                    d.clone()
                } else {
                    parse(current.as_deref())?
                };
                let action = normalize_action(&p["action"]["type"]);
                let payload = &p["action"]["payload"];
                if let Some(details) = removal_preview(&v, &action, payload, configs)? {
                    self.last_action = details.clone();
                    return Ok(json!({"revision":revision,"details":details}));
                }
                let before = v.clone();
                let was_dirty = self.dirty();
                let prior_draft_staged = self.draft_staged;
                let mut draft_staged = self.draft_staged;
                let mut operations = self.operations.clone();
                let mut auto_grouping_baselines = self.auto_grouping_baselines.clone();
                let details = if matches!(
                    action.as_str(),
                    "api_key_set_auto_grouping"
                        | "relay_api_key_set_auto_grouping"
                        | "account_api_key_set_auto_grouping"
                        | "account_set_auto_grouping"
                        | "relay_account_set_auto_grouping"
                        | "api_key_auto_group_align"
                        | "relay_api_key_auto_group_align"
                        | "account_auto_group_align"
                        | "relay_account_auto_group_align"
                ) {
                    let canonical = if action.contains("set_auto_grouping") {
                        "api_key_set_auto_grouping"
                    } else {
                        "api_key_auto_group_align"
                    };
                    remote::mutations::align_with_baselines(
                        &mut v,
                        &mut operations,
                        canonical,
                        payload,
                        configs,
                        &mut auto_grouping_baselines,
                        &mut draft_staged,
                    )?
                } else if matches!(
                    action.as_str(),
                    "api_key_detach" | "relay_api_key_detach" | "account_api_key_detach"
                ) {
                    detach_api_key(&v, &mut operations, payload)?
                } else if let Some(kind) = remote::mutations::kind(&p["action"]["type"]) {
                    remote::mutations::stage(
                        &mut v,
                        &mut operations,
                        kind,
                        payload,
                        configs,
                        false,
                    )?
                } else {
                    edit(&mut v, &p["action"])?
                };
                match details["kind"].as_str() {
                    Some("account_remove") => {
                        operations
                            .retain(|operation| operation["account_id"] != details["account_id"]);
                    }
                    Some("station_remove") => {
                        let removed = details["account_ids"]
                            .as_array()
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        operations.retain(|operation| !removed.contains(&operation["account_id"]));
                    }
                    _ => {}
                }
                if !dispatch_applies_dependency_policy(&action) {
                    check_dependencies(&before, &v, configs)?;
                }
                if operations.iter().any(|op| {
                    !rows(&v, "accounts").iter().any(|a| {
                        a["id"] == op["account_id"]
                            && a["station_id"] == op["station_id"]
                            && a["login_status"] == "signed_in"
                    })
                }) {
                    return Err(BAD);
                }
                // A user edit takes ownership of a previously unattended draft.
                for operation in &mut operations {
                    operation.as_object_mut().ok_or(BAD)?.remove("scheduled");
                }
                auto_grouping_baselines.retain(|account_id, _| {
                    rows(&v, "accounts")
                        .iter()
                        .any(|account| text(&account["id"]) == account_id)
                });
                self.auto_grouping_baselines = auto_grouping_baselines;
                self.operations = operations;
                let recompute_crud = matches!(
                    action.as_str(),
                    "station_remove"
                        | "relay_station_remove"
                        | "remove_station"
                        | "station_delete"
                        | "delete"
                        | "account_delete"
                        | "account_remove"
                        | "relay_delete"
                        | "relay_account_remove"
                        | "remove_account"
                );
                let credential_cleanup = matches!(
                    action.as_str(),
                    "credential_cleanup_confirm"
                        | "credential_cleanup_confirmed"
                        | "relay_credential_cleanup_confirm"
                );
                let auto_grouping = matches!(
                    action.as_str(),
                    "api_key_set_auto_grouping"
                        | "relay_api_key_set_auto_grouping"
                        | "account_api_key_set_auto_grouping"
                        | "account_set_auto_grouping"
                        | "relay_account_set_auto_grouping"
                        | "api_key_auto_group_align"
                        | "relay_api_key_auto_group_align"
                        | "account_auto_group_align"
                        | "relay_account_auto_group_align"
                );
                if !was_dirty {
                    self.baseline = current;
                    self.base = rev
                }
                self.draft_staged = if recompute_crud {
                    !self.crud_matches_baseline(&v)?
                } else if credential_cleanup {
                    prior_draft_staged
                } else if auto_grouping {
                    draft_staged
                } else {
                    true
                };
                self.draft = Some(v);
                if !self.dirty() {
                    let rendered = serde_json::to_string_pretty(&durable_document(
                        self.draft.as_ref().ok_or(IO)?,
                    ))
                    .map_err(|_| IO)?;
                    save(&data_path(path, "relay-accounts.json"), &rendered).map_err(|_| IO)?;
                    self.baseline = read(path)?;
                    self.base = rev;
                }
                self.last_action = details.clone();
                Ok(json!({"revision":revision,"details":details}))
            }
            "apply" => {
                if !self.operations.is_empty() {
                    return Err(CONFLICT);
                }
                let dirty = self.dirty();
                if let Some(v) = &self.draft {
                    if current != self.baseline {
                        return Err(CONFLICT);
                    }
                    check_dependencies(&parse(current.as_deref())?, v, configs)?;
                    save(
                        &data_path(path, "relay-accounts.json"),
                        &serde_json::to_string_pretty(&durable_document(v)).map_err(|_| IO)?,
                    )
                    .map_err(|_| IO)?;
                    self.draft = None;
                    self.baseline = None;
                    self.auto_grouping_baselines.clear();
                }
                self.draft_staged = false;
                self.import_staged = false;
                Ok(
                    json!({"revision":revision,"applied":true,"status":"applied","completed_operations":u8::from(dirty),"pending_operations":0,"issues":[],"domains":["relay_accounts"]}),
                )
            }
            "reload" => {
                parse(current.as_deref())?;
                let mut fresh = Self::default();
                fresh.recover(path)?;
                *self = fresh;
                Ok(json!({"revision":revision}))
            }
            _ => Err(BAD),
        }
    }
    pub fn project(
        &self,
        path: &Path,
        method: &str,
        result: &mut Value,
        rev: u64,
        config: Option<&Value>,
        http: Option<&remote::RelayHttp>,
        settings: &crate::runtime::Runtime,
    ) -> Result<(), Failure> {
        if !matches!(method, "snapshot" | "staged" | "disk_state") {
            return Ok(());
        }
        let current = read(path)?;
        let dirty = self.dirty();
        let target = if method == "snapshot" {
            &mut result["snapshot"]
        } else {
            result
        };
        target["disk"]["relay_accounts"] =
            json!({"changed":dirty&&self.baseline!=current,"generation":rev});
        if method != "disk_state" {
            target["drafts"]["relay_accounts"] = json!({"base_revision":if dirty{self.base}else{rev},"edited":dirty,"dirty":dirty,"validation":{"valid":true,"issues":[]}});
        }
        if method == "snapshot" {
            let durable;
            let v = if let Some(d) = &self.draft {
                d
            } else {
                durable = parse(current.as_deref())?;
                &durable
            };
            if let Some(providers) = target
                .pointer_mut("/domains/providers_models/providers")
                .and_then(Value::as_array_mut)
            {
                project_route_orders(v, providers);
            }
            let bindings = relay_binding_counts(config);
            let mut stations = vec![];
            let mut accounts = vec![];
            for a in rows(v, "accounts") {
                let origin = rows(v, "stations")
                    .iter()
                    .find(|s| s["id"] == a["station_id"])
                    .map(|s| &s["origin"])
                    .unwrap_or(&a["origin"]);
                let retry_after = http
                    .map(|http| http.remaining(text(origin)).ceil() as u64)
                    .unwrap_or(0);
                let remember_password = a["remember_password"] == true;
                let mut row = json!({
                    "origin":origin,
                    "password_saved":!text(&a["password"]).is_empty(),
                    "balance": if a["balance"].is_number() {
                        a["balance"].clone()
                    } else {
                        Value::Null
                    },
                });
                for key in [
                    "id",
                    "station_id",
                    "type",
                    "label",
                    "username",
                    "login_status",
                    "resource_status",
                    "resource_error",
                    "last_updated_at",
                    "balance_observed_at",
                ] {
                    if let Some(x) = a[key].as_str() {
                        row[key] = x.into()
                    }
                }
                row["login_observed_seconds_ago"] = a["login_observed_at"]
                    .as_str()
                    .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
                    .filter(|stamp| http.is_none_or(|client| *stamp >= client.opened_at))
                    .map(|stamp| {
                        json!(
                            (chrono::Utc::now()
                                .signed_duration_since(stamp.with_timezone(&chrono::Utc))
                                .num_milliseconds()
                                .max(0) as f64)
                                / 1000.0
                        )
                    })
                    .unwrap_or(Value::Null);
                row["remember_session"] = (a["remember_session"] != false).into();
                row["remember_password"] = remember_password.into();
                row["auto_grouping"] = (a["auto_grouping"] == true).into();
                let saved_password = remember_password && !text(&a["password"]).is_empty();
                if saved_password && a["login_status"] != "signed_in" {
                    let failure = if remote::account_session_limited(a, settings) {
                        Some("session_limit")
                    } else if a["auto_login_unconfirmed"] == true && a["login_status"] == "expired"
                    {
                        Some("session_unconfirmed")
                    } else {
                        None
                    };
                    if let Some(failure) = failure {
                        row["login_failure"] = failure.into();
                        if failure == "session_limit" {
                            row["login_failure_at"] = a["session_limit_at"].clone();
                        }
                    }
                }
                row["resource_status"] = a["resource_status"].as_str().unwrap_or("idle").into();
                row["resource_error"] = a["resource_error"].as_str().unwrap_or("none").into();
                let account_operations: Vec<&Value> = self
                    .operations
                    .iter()
                    .filter(|operation| operation["account_id"] == a["id"])
                    .collect();
                row["pending_operation_count"] = account_operations.len().into();
                let mut linked_total = 0usize;
                if let Some(resources) = a["resources"].as_array() {
                    let projected = resources
                        .iter()
                        .map(|resource| {
                            let id = text(&resource["id"]);
                            let resource_operations: Vec<&&Value> = account_operations
                                .iter()
                                .filter(|operation| {
                                    operation["resource_id"] == id
                                        || operation["remote_resource_id"] == id
                                })
                                .collect();
                            let linked = bindings
                                .get(&(
                                    text(&a["station_id"]).to_owned(),
                                    text(&a["id"]).to_owned(),
                                    id.to_owned(),
                                ))
                                .copied()
                                .unwrap_or(0);
                            linked_total += linked;
                            let group_id = text(&resource["group_id"]);
                            let group_name = resource["group_name"]
                                .as_str()
                                .filter(|value| !value.is_empty())
                                .or_else(|| {
                                    a["groups"].as_array().and_then(|groups| {
                                        groups
                                            .iter()
                                            .find(|group| text(&group["id"]) == group_id)
                                            .and_then(|group| group["name"].as_str())
                                    })
                                })
                                .unwrap_or(group_id);
                            let key_hint = if !text(&a["resource_keys"][id]).is_empty()
                                || !text(&resource["key_hint"]).is_empty()
                            {
                                "configured"
                            } else {
                                ""
                            };
                            json!({
                                "id": resource["id"],
                                "name": resource["name"],
                                "api_name": resource["api_name"].as_str().filter(|value| !value.is_empty()).unwrap_or(text(&resource["name"])),
                                "api_base": resource["api_base"].as_str().unwrap_or_default(),
                                "key_hint": key_hint,
                                "enabled": resource["enabled"],
                                "group_id": group_id,
                                "group_name": group_name,
                                "models":resource["models"],
                                "models_observed_at":resource["models_observed_at"],
                                "models_group_id":resource["models_group_id"].as_str().unwrap_or_default(),
                                "linked_model_count": linked,
                                "binding_status": if linked > 0 { "linked" } else { "independent" },
                                "last_synced_at": a["last_updated_at"].as_str().unwrap_or_default(),
                                "pending_operation_count": resource_operations.len(),
                                "pending_operation_kinds": resource_operations.iter().map(|operation| operation["kind"].clone()).collect::<Vec<_>>(),
                                "pending_delete": resource_operations.iter().any(|operation| operation["kind"] == "api_key_delete"),
                            })
                        })
                        .collect::<Vec<_>>();
                    row["resources"] = projected.into();
                }
                row["linked_model_count"] = linked_total.into();
                row["request_retry_after_seconds"] = retry_after.into();
                if let Some(groups) = a["groups"].as_array() {
                    row["groups"] = groups
                        .iter()
                        .map(
                            |g| json!({"id":g["id"],"name":g["name"],"multiplier":g["multiplier"]}),
                        )
                        .collect();
                }
                accounts.push(row)
            }
            for st in rows(v, "stations") {
                let station_accounts: Vec<&Value> = accounts
                    .iter()
                    .filter(|account| account["station_id"] == st["id"])
                    .collect();
                let linked: u64 = station_accounts
                    .iter()
                    .filter_map(|account| account["linked_model_count"].as_u64())
                    .sum();
                let pending: u64 = station_accounts
                    .iter()
                    .filter_map(|account| account["pending_operation_count"].as_u64())
                    .sum();
                stations.push(json!({
                    "id":st["id"],
                    "name":st["name"],
                    "origin":st["origin"],
                    "base_url":st["origin"],
                    "url":st["origin"],
                    "type":st["type"],
                    "account_count":station_accounts.len(),
                    "linked_model_count":linked,
                    "pending_operation_count":pending,
                }));
            }
            let pending_cleanups: Vec<Value> = v["pending_credential_cleanups"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|cleanup| {
                    json!({
                        "account_id": cleanup["account_id"],
                        "label": cleanup["label"],
                        "kind": cleanup["kind"],
                    })
                })
                .collect();
            let pending_operations: Vec<Value> = self
                .operations
                .iter()
                .map(|operation| {
                    let mut public = json!({
                        "id": operation["id"],
                        "kind": operation["kind"],
                        "state": operation["state"],
                        "status": operation["state"],
                        "station_id": operation["station_id"],
                        "account_id": operation["account_id"],
                        "resource_id": operation["resource_id"],
                        "dependency_policy": operation["dependency_policy"].as_str().unwrap_or("detach"),
                    });
                    if operation["error"].as_str().is_some_and(|error| !error.is_empty()) {
                        public["error"] = operation["error"].clone();
                    }
                    public
                })
                .collect();
            let mut operation_summary = serde_json::Map::new();
            for state in [
                "staged",
                "remote_applied",
                "local_pending",
                "completed",
                "failed",
            ] {
                operation_summary.insert(
                    state.into(),
                    self.operations
                        .iter()
                        .filter(|operation| {
                            operation["state"].as_str().unwrap_or("staged") == state
                        })
                        .count()
                        .into(),
                );
            }
            operation_summary.insert("total".into(), self.operations.len().into());
            operation_summary.insert(
                "destructive".into(),
                self.operations
                    .iter()
                    .filter(|operation| operation["kind"] == "api_key_delete")
                    .count()
                    .into(),
            );
            let data = json!({
                "domain":"relay_accounts",
                "revision":rev,
                "station_count":stations.len(),
                "account_count":accounts.len(),
                "stations":stations,
                "accounts":accounts,
                "pending_cleanups":pending_cleanups,
                "pending_operation_count":pending_operations.len(),
                "pending_operations":pending_operations,
                "pending_operation_summary":operation_summary,
                "session_recheck_seconds":settings.seconds("YOUNG_ROUTER_RELAY_SESSION_RECHECK_SECONDS"),
                "station_surfaces":{
                    "newapi":{"sign_in":"login","dashboard":"console","usage_logs":"usage-logs"},
                    "sub2api":{"sign_in":"login","dashboard":"dashboard","usage_logs":"usage"}
                },
                "last_action": if self.last_action.is_object() { self.last_action.clone() } else { json!({}) },
            });
            target["domains"]["relay_accounts"] = data.clone();
            target["relay_accounts"] = data;
        }
        Ok(())
    }
}
fn check_dependencies(before: &Value, after: &Value, configs: &[&Value]) -> Result<(), Failure> {
    let station_affected = |id: &Value| {
        id.is_string()
            && rows(before, "stations")
                .iter()
                .find(|s| s["id"] == *id)
                .is_some_and(|old| {
                    rows(after, "stations")
                        .iter()
                        .find(|s| s["id"] == *id)
                        .is_none_or(|new| {
                            old["origin"] != new["origin"] || old["type"] != new["type"]
                        })
                })
    };
    let account_removed = |id: &Value| {
        id.is_string()
            && rows(before, "accounts").iter().any(|a| a["id"] == *id)
            && !rows(after, "accounts").iter().any(|a| a["id"] == *id)
    };
    if configs.iter().any(|config| {
        config["providers"].as_object().is_some_and(|providers| {
            providers.values().any(|p| {
                station_affected(&p["x-young-router-provider-source"]["station_id"])
                    || p["x-young-router-relay-keys"]["slots"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|slot| {
                            station_affected(&slot["source"]["station_id"])
                                || account_removed(&slot["source"]["account_id"])
                        })
            })
        })
    }) {
        return Err((
            "relay_dependencies",
            "Remove the linked provider or key before changing this station or account",
        ));
    }

    Ok(())
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn relay_data_follows_original_runtime_directory_layout() {
        let expected = Path::new("/tmp/example/.litellm-runtime/relay-accounts.json");
        assert_eq!(
            data_path(Path::new("/tmp/example/config.yaml"), "relay-accounts.json"),
            expected
        );
        assert_eq!(
            data_path(
                Path::new("/tmp/example/.litellm-runtime/config.yaml"),
                "relay-accounts.json"
            ),
            expected
        );
    }
}

#[cfg(test)]
mod browser_account_tests {
    use super::*;
    #[test]
    fn browser_capture_is_bound_to_an_existing_account_station_identity() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.yaml");
        let runtime = root.path().join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(
            runtime.join("relay-accounts.json"),
            serde_json::to_vec(&json!({
                "version":3,
                "stations":[{"id":"station-a","type":"newapi","origin":"https://relay.example"}],
                "accounts":[{
                    "id":"account-a","type":"newapi","station_id":"station-a","label":"Relay"
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(browser_account_matches(
            &config,
            "account-a",
            "newapi",
            "https://relay.example/"
        ));
        assert!(!browser_account_matches(
            &config,
            "account-a",
            "sub2api",
            "https://relay.example"
        ));
        assert!(!browser_account_matches(
            &config,
            "account-a",
            "newapi",
            "https://other.example"
        ));
        assert!(!browser_account_matches(
            &config,
            "account-a",
            "newapi",
            "https://www.relay.example"
        ));
        assert!(!browser_account_matches(
            &config,
            "missing",
            "newapi",
            "https://relay.example"
        ));
    }
}

#[cfg(test)]
mod station_update_tests {
    use super::*;

    fn dispatch(
        relay: &mut Relay,
        config: &Path,
        revision: &mut u64,
        action: &str,
        payload: Value,
    ) -> Value {
        let result = relay
            .run(
                config,
                "dispatch",
                &json!({
                    "revision":*revision,
                    "action":{"domain":"relay_accounts","type":action,"payload":payload}
                }),
                *revision,
                &[],
            )
            .unwrap();
        *revision = result["revision"].as_u64().unwrap();
        result
    }

    fn apply(relay: &mut Relay, config: &Path, revision: &mut u64) -> Value {
        let result = relay
            .run(
                config,
                "apply",
                &json!({"revision":*revision,"domain":"relay_accounts"}),
                *revision,
                &[],
            )
            .unwrap();
        *revision = result["revision"].as_u64().unwrap();
        result
    }

    fn snapshot(relay: &Relay, config: &Path, revision: u64) -> Value {
        let mut result = json!({});
        relay
            .project(
                config,
                "snapshot",
                &mut result,
                revision,
                None,
                None,
                &crate::runtime::Runtime::open(config.parent().unwrap()).unwrap(),
            )
            .unwrap();
        result["snapshot"]["domains"]["relay_accounts"].clone()
    }

    #[test]
    fn account_update_moves_last_account_and_tombstones_empty_station() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("router.yaml");
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station.add",
            json!({"name":"One","origin":"https://one.example.test","type":"newapi"}),
        );
        let first_station = relay.draft.as_ref().unwrap()["stations"][0]["id"].clone();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station.add",
            json!({"name":"Two","origin":"https://two.example.test","type":"newapi"}),
        );
        let second_station = relay.draft.as_ref().unwrap()["stations"][1]["id"].clone();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.add",
            json!({"station_id":first_station,"type":"newapi","label":"First","username":"first"}),
        );
        let account_id = relay.draft.as_ref().unwrap()["accounts"][0]["id"].clone();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.add",
            json!({"station_id":second_station,"type":"newapi","label":"Second","username":"second"}),
        );
        let account = &mut relay.draft.as_mut().unwrap()["accounts"][0];
        account["login_status"] = "signed_in".into();
        account["remember_password"] = true.into();
        account["password"] = "old-password".into();
        account["session"] = json!({"cookie":"session=old"});
        account["resources"] = json!([{
            "id":"old-key","name":"Old key","api_base":"https://one.example.test/v1",
            "enabled":true,"models":[],"group_id":"old","group_name":"old"
        }]);
        account["groups"] = json!([{"id":"old","name":"old","multiplier":1.0}]);

        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.update",
            json!({"id":account_id,"station_id":second_station}),
        );
        let draft = relay.draft.as_ref().unwrap();
        assert_eq!(draft["stations"].as_array().unwrap().len(), 1);
        assert_eq!(draft["stations"][0]["id"], second_station);
        assert_eq!(draft["accounts"][0]["station_id"], second_station);
        assert!(draft["accounts"][0].get("origin").is_none());
        assert_eq!(draft["accounts"][0]["login_status"], "signed_out");
        assert_eq!(draft["accounts"][0]["password"], "");
        assert_eq!(draft["accounts"][0]["session"], json!({}));
        assert_eq!(draft["accounts"][0]["resources"], json!([]));
        assert_eq!(draft["accounts"][0]["groups"], json!([]));
        assert_eq!(draft["removed_stations"][0]["id"], first_station);

        apply(&mut relay, &config, &mut revision);
        let stored: Value = serde_json::from_str(
            &fs::read_to_string(data_path(&config, "relay-accounts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["stations"].as_array().unwrap().len(), 1);
        assert_eq!(stored["accounts"][0]["station_id"], second_station);
        assert!(stored["accounts"][0].get("origin").is_none());
        let view = snapshot(&relay, &config, revision);
        assert_eq!(view["station_count"], 1);
        assert_eq!(view["accounts"][0]["origin"], "https://two.example.test");
        assert_eq!(view["accounts"][0]["station_id"], second_station);
    }

    #[test]
    fn station_update_merges_duplicate_sites_and_invalidates_only_moved_sessions() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("router.yaml");
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station.add",
            json!({"name":"One","origin":"https://one.example.test","type":"newapi"}),
        );
        let source_station = relay.draft.as_ref().unwrap()["stations"][0]["id"].clone();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station.add",
            json!({"name":"Two","origin":"https://two.example.test","type":"newapi"}),
        );
        let target_station = relay.draft.as_ref().unwrap()["stations"][1]["id"].clone();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.add",
            json!({"station_id":source_station,"type":"newapi","label":"First","username":"first"}),
        );
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.add",
            json!({"station_id":target_station,"type":"newapi","label":"Second","username":"second"}),
        );
        let document = relay.draft.as_mut().unwrap();
        for (index, cookie, password, user_id) in [
            (0usize, "session=old", "old-password", "11"),
            (1usize, "session=target", "target-password", "22"),
        ] {
            let account = &mut document["accounts"][index];
            account["login_status"] = "signed_in".into();
            account["remember_password"] = true.into();
            account["password"] = password.into();
            account["session"] = json!({"cookie":cookie});
            account["user_id"] = user_id.into();
            account["balance"] = json!(12.5);
            account["resources"] = json!([{
                "id":"key-one","name":"Key","api_base":"https://relay.example.test/v1",
                "enabled":true,"models":["gpt-test"],"group_id":"group-a","group_name":"A"
            }]);
            account["groups"] = json!([{"id":"group-a","name":"A","multiplier":1.0}]);
        }

        let merged = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station.update",
            json!({"id":source_station,"name":"Merged","origin":"https://two.example.test"}),
        );
        assert_eq!(merged["details"]["station_id"], source_station);
        let draft = relay.draft.as_ref().unwrap();
        assert_eq!(draft["stations"].as_array().unwrap().len(), 1);
        assert_eq!(draft["stations"][0]["id"], target_station);
        assert_eq!(draft["stations"][0]["name"], "Merged");
        assert_eq!(draft["accounts"][0]["station_id"], target_station);
        assert_eq!(draft["accounts"][1]["station_id"], target_station);
        assert_eq!(draft["accounts"][0]["login_status"], "signed_out");
        assert_eq!(draft["accounts"][0]["password"], "");
        assert_eq!(draft["accounts"][0]["session"], json!({}));
        assert_eq!(draft["accounts"][0]["resources"], json!([]));
        assert_eq!(draft["accounts"][0]["groups"], json!([]));
        assert_eq!(draft["accounts"][1]["login_status"], "signed_in");
        assert_eq!(draft["accounts"][1]["session"]["cookie"], "session=target");
        assert_eq!(draft["accounts"][1]["resources"][0]["id"], "key-one");
        assert_eq!(draft["accounts"][1]["groups"][0]["id"], "group-a");
        assert_eq!(draft["removed_stations"][0]["id"], source_station);

        apply(&mut relay, &config, &mut revision);
        let stored: Value = serde_json::from_str(
            &fs::read_to_string(data_path(&config, "relay-accounts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["stations"].as_array().unwrap().len(), 1);
        assert_eq!(stored["stations"][0]["id"], target_station);
        assert!(
            stored["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|account| account["station_id"] == target_station)
        );
        assert_eq!(stored["removed_stations"][0]["id"], source_station);
        let view = snapshot(&relay, &config, revision);
        assert_eq!(view["accounts"][0]["login_status"], "signed_out");
        assert_eq!(view["accounts"][0]["password_saved"], false);
        assert_eq!(view["accounts"][0]["resource_status"], "idle");
        assert_eq!(view["accounts"][1]["login_status"], "signed_in");
        assert_eq!(view["accounts"][1]["password_saved"], true);
    }

    #[test]
    fn station_www_alias_update_keeps_login_resources_and_repairs_url_label() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("router.yaml");
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station.add",
            json!({"name":"tken","origin":"https://www.tken.fun","type":"newapi"}),
        );
        let station = relay.draft.as_ref().unwrap()["stations"][0]["id"].clone();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.add",
            json!({
                "station_id":station,"type":"newapi","label":"https://www.tken.fun",
                "username":"person@example.test"
            }),
        );
        let account = &mut relay.draft.as_mut().unwrap()["accounts"][0];
        account["login_status"] = "signed_in".into();
        account["remember_password"] = true.into();
        account["password"] = "saved-password".into();
        account["session"] = json!({"cookie":"session=fixture"});
        account["resources"] = json!([{
            "id":"key-1","name":"group-a","api_name":"group-a",
            "api_base":"https://www.tken.fun/v1","key_hint":"sk-fixture",
            "enabled":true,"models":["gpt-4o"],"group_id":"group-a","group_name":"group-a"
        }]);
        account["groups"] = json!([{"id":"group-a","name":"group-a","multiplier":1.0}]);

        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station.update",
            json!({"id":station,"name":"tken","origin":"https://tken.fun"}),
        );
        let draft = relay.draft.as_ref().unwrap();
        assert_eq!(draft["stations"][0]["origin"], "https://tken.fun");
        let migrated = &draft["accounts"][0];
        assert_eq!(migrated["label"], "tken");
        assert_eq!(migrated["login_status"], "signed_in");
        assert_eq!(migrated["password"], "saved-password");
        assert_eq!(migrated["session"]["cookie"], "session=fixture");
        assert_eq!(migrated["resources"][0]["id"], "key-1");
        assert_eq!(migrated["groups"][0]["id"], "group-a");
        assert!(migrated.get("origin").is_none());

        apply(&mut relay, &config, &mut revision);
        let stored: Value = serde_json::from_str(
            &fs::read_to_string(data_path(&config, "relay-accounts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["stations"][0]["origin"], "https://tken.fun");
        assert!(stored["accounts"][0].get("origin").is_none());
        let view = snapshot(&Relay::default(), &config, revision);
        let reloaded = &view["accounts"][0];
        assert_eq!(reloaded["origin"], "https://tken.fun");
        assert_eq!(reloaded["login_status"], "signed_in");
        assert_eq!(reloaded["password_saved"], true);
        assert_eq!(reloaded["resources"][0]["id"], "key-1");
        assert_eq!(reloaded["groups"][0]["id"], "group-a");
    }

    #[test]
    fn account_update_clears_remembered_password_only_when_applied() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("router.yaml");
        let file = data_path(&config, "relay-accounts.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            serde_json::to_string_pretty(&json!({
                "version":3,
                "stations":[{"id":"station-a","name":"Relay","origin":"https://relay.example.test","type":"newapi"}],
                "accounts":[{
                    "id":"account-a","station_id":"station-a","type":"newapi","label":"Relay",
                    "username":"person@example.test","login_status":"signed_in",
                    "remember_password":true,"remember_session":true,"password":"old-password",
                    "session":{"cookie":"session=fixture"},"resources":[],"groups":[]
                }],
                "pending_credential_cleanups":[],"removed_stations":[],"removed_accounts":[]
            }))
            .unwrap(),
        )
        .unwrap();
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.update",
            json!({"id":"account-a","remember_password":false}),
        );
        let draft = &relay.draft.as_ref().unwrap()["accounts"][0];
        assert_eq!(draft["remember_password"], false);
        assert_eq!(draft["password"], "");
        assert_eq!(draft["session"]["cookie"], "session=fixture");
        assert!(fs::read_to_string(&file).unwrap().contains("old-password"));
        apply(&mut relay, &config, &mut revision);
        let persisted = fs::read_to_string(&file).unwrap();
        assert!(!persisted.contains("old-password"));
        assert!(persisted.contains("session=fixture"));
        let view = snapshot(&Relay::default(), &config, revision);
        assert_eq!(view["accounts"][0]["remember_password"], false);
        assert_eq!(view["accounts"][0]["password_saved"], false);
        assert_eq!(view["accounts"][0]["login_status"], "signed_in");
    }

    #[test]
    fn account_add_creates_deduplicates_and_persists_station_grouping() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("router.yaml");
        assert_eq!(
            station_origin_key(&json!("https://RELAY.example.test:443")).unwrap(),
            station_origin_key(&json!("https://relay.example.test")).unwrap()
        );
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.add",
            json!({
                "type":"newapi","label":"account-one",
                "origin":"https://RELAY.example.test:443/v1/",
                "station_name":"Relay A"
            }),
        );
        let draft = relay.draft.as_ref().unwrap();
        assert_eq!(draft["stations"].as_array().unwrap().len(), 1);
        assert_eq!(draft["stations"][0]["name"], "Relay A");
        assert_eq!(
            draft["stations"][0]["origin"],
            "https://RELAY.example.test:443"
        );
        assert_eq!(draft["stations"][0]["type"], "newapi");
        assert_eq!(
            draft["accounts"][0]["station_id"],
            draft["stations"][0]["id"]
        );
        assert_eq!(draft["accounts"][0]["remember_password"], false);
        assert!(draft["accounts"][0].get("origin").is_none());

        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.add",
            json!({
                "type":"newapi","label":"account-two",
                "origin":"https://relay.example.test"
            }),
        );
        let draft = relay.draft.as_ref().unwrap();
        assert_eq!(draft["stations"].as_array().unwrap().len(), 1);
        assert_eq!(draft["stations"][0]["name"], "Relay A");
        assert_eq!(draft["accounts"].as_array().unwrap().len(), 2);
        assert_eq!(
            draft["accounts"][0]["station_id"],
            draft["stations"][0]["id"]
        );
        assert_eq!(
            draft["accounts"][1]["station_id"],
            draft["stations"][0]["id"]
        );
        assert_eq!(draft["accounts"][0]["label"], "account-one");
        assert_eq!(draft["accounts"][1]["label"], "account-two");
        assert_eq!(draft["accounts"][1]["remember_password"], false);

        apply(&mut relay, &config, &mut revision);
        let stored: Value = serde_json::from_str(
            &fs::read_to_string(data_path(&config, "relay-accounts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["version"], 3);
        assert_eq!(stored["stations"].as_array().unwrap().len(), 1);
        assert_eq!(
            stored["stations"][0]["origin"],
            "https://RELAY.example.test:443"
        );
        assert_eq!(stored["accounts"].as_array().unwrap().len(), 2);
        assert!(
            stored["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .all(
                    |account| account["station_id"] == stored["stations"][0]["id"]
                        && account.get("origin").is_none()
                )
        );
        let view = snapshot(&Relay::default(), &config, revision);
        assert_eq!(view["station_count"], 1);
        assert_eq!(view["account_count"], 2);
        assert_eq!(view["stations"][0]["account_count"], 2);
        assert_eq!(
            view["accounts"][0]["origin"],
            "https://RELAY.example.test:443"
        );
        assert_eq!(
            view["accounts"][1]["origin"],
            "https://RELAY.example.test:443"
        );
    }

    #[test]
    fn account_add_uses_nested_station_fields_and_rejects_a_mismatched_selected_origin() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("router.yaml");
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.add",
            json!({
                "type":"sub2api","label":"Nested account","origin":"https://nested.example.test",
                "station":{"name":"Nested","type":"sub2api","base_url":"https://nested.example.test/v1"}
            }),
        );
        let draft = relay.draft.as_ref().unwrap();
        assert_eq!(draft["stations"].as_array().unwrap().len(), 1);
        assert_eq!(draft["stations"][0]["name"], "Nested");
        assert_eq!(
            draft["stations"][0]["origin"],
            "https://nested.example.test"
        );
        let station = draft["stations"][0]["id"].clone();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.add",
            json!({
                "type":"newapi","label":"Second","station_id":station
            }),
        );
        let draft = relay.draft.as_ref().unwrap();
        assert_eq!(draft["stations"].as_array().unwrap().len(), 1);
        assert_eq!(draft["accounts"].as_array().unwrap().len(), 2);
        assert_eq!(draft["accounts"][1]["station_id"], station);
        assert_eq!(draft["accounts"][1]["type"], "newapi");

        let before = relay.draft.clone();
        let error = relay
            .run(
                &config,
                "dispatch",
                &json!({
                    "revision":revision,
                    "action":{
                        "domain":"relay_accounts","type":"account.add",
                        "payload":{
                            "type":"sub2api","label":"Wrong site","station_id":station,
                            "origin":"https://other.example.test"
                        }
                    }
                }),
                revision,
                &[],
            )
            .unwrap_err();
        assert_eq!(error, BAD);
        assert_eq!(relay.draft, before);
    }
}

#[cfg(test)]
mod removal_preview_tests {
    use super::*;

    fn dispatch(
        relay: &mut Relay,
        config: &Path,
        revision: &mut u64,
        action: &str,
        payload: Value,
        configs: &[&Value],
    ) -> Result<Value, Failure> {
        let result = relay.run(
            config,
            "dispatch",
            &json!({
                "revision":*revision,
                "action":{"domain":"relay_accounts","type":action,"payload":payload}
            }),
            *revision,
            configs,
        )?;
        *revision = result["revision"].as_u64().unwrap();
        Ok(result)
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, Value) {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("router.yaml");
        let file = data_path(&config, "relay-accounts.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            serde_json::to_string_pretty(&json!({
                "version":3,
                "stations":[
                    {"id":"station-a","name":"Alpha","origin":"https://alpha.example.test","type":"newapi"},
                    {"id":"station-b","name":"Beta","origin":"https://beta.example.test","type":"sub2api"}
                ],
                "accounts":[
                    {"id":"account-a","station_id":"station-a","type":"newapi","label":"A","login_status":"signed_in","session":{"cookie":"session=a"},"resources":[
                        {"id":"key-a","name":"Key A","enabled":true,"group_id":"","models":[]},
                        {"id":"key-b","name":"Key B","enabled":true,"group_id":"","models":[]}
                    ],"groups":[
                        {"id":"g1","name":"Group One"},
                        {"id":"g2","name":"Group Two"}
                    ]},
                    {"id":"account-b","station_id":"station-a","type":"newapi","label":"B","login_status":"signed_in","session":{"cookie":"session=b"},"resources":[
                        {"id":"key-c","name":"Key C","enabled":true,"group_id":"","models":[]}
                    ],"groups":[
                        {"id":"g1","name":"Group One"}
                    ]},
                    {"id":"account-c","station_id":"station-b","type":"sub2api","label":"C","login_status":"signed_in","session":{"cookie":"session=c"},"resources":[
                        {"id":"key-d","name":"Key D","enabled":true,"group_id":"7","models":["model-d"],"models_observed_at":"2026-12-20T01:02:03Z","models_group_id":"7"}
                    ],"groups":[
                        {"id":"7","name":"Group Seven"},
                        {"id":"8","name":"Group Eight"}
                    ]}
                ],
                "pending_credential_cleanups":[],"removed_stations":[],"removed_accounts":[]
            }))
            .unwrap(),
        )
        .unwrap();
        let providers = json!({
            "providers":{
                "relay":{
                    "api_keys":[],
                    "x-young-router-relay-keys":{
                        "version":1,
                        "slots":[
                            {"id":"slot-a","api_key_name":"Key A","source":{"kind":"relay","station_id":"station-a","account_id":"account-a","resource_id":"key-a"}},
                            {"api_key_name":"Key B","source":{"kind":"relay","station_id":"station-a","account_id":"account-a","resource_id":"key-b"}},
                            {"id":"slot-c","api_key_name":"Key C","source":{"kind":"relay","station_id":"station-a","account_id":"account-b","resource_id":"key-c"}},
                            {"id":"slot-d","api_key_name":"Key D","source":{"kind":"relay","station_id":"station-b","account_id":"account-c","resource_id":"key-d"}}
                        ]
                    }
                }
            },
            "model_list":[
                {"model_name":"a-one","model_info":{"provider":"relay","x-young-router-provider-key-id":"slot-a"}},
                {"model_name":"a-two","model_info":{"provider":"relay","x-young-router-provider-key-id":"slot-a"}},
                {"model_name":"b-one","model_info":{"provider":"relay","api_key_name":"Key B"}},
                {"model_name":"c-one","model_info":{"provider":"relay","x-young-router-provider-key-id":"slot-c"}},
                {"model_name":"other","model_info":{"provider":"other","x-young-router-provider-key-id":"slot-a"}}
            ]
        });
        (root, config, providers)
    }

    #[test]
    fn removal_previews_report_exact_counts_and_leave_the_draft_clean() {
        let (root, config, providers) = fixture();
        let file = data_path(&config, "relay-accounts.json");
        let persisted = fs::read_to_string(&file).unwrap();
        let mut relay = Relay::default();
        let mut revision = 0;

        let station = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "relay.station.remove-preview",
            json!({"station_id":"station-a"}),
            &[&providers],
        )
        .unwrap();
        assert_eq!(
            station["details"],
            json!({
                "kind":"station_remove_preview",
                "account_count":2,
                "resource_count":3,
                "linked_model_count":4,
                "dependency_policies":["delete_models","detach","rebind"],
                "resources":[
                    {"station_id":"station-a","account_id":"account-a","resource_id":"key-a","linked_model_count":2},
                    {"station_id":"station-a","account_id":"account-a","resource_id":"key-b","linked_model_count":1},
                    {"station_id":"station-a","account_id":"account-b","resource_id":"key-c","linked_model_count":1}
                ],
                "station_id":"station-a"
            })
        );
        assert_eq!(relay.last_action, station["details"]);
        assert!(relay.draft.is_none());

        let account = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.remove_preview",
            json!({"id":"account-a"}),
            &[&providers],
        )
        .unwrap();
        assert_eq!(
            account["details"],
            json!({
                "kind":"account_remove_preview",
                "account_count":1,
                "resource_count":2,
                "linked_model_count":3,
                "dependency_policies":["delete_models","detach","rebind"],
                "resources":[
                    {"station_id":"station-a","account_id":"account-a","resource_id":"key-a","linked_model_count":2},
                    {"station_id":"station-a","account_id":"account-a","resource_id":"key-b","linked_model_count":1}
                ],
                "account_id":"account-a",
                "station_id":"station-a"
            })
        );
        assert!(relay.draft.is_none());

        let key = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "relay.api-key.delete-preview",
            json!({"id":"account-a","key_id":"key-b"}),
            &[&providers],
        )
        .unwrap();
        assert_eq!(
            key["details"],
            json!({
                "kind":"api_key_delete_preview",
                "account_id":"account-a",
                "station_id":"station-a",
                "resource_id":"key-b",
                "linked_model_count":1,
                "dependency_policies":["delete_models","rebind","detach_disabled","detach"]
            })
        );
        assert_eq!(revision, 3);
        assert!(relay.draft.is_none());
        assert_eq!(fs::read_to_string(&file).unwrap(), persisted);
        drop(root);
    }

    #[test]
    fn api_key_detach_removes_only_a_staged_delete_and_returns_policy() {
        let (_root, config, providers) = fixture();
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.delete",
            json!({"account_id":"account-a","resource_id":"key-a","dependency_policy":"detach"}),
            &[],
        )
        .unwrap();
        assert_eq!(relay.operations.len(), 1);
        relay.operations[0]["resource_id"] = json!("moved-remote-id");
        relay.operations[0]["remote_resource_id"] = json!("key-a");

        let expected = json!({
            "kind":"api_key_detach",
            "account_id":"account-a",
            "station_id":"station-a",
            "resource_id":"key-a",
            "dependency_policy":"detach",
            "resources":[{
                "station_id":"station-a",
                "account_id":"account-a",
                "resource_id":"key-a"
            }]
        });
        let detached = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "relay.api-key.detach",
            json!({"id":"account-a","key_id":"key-a"}),
            &[&providers],
        )
        .unwrap();
        assert_eq!(detached["details"], expected);
        assert_eq!(relay.last_action, expected);
        assert!(relay.operations.is_empty());
        assert!(relay.draft.is_some());

        let no_pending = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.detach",
            json!({"account_id":"account-a","resource_id":"key-a"}),
            &[&providers],
        )
        .unwrap();
        assert_eq!(no_pending["details"], expected);
        assert!(relay.operations.is_empty());
    }

    #[test]
    fn api_key_delete_cancels_a_staged_create() {
        let (_root, config, providers) = fixture();
        let mut relay = Relay::default();
        let mut revision = 0;
        let created = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.create",
            json!({"account_id":"account-a","name":"Draft key","enabled":false}),
            &[],
        )
        .unwrap();
        assert_eq!(created["details"]["kind"], "api_key_create");
        assert_eq!(relay.operations.len(), 1);
        let pending_id = relay.operations[0]["resource_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let resources = relay.draft.as_ref().unwrap()["accounts"][0]["resources"]
            .as_array()
            .unwrap();
        assert_eq!(resources.len(), 3);
        let pending = resources
            .iter()
            .find(|resource| resource["id"] == pending_id)
            .unwrap();
        assert_eq!(
            pending,
            &json!({
                "id":pending_id,
                "name":"Draft key",
                "api_name":"Draft key",
                "api_base":"https://alpha.example.test/v1",
                "key_hint":"",
                "enabled":false,
                "models":[],
                "models_observed_at":"",
                "models_group_id":"",
                "group_id":"",
                "group_name":""
            })
        );
        assert_eq!(
            relay.operations[0]["known_resource_ids"],
            json!(["key-a", "key-b"])
        );
        assert_eq!(
            remote::mutations::preview(
                &relay.draft.as_ref().unwrap()["accounts"][0],
                &relay.operations
            )
            .as_array()
            .unwrap()
            .len(),
            3
        );

        let canceled = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.delete",
            json!({
                "account_id":"account-a",
                "resource_id":pending_id,
                "dependency_policy":"detach"
            }),
            &[&providers],
        )
        .unwrap();
        assert_eq!(
            canceled["details"],
            json!({
                "kind":"api_key_delete",
                "account_id":"account-a",
                "station_id":"station-a",
                "resource_id":pending_id,
                "dependency_policy":"detach",
                "resources":[{
                    "station_id":"station-a",
                    "account_id":"account-a",
                    "resource_id":pending_id
                }]
            })
        );
        assert!(relay.operations.is_empty());
        let draft = relay.draft.as_ref().unwrap();
        assert_eq!(
            draft["accounts"][0]["resources"].as_array().unwrap().len(),
            2
        );
        assert_eq!(
            remote::mutations::preview(&draft["accounts"][0], &relay.operations),
            draft["accounts"][0]["resources"]
        );
    }

    #[test]
    fn repeated_key_mutations_merge_per_kind_and_update_the_draft_resource() {
        let (_root, config, _providers) = fixture();
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.update",
            json!({"account_id":"account-a","resource_id":"key-a","name":"First"}),
            &[],
        )
        .unwrap();
        let update_id = relay.operations[0]["id"].clone();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.update",
            json!({"account_id":"account-a","resource_id":"key-a","name":"Second"}),
            &[],
        )
        .unwrap();
        assert_eq!(relay.operations[0]["id"], update_id);

        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.set_group",
            json!({"account_id":"account-a","resource_id":"key-a","group_id":"g1"}),
            &[],
        )
        .unwrap();
        let group_id = relay.operations[1]["id"].clone();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.set_group",
            json!({"account_id":"account-a","resource_id":"key-a","group_id":"g2"}),
            &[],
        )
        .unwrap();
        assert_eq!(relay.operations[1]["id"], group_id);

        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.set_enabled",
            json!({"account_id":"account-a","resource_id":"key-a","enabled":false}),
            &[],
        )
        .unwrap();
        let enabled_id = relay.operations[2]["id"].clone();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.set_enabled",
            json!({"account_id":"account-a","resource_id":"key-a","enabled":true}),
            &[],
        )
        .unwrap();
        assert_eq!(relay.operations[2]["id"], enabled_id);

        assert_eq!(relay.operations.len(), 3);
        assert_eq!(relay.operations[0]["changes"], json!({"name":"Second"}));
        assert_eq!(relay.operations[1]["changes"], json!({"group_id":"g2"}));
        assert_eq!(relay.operations[2]["changes"], json!({"enabled":true}));
        let resource = &relay.draft.as_ref().unwrap()["accounts"][0]["resources"][0];
        assert_eq!(resource["name"], "Second");
        assert_eq!(resource["api_name"], "Second");
        assert_eq!(resource["group_id"], "g2");
        assert_eq!(resource["group_name"], "Group Two");
        assert_eq!(resource["enabled"], true);
        assert_eq!(resource["models"], json!([]));
        assert_eq!(resource["models_observed_at"], "");
        assert_eq!(resource["models_group_id"], "");
        assert_eq!(
            remote::mutations::preview(
                &relay.draft.as_ref().unwrap()["accounts"][0],
                &relay.operations
            )[0],
            *resource
        );
    }

    #[test]
    fn staged_create_materializes_and_absorbs_following_mutations() {
        let (_root, config, _providers) = fixture();
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.create",
            json!({
                "account_id":"account-a",
                "group_id":"g1",
                "enabled":false
            }),
            &[],
        )
        .unwrap();
        assert_eq!(relay.operations.len(), 1);
        let operation_id = relay.operations[0]["id"].clone();
        let pending_id = relay.operations[0]["resource_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            relay.operations[0]["changes"],
            json!({"name":"API 3","enabled":false,"group_id":"g1"})
        );
        assert_eq!(
            relay.operations[0]["known_resource_ids"],
            json!(["key-a", "key-b"])
        );
        let pending = relay.draft.as_ref().unwrap()["accounts"][0]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|resource| resource["id"] == pending_id)
            .unwrap()
            .clone();
        assert_eq!(pending["name"], "API 3");
        assert_eq!(pending["api_name"], "API 3");
        assert_eq!(pending["api_base"], "https://alpha.example.test/v1");
        assert_eq!(pending["enabled"], false);
        assert_eq!(pending["group_id"], "g1");
        assert_eq!(pending["group_name"], "Group One");

        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.update",
            json!({"account_id":"account-a","resource_id":pending_id,"name":"Final name"}),
            &[],
        )
        .unwrap();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.set_group",
            json!({"account_id":"account-a","resource_id":pending_id,"group_id":"g2"}),
            &[],
        )
        .unwrap();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.set_enabled",
            json!({"account_id":"account-a","resource_id":pending_id,"enabled":true}),
            &[],
        )
        .unwrap();

        assert_eq!(relay.operations.len(), 1);
        assert_eq!(relay.operations[0]["id"], operation_id);
        assert_eq!(relay.operations[0]["kind"], "api_key_create");
        assert_eq!(
            relay.operations[0]["changes"],
            json!({"name":"Final name","enabled":true,"group_id":"g2"})
        );
        assert_eq!(
            relay.operations[0]["known_resource_ids"],
            json!(["key-a", "key-b"])
        );
        let pending = relay.draft.as_ref().unwrap()["accounts"][0]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|resource| resource["id"] == pending_id)
            .unwrap();
        assert_eq!(pending["name"], "Final name");
        assert_eq!(pending["api_name"], "Final name");
        assert_eq!(pending["enabled"], true);
        assert_eq!(pending["group_id"], "g2");
        assert_eq!(pending["group_name"], "Group Two");
        assert_eq!(
            remote::mutations::preview(
                &relay.draft.as_ref().unwrap()["accounts"][0],
                &relay.operations
            )
            .as_array()
            .unwrap()
            .len(),
            3
        );
    }

    #[test]
    fn staged_mutations_reject_a_resource_pending_deletion() {
        let (_root, config, _providers) = fixture();
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.delete",
            json!({"account_id":"account-a","resource_id":"key-b"}),
            &[],
        )
        .unwrap();
        let draft_before = relay.draft.clone();
        let error = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.update",
            json!({"account_id":"account-a","resource_id":"key-b","name":"Blocked"}),
            &[],
        )
        .unwrap_err();
        assert_eq!(
            error,
            (
                "domain_error",
                "The selected relay API resource is pending deletion"
            )
        );
        assert_eq!(relay.draft, draft_before);
        assert_eq!(relay.operations.len(), 1);
    }

    #[test]
    fn auto_grouping_restores_a_preexisting_manual_stage_and_keeps_other_accounts() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("router.yaml");
        let file = data_path(&config, "relay-accounts.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            serde_json::to_vec(&json!({
                "version":3,
                "stations":[{
                    "id":"station-a","name":"Alpha",
                    "origin":"https://alpha.example.test","type":"newapi"
                }],
                "accounts":[
                    {
                        "id":"account-a","station_id":"station-a","type":"newapi","label":"A",
                        "login_status":"signed_in","session":{"cookie":"session=a"},
                        "auto_grouping":false,
                        "groups":[
                            {"id":"g1","name":"Group One"},
                            {"id":"g2","name":"Group Two"}
                        ],
                        "resources":[
                            {
                                "id":"key-a","name":"Old A","enabled":true,"group_id":"g1",
                                "models":["kept-a"],"models_observed_at":"2026-12-20T01:02:03Z",
                                "models_group_id":"g1"
                            },
                            {
                                "id":"key-b","name":"Orphan","enabled":false,"group_id":"gone"
                            }
                        ]
                    },
                    {
                        "id":"account-b","station_id":"station-a","type":"newapi","label":"B",
                        "login_status":"signed_in","session":{"cookie":"session=b"},
                        "auto_grouping":false,
                        "groups":[{"id":"g1","name":"Group One"}],
                        "resources":[{
                            "id":"key-c","name":"Old B","enabled":true,"group_id":"g1"
                        }]
                    }
                ],
                "pending_credential_cleanups":[],
                "removed_stations":[],
                "removed_accounts":[]
            }))
            .unwrap(),
        )
        .unwrap();
        let initial_bytes = fs::read(&file).unwrap();
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.update",
            json!({"account_id":"account-a","resource_id":"key-a","name":"Manual A"}),
            &[],
        )
        .unwrap();
        let manual_operation_id = relay.operations[0]["id"].clone();
        let baseline_resources = relay.draft.as_ref().unwrap()["accounts"][0]["resources"].clone();

        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.set_auto_grouping",
            json!({"account_id":"account-a","enabled":true}),
            &[],
        )
        .unwrap();
        assert_eq!(
            relay.draft.as_ref().unwrap()["accounts"][0]["auto_grouping"],
            true
        );
        assert_eq!(
            relay.draft.as_ref().unwrap()["accounts"][0]["resources"][0]["name"],
            "Group One"
        );
        assert_eq!(
            relay
                .operations
                .iter()
                .filter(|operation| operation["account_id"] == "account-a")
                .count(),
            3
        );

        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.update",
            json!({"account_id":"account-b","resource_id":"key-c","name":"After auto B"}),
            &[],
        )
        .unwrap();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.set_auto_grouping",
            json!({"account_id":"account-a","enabled":false}),
            &[],
        )
        .unwrap();
        assert_eq!(relay.operations.len(), 2);
        assert!(
            relay
                .operations
                .iter()
                .all(|operation| operation["kind"] != "api_key_create"
                    && operation["kind"] != "api_key_delete")
        );
        let restored_a = relay
            .operations
            .iter()
            .find(|operation| operation["account_id"] == "account-a")
            .unwrap();
        assert_eq!(restored_a["id"], manual_operation_id);
        assert_eq!(restored_a["changes"], json!({"name":"Manual A"}));
        assert_eq!(restored_a["automatic_grouping"], false);
        let retained_b = relay
            .operations
            .iter()
            .find(|operation| operation["account_id"] == "account-b")
            .unwrap();
        assert_eq!(retained_b["changes"], json!({"name":"After auto B"}));

        let account_a = &relay.draft.as_ref().unwrap()["accounts"][0];
        assert_eq!(account_a["auto_grouping"], false);
        assert_eq!(account_a["resources"], baseline_resources);
        assert_eq!(account_a["resources"][1]["name"], "Orphan");
        assert_eq!(
            relay.draft.as_ref().unwrap()["accounts"][1]["resources"][0]["name"],
            "After auto B"
        );
        assert!(relay.auto_grouping_baselines.is_empty());
        assert_eq!(fs::read(&file).unwrap(), initial_bytes);
    }

    #[test]
    fn api_key_delete_reuses_a_staged_delete_and_rejects_one_already_started() {
        let (_root, config, _providers) = fixture();
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.delete",
            json!({"account_id":"account-a","resource_id":"key-a","dependency_policy":"detach"}),
            &[],
        )
        .unwrap();
        let operation_id = relay.operations[0]["id"].clone();
        assert_eq!(relay.operations[0]["changes"], json!({"group_id":""}));

        let repeated = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.delete",
            json!({"account_id":"account-a","resource_id":"key-a","dependency_policy":"rebind"}),
            &[],
        )
        .unwrap();
        assert_eq!(repeated["details"]["dependency_policy"], "rebind");
        assert_eq!(relay.operations.len(), 1);
        assert_eq!(relay.operations[0]["id"], operation_id);
        assert_eq!(relay.operations[0]["dependency_policy"], "rebind");
        assert_eq!(relay.operations[0]["changes"], json!({"group_id":""}));

        relay.operations[0]["state"] = "remote_applied".into();
        let error = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.delete",
            json!({"account_id":"account-a","resource_id":"key-a"}),
            &[],
        )
        .unwrap_err();
        assert_eq!(
            error,
            (
                "domain_error",
                "The selected relay API resource is already being deleted"
            )
        );
        assert_eq!(relay.operations.len(), 1);
        assert_eq!(relay.operations[0]["dependency_policy"], "rebind");
    }

    #[test]
    fn first_api_key_delete_discards_other_staged_edits_for_that_resource() {
        let (_root, config, _providers) = fixture();
        let mut relay = Relay::default();
        let mut revision = 0;
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.update",
            json!({"account_id":"account-c","resource_id":"key-d","name":"Renamed"}),
            &[],
        )
        .unwrap();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.set_enabled",
            json!({"account_id":"account-c","resource_id":"key-d","enabled":false}),
            &[],
        )
        .unwrap();
        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.update",
            json!({"account_id":"account-a","resource_id":"key-a","name":"Other"}),
            &[],
        )
        .unwrap();
        assert_eq!(relay.operations.len(), 3);

        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.delete",
            json!({
                "account_id":"account-c",
                "resource_id":"key-d",
                "dependency_policy":"detach_disabled"
            }),
            &[],
        )
        .unwrap();
        assert_eq!(relay.operations.len(), 2);
        assert!(relay.operations.iter().any(|operation| {
            operation["account_id"] == "account-a"
                && operation["resource_id"] == "key-a"
                && operation["kind"] == "api_key_update"
        }));
        let delete = relay
            .operations
            .iter()
            .find(|operation| operation["kind"] == "api_key_delete")
            .unwrap();
        assert_eq!(delete["account_id"], "account-c");
        assert_eq!(delete["resource_id"], "key-d");
        assert_eq!(delete["dependency_policy"], "detach_disabled");
        assert_eq!(delete["changes"], json!({"group_id":"7"}));
    }

    #[test]
    fn removals_report_policy_resources_and_discard_their_pending_operations() {
        let (_root, config, providers) = fixture();
        let mut relay = Relay::default();
        let mut revision = 0;

        let staged = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.delete",
            json!({"account_id":"account-a","resource_id":"key-a"}),
            &[&providers],
        )
        .unwrap();
        assert_eq!(
            staged["details"],
            json!({
                "kind":"api_key_delete",
                "account_id":"account-a",
                "station_id":"station-a",
                "resource_id":"key-a",
                "dependency_policy":"delete_models",
                "resources":[{
                    "station_id":"station-a",
                    "account_id":"account-a",
                    "resource_id":"key-a"
                }]
            })
        );
        assert_eq!(relay.operations.len(), 1);

        let removed = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account.delete",
            json!({"id":"account-a","policy":"detach-disabled"}),
            &[&providers],
        )
        .unwrap();
        assert_eq!(
            removed["details"],
            json!({
                "kind":"account_remove",
                "account_id":"account-a",
                "station_id":"station-a",
                "dependency_policy":"detach_disabled",
                "resources":[
                    {"station_id":"station-a","account_id":"account-a","resource_id":"key-a"},
                    {"station_id":"station-a","account_id":"account-a","resource_id":"key-b"}
                ]
            })
        );
        assert!(relay.operations.is_empty());
        assert!(
            !rows(relay.draft.as_ref().unwrap(), "accounts")
                .iter()
                .any(|account| account["id"] == "account-a")
        );

        dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.delete",
            json!({"account_id":"account-c","resource_id":"key-d"}),
            &[&providers],
        )
        .unwrap();
        let removed_station = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station.delete",
            json!({"id":"station-b","dependency_policy":"detach"}),
            &[&providers],
        )
        .unwrap();
        assert_eq!(
            removed_station["details"],
            json!({
                "kind":"station_remove",
                "station_id":"station-b",
                "account_ids":["account-c"],
                "dependency_policy":"detach",
                "resources":[{
                    "station_id":"station-b",
                    "account_id":"account-c",
                    "resource_id":"key-d"
                }]
            })
        );
        assert!(relay.operations.is_empty());
        let draft = relay.draft.as_ref().unwrap();
        assert!(
            !rows(draft, "stations")
                .iter()
                .any(|station| station["id"] == "station-b")
        );
        assert!(
            rows(draft, "pending_credential_cleanups")
                .iter()
                .any(|cleanup| cleanup["account_id"] == "account-c")
        );
    }

    #[test]
    fn removal_preview_and_detach_errors_match_the_relay_domain() {
        let (_root, config, _providers) = fixture();
        let mut relay = Relay::default();
        let mut revision = 0;
        let error = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station_remove_preview",
            json!({"id":"bad id"}),
            &[],
        )
        .unwrap_err();
        assert_eq!(error, ("domain_error", "Relay station is invalid"));
        let error = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station_remove",
            json!({"id":"bad id"}),
            &[],
        )
        .unwrap_err();
        assert_eq!(error, ("domain_error", "Relay station is invalid"));
        let error = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "account_remove",
            json!({"id":"missing"}),
            &[],
        )
        .unwrap_err();
        assert_eq!(error, ("domain_error", "Relay account is unavailable"));
        let error = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station_remove_preview",
            json!({"id":"missing"}),
            &[],
        )
        .unwrap_err();
        assert_eq!(error, ("domain_error", "Relay station is unavailable"));
        let error = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "relay_account_remove_preview",
            json!({"id":"missing"}),
            &[],
        )
        .unwrap_err();
        assert_eq!(error, ("domain_error", "Relay account is unavailable"));
        let error = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "relay_api_key_delete_preview",
            json!({"account_id":"account-a","resource_id":"missing"}),
            &[],
        )
        .unwrap_err();
        assert_eq!(
            error,
            (
                "domain_error",
                "The selected relay API resource is unavailable"
            )
        );

        let stored = fs::read_to_string(data_path(&config, "relay-accounts.json")).unwrap();
        let mut automatic = parse(Some(stored.as_str())).unwrap();
        automatic["accounts"][0]["auto_grouping"] = true.into();
        let mut no_operations = vec![];
        let error = detach_api_key(
            &automatic,
            &mut no_operations,
            &json!({"account_id":"account-a","resource_id":"key-a"}),
        )
        .unwrap_err();
        assert_eq!(
            error,
            (
                "domain_error",
                "Relay API keys are managed by automatic grouping"
            )
        );
        automatic["accounts"][0]["auto_grouping"] = false.into();
        let mut started = vec![json!({
            "kind":"api_key_delete",
            "account_id":"account-a",
            "station_id":"station-a",
            "resource_id":"key-a",
            "state":"remote_applied"
        })];
        let error = detach_api_key(
            &automatic,
            &mut started,
            &json!({"account_id":"account-a","resource_id":"key-a"}),
        )
        .unwrap_err();
        assert_eq!(
            error,
            (
                "domain_error",
                "The remote relay API key deletion has already started"
            )
        );

        let missing_resource_with_bad_policy = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "api_key.delete",
            json!({
                "account_id":"account-a","resource_id":"missing","dependency_policy":"invalid"
            }),
            &[],
        )
        .unwrap_err();
        assert_eq!(missing_resource_with_bad_policy, BAD);

        let error = dispatch(
            &mut relay,
            &config,
            &mut revision,
            "station_remove",
            json!({"id":"station-b","dependency_policy":"invalid"}),
            &[],
        )
        .unwrap_err();
        assert_eq!(
            error,
            ("domain_error", "Relay dependency policy is invalid")
        );
    }
}

#[cfg(test)]
mod storage_migration_tests {
    use super::*;

    fn seed(root: &tempfile::TempDir, document: Value) -> (PathBuf, PathBuf) {
        let config = root.path().join("router.yaml");
        let file = data_path(&config, "relay-accounts.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, serde_json::to_string(&document).unwrap()).unwrap();
        (config, file)
    }

    fn stored(file: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
    }

    #[test]
    fn legacy_v1_accounts_migrate_to_one_station_and_are_written_as_v3() {
        let root = tempfile::tempdir().unwrap();
        let (config, file) = seed(
            &root,
            json!({
                "version":1,
                "accounts":[
                    {"id":"account-a","type":"newapi","label":"Relay","origin":"https://relay.example.test/v1"},
                    {"id":"account-b","type":"newapi","label":"Relay","origin":"https://RELAY.example.test:443"}
                ],
                "pending_credential_cleanups":[{
                    "account_id":" deleted-account ",
                    "label":" Deleted Relay ",
                    "kind":"credentials",
                    "ignored":"field"
                }]
            }),
        );
        let mut relay = Relay::default();
        relay.recover(&config).unwrap();

        let migrated = stored(&file);
        assert_eq!(migrated["version"], 3);
        assert_eq!(migrated["stations"].as_array().unwrap().len(), 1);
        assert_eq!(migrated["stations"][0]["name"], "Relay");
        assert_eq!(
            migrated["stations"][0]["origin"],
            "https://relay.example.test"
        );
        assert_eq!(migrated["stations"][0]["type"], "newapi");
        let station_id = migrated["stations"][0]["id"].as_str().unwrap();
        assert!(station_id.starts_with("station-"));
        let accounts = migrated["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0]["station_id"], station_id);
        assert_eq!(accounts[1]["station_id"], station_id);
        assert!(
            accounts
                .iter()
                .all(|account| account.get("origin").is_none())
        );
        assert_eq!(accounts[0]["login_status"], "unknown");
        assert_eq!(accounts[0]["resources"], json!([]));
        assert_eq!(
            migrated["pending_credential_cleanups"],
            json!([{
                "account_id":"deleted-account",
                "label":"Deleted Relay",
                "kind":"credentials"
            }])
        );

        let mut projected = json!({"snapshot":{}});
        relay
            .project(
                &config,
                "snapshot",
                &mut projected,
                0,
                None,
                None,
                &crate::runtime::Runtime::open(config.parent().unwrap()).unwrap(),
            )
            .unwrap();
        let view = &projected["snapshot"]["relay_accounts"];
        assert_eq!(view["station_count"], 1);
        assert_eq!(view["account_count"], 2);
        assert_eq!(view["accounts"][0]["station_id"], station_id);
        assert_eq!(view["accounts"][1]["station_id"], station_id);
        assert_eq!(view["accounts"][0]["origin"], "https://relay.example.test");
        assert_eq!(
            view["pending_cleanups"],
            json!([{
                "account_id":"deleted-account",
                "label":"Deleted Relay",
                "kind":"credentials"
            }])
        );
    }

    #[test]
    fn migrated_legacy_resources_are_written_in_canonical_form() {
        let root = tempfile::tempdir().unwrap();
        let (config, file) = seed(
            &root,
            json!({
                "version":1,
                "accounts":[{
                    "id":"account-a",
                    "type":"newapi",
                    "label":"Relay",
                    "origin":"https://relay.example.test/v1",
                    "resources":[{
                        "id":"legacy-key",
                        "name":" Legacy ",
                        "api_base":"https://Relay.Example.test/dashboard/v1/",
                        "key_hint":"",
                        "enabled":false,
                        "models":[{"id":" model-a "},{"name":"model-a"},{"model":"model-b"}],
                        "models_observed_at":"",
                        "models_group_id":7,
                        "group_id":7,
                        "group_name":"",
                        "unknown":"drop"
                    }]
                }],
                "pending_credential_cleanups":[]
            }),
        );
        let mut relay = Relay::default();
        relay.recover(&config).unwrap();
        let migrated = stored(&file);
        assert_eq!(migrated["version"], 3);
        assert_eq!(
            migrated["accounts"][0]["resources"],
            json!([{
                "id":"legacy-key",
                "name":"Legacy",
                "api_name":"Legacy",
                "api_base":"https://Relay.Example.test/v1",
                "key_hint":"",
                "enabled":false,
                "models":["model-a","model-b"],
                "models_observed_at":"",
                "models_group_id":"7",
                "group_id":"7",
                "group_name":"7"
            }])
        );
    }

    #[test]
    fn duplicate_stations_alias_accounts_and_only_url_shaped_labels_are_repaired() {
        let root = tempfile::tempdir().unwrap();
        let (config, file) = seed(
            &root,
            json!({
                "version":3,
                "stations":[
                    {"id":"station-first","name":"First","origin":"https://www.Example.test/v1","type":"newapi"},
                    {"id":"station-dup","name":"Dup","origin":"https://example.test:443","type":"newapi"},
                    {"id":"station-other","name":"Other","origin":"https://other.test","type":"sub2api"}
                ],
                "accounts":[
                    {"id":"account-dup","station_id":"station-dup","type":"newapi","label":"https://example.test","username":"a"},
                    {"id":"account-origin","type":"newapi","label":"https://www.example.test","origin":"https://EXAMPLE.test:443","username":"b"},
                    {"id":"account-other","station_id":"station-other","type":"sub2api","label":"Work account","username":"c"}
                ],
                "removed_stations":[
                    {"id":"station-first"},
                    {"id":"station-dup"},
                    {"id":"station-dup"}
                ],
                "removed_accounts":[]
            }),
        );
        let mut relay = Relay::default();
        relay.recover(&config).unwrap();

        let migrated = stored(&file);
        assert_eq!(migrated["version"], 3);
        let stations = migrated["stations"].as_array().unwrap();
        assert_eq!(stations.len(), 2);
        assert_eq!(stations[0]["id"], "station-first");
        assert_eq!(stations[0]["name"], "First");
        assert_eq!(stations[1]["id"], "station-other");
        let accounts = migrated["accounts"].as_array().unwrap();
        assert_eq!(accounts[0]["station_id"], "station-first");
        assert_eq!(accounts[0]["label"], "First");
        assert_eq!(accounts[1]["station_id"], "station-first");
        assert_eq!(accounts[1]["label"], "First");
        assert_eq!(accounts[2]["station_id"], "station-other");
        assert_eq!(accounts[2]["label"], "Work account");
        assert!(
            accounts
                .iter()
                .all(|account| account.get("origin").is_none()
                    && account.get("base_url").is_none())
        );
        assert_eq!(
            migrated["removed_stations"],
            json!([{"id":"station-dup","removed_at":migrated["removed_stations"][0]["removed_at"]}])
        );
    }

    #[test]
    fn current_v3_storage_is_left_byte_for_byte_unchanged_when_no_migration_is_needed() {
        let root = tempfile::tempdir().unwrap();
        let (config, file) = seed(
            &root,
            json!({
                "version":3,
                "stations":[{"id":"s","name":"Site","origin":"https://site.test","type":"newapi"}],
                "accounts":[{"id":"a","station_id":"s","type":"newapi","label":"A"}],
                "pending_credential_cleanups":[],
                "removed_stations":[],
                "removed_accounts":[]
            }),
        );
        let before = fs::read(&file).unwrap();
        let mut relay = Relay::default();
        relay.recover(&config).unwrap();
        assert_eq!(fs::read(&file).unwrap(), before);
        let raw = fs::read_to_string(&file).unwrap();
        let parsed = parse(Some(raw.as_str())).unwrap();
        assert_eq!(parsed["version"], 3);
    }

    #[test]
    fn pending_cleanups_are_normalized_without_marking_current_storage_for_rewrite() {
        let (document, migrated) = decode_storage(json!({
            "version":3,
            "stations":[],
            "accounts":[],
            "pending_credential_cleanups":[{
                "account_id":" deleted-account ",
                "label":" Deleted Relay ",
                "kind":"credentials",
                "ignored":"field"
            }],
            "removed_stations":[],
            "removed_accounts":[]
        }))
        .unwrap();
        assert!(!migrated);
        assert_eq!(
            document["pending_credential_cleanups"],
            json!([{
                "account_id":"deleted-account",
                "label":"Deleted Relay",
                "kind":"credentials"
            }])
        );
    }

    #[test]
    fn pending_cleanups_reject_invalid_fields_duplicates_and_live_owners() {
        let document = |cleanups: Value, accounts: Value| {
            json!({
                "version":3,
                "stations":[{
                    "id":"station-a","name":"Site","origin":"https://site.test","type":"newapi"
                }],
                "accounts":accounts,
                "pending_credential_cleanups":cleanups,
                "removed_stations":[],
                "removed_accounts":[]
            })
        };
        let active_account = json!([{
            "id":"active-account","station_id":"station-a","type":"newapi","label":"Active"
        }]);
        let invalid = [
            document(json!(["not-an-object"]), json!([])),
            document(
                json!([{"account_id":"ok","label":"Label","kind":"session"}]),
                json!([]),
            ),
            document(
                json!([{"account_id":"bad id","label":"Label","kind":"credentials"}]),
                json!([]),
            ),
            document(
                json!([{"account_id":"ok","label":"   ","kind":"credentials"}]),
                json!([]),
            ),
            document(
                json!([{"account_id":"ok","label":"x".repeat(161),"kind":"credentials"}]),
                json!([]),
            ),
            document(
                json!([
                    {"account_id":" ok ","label":"One","kind":"credentials"},
                    {"account_id":"ok","label":"Two","kind":"credentials"}
                ]),
                json!([]),
            ),
            document(
                json!([{"account_id":"active-account","label":"Active","kind":"credentials"}]),
                active_account,
            ),
            document(
                Value::Array(
                    (0..65)
                        .map(|index| {
                            json!({
                                "account_id":format!("deleted-{index}"),
                                "label":"Deleted",
                                "kind":"credentials"
                            })
                        })
                        .collect(),
                ),
                json!([]),
            ),
            document(Value::Null, json!([])),
        ];
        for case in invalid {
            assert_eq!(decode_storage(case), Err(IO));
        }
    }

    #[test]
    fn account_resources_are_fully_cleaned_without_marking_canonical_storage_dirty() {
        let (document, migrated) = decode_storage(json!({
            "version":3,
            "stations":[{
                "id":"station-a","name":"Site","origin":"https://site.test","type":"newapi"
            }],
            "accounts":[{
                "id":"account-a","station_id":"station-a","type":"newapi","label":"A",
                "resources":[
                    {
                        "id":" newapi-7 ",
                        "name":"  Key Seven  ",
                        "api_name":"ignored",
                        "api_base":"HTTPS://Relay.Example.test:443/dashboard/v1/",
                        "key_hint":" sk-hint ",
                        "key":"secret-remove",
                        "enabled":"false",
                        "models":{
                            "data":{
                                "models":[
                                    {"id":" gpt-4o "},
                                    {"name":"gpt-4o"},
                                    {"model":"o3"},
                                    {"id":"bad\n"},
                                    {"id":"x".repeat(257)}
                                ]
                            }
                        },
                        "models_observed_at":"2026-12-20T09:02:03.987+08:00",
                        "models_group_id":8,
                        "group_id":7,
                        "group_name":"",
                        "extra":"drop"
                    },
                    {
                        "id":"newapi-9",
                        "models":"not-a-list",
                        "api_base":"",
                        "key_name":"Key Nine",
                        "key_hint":"   ",
                        "enabled":0,
                        "models_group_id":true,
                        "group_name":"ignored"
                    }
                ]
            }],
            "pending_credential_cleanups":[],
            "removed_stations":[],
            "removed_accounts":[]
        }))
        .unwrap();
        assert!(!migrated);
        assert_eq!(
            document["accounts"][0]["resources"],
            json!([
                {
                    "id":"newapi-7",
                    "name":"Key Seven",
                    "api_name":"Key Seven",
                    "api_base":"https://Relay.Example.test:443/v1",
                    "key_hint":"sk-hint",
                    "enabled":true,
                    "models":["gpt-4o","o3","bad"],
                    "models_observed_at":"2026-12-20T01:02:03Z",
                    "models_group_id":"8",
                    "group_id":"7",
                    "group_name":"7"
                },
                {
                    "id":"newapi-9",
                    "name":"Key Nine",
                    "api_name":"Key Nine",
                    "api_base":"",
                    "key_hint":"Key Nine",
                    "enabled":true,
                    "models":[],
                    "models_observed_at":"",
                    "models_group_id":"",
                    "group_id":"",
                    "group_name":""
                }
            ])
        );
    }

    #[test]
    fn account_resources_reject_invalid_lists_identities_and_metadata() {
        let document = |resources: Value| {
            json!({
                "version":3,
                "stations":[{
                    "id":"station-a","name":"Site","origin":"https://site.test","type":"newapi"
                }],
                "accounts":[{
                    "id":"account-a","station_id":"station-a","type":"newapi",
                    "label":"A","resources":resources
                }],
                "pending_credential_cleanups":[],
                "removed_stations":[],
                "removed_accounts":[]
            })
        };
        let resource = |patch: Value| {
            let mut value = json!({"id":"newapi-1","name":"Key"});
            value
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            value
        };
        let invalid = [
            document(json!({"id":"not-a-list"})),
            document(Value::Array(
                (0..257)
                    .map(|index| json!({"id":format!("newapi-{index}"),"name":"Key"}))
                    .collect(),
            )),
            document(json!(["not-an-object"])),
            document(json!([
                {"id":" newapi-1 ","name":"First"},
                {"id":"newapi-1","name":"Duplicate"}
            ])),
            document(json!([resource(json!({"id":""}))])),
            document(json!([resource(json!({"id":"bad id"}))])),
            document(json!([resource(json!({"id":"x".repeat(129)}))])),
            document(json!([resource(json!({"name":"x".repeat(161)}))])),
            document(json!([resource(json!({"name":"bad\nname"}))])),
            document(json!([resource(json!({"api_base":1}))])),
            document(json!([resource(
                json!({"api_base":"http://remote.example.test"})
            )])),
            document(json!([resource(
                json!({"api_base":"https://example.test?x=1"})
            )])),
            document(json!([resource(json!({"api_base":" "}))])),
            document(json!([resource(json!({"group_id":"x".repeat(161)}))])),
            document(json!([resource(json!({"group_id":"bad\nid"}))])),
            document(json!([resource(
                json!({"group_id":"7","group_name":"x".repeat(161)})
            )])),
            document(json!([resource(json!({"models_group_id":"bad\nid"}))])),
        ];
        for case in invalid {
            assert_eq!(decode_storage(case), Err(IO));
        }
    }

    #[test]
    fn private_account_cleans_session_groups_and_observation_maps() {
        let raw = json!({
            "id":" account-a ",
            "station_id":" station-a ",
            "type":"sub2api",
            "label":"  Relay  ",
            "origin":"HTTPS://Relay.Example.test:443/dashboard/v1/",
            "username":"  person  ",
            "login_status":"not-a-state",
            "resource_status":"not-a-state",
            "resource_error":"not-an-error",
            "remember_password":true,
            "password":"  saved-password  ",
            "remember_session":"yes",
            "auto_grouping":1,
            "auto_login_unconfirmed":true,
            "session":{
                "cookie":"  session=abc  ",
                "access_token":"  ",
                "refresh_token":"  refresh  "
            },
            "balance":12,
            "balance_observed_at":"2026-12-20T09:02:03.987+08:00",
            "last_updated_at":"2026-12-20 01:02:03Z",
            "login_observed_at":"2026-12-19T23:59:59-0200",
            "session_issued_at":"2026-12-20T09:02:03.123456789+08:00",
            "session_limit_at":"2026-12-20 01:02:03.1Z",
            "user_id":42,
            "resources":[{
                "id":"sub2api-7","name":" Key ","group_id":7,"group_name":"",
                "models":["gpt-test"],"models_observed_at":"2026-12-20T09:02:03.9+08:00",
                "models_group_id":8,"api_base":"https://relay.example.test/v1"
            }],
            "resource_keys":{
                " key-a ":"  sk-value  ",
                "   ":"ignored",
                "key-empty":"   ",
                "key-newline":"bad\nvalue",
                "key-long":"x".repeat(4097)
            },
            "station_resource_names":{
                " key-a ":"  Station Key  ",
                "key-empty":" ",
                "key-long":"x".repeat(161)
            },
            "station_resource_groups":{
                " key-a ":" 7 ",
                "key-int":8,
                "key-bool":true,
                "key-float":1.5,
                "key-empty":"   "
            },
            "groups":[
                {"id":7,"name":" Seven ","rate_multiplier":"0.75"},
                {"group_id":" 8 ","group_name":"Eight","ratio":0},
                {"id":" 9 ","name":"","multiplier":-1},
                {"id":10,"name":"Ten","rate_multiplier":true},
                {"id":"11","name":"Eleven","rate_multiplier":"NaN"}
            ]
        });
        let account = reloaded_account(&raw).unwrap();
        assert_eq!(
            account,
            json!({
                "id":"account-a",
                "station_id":"station-a",
                "type":"sub2api",
                "label":"Relay",
                "origin":"https://Relay.Example.test:443",
                "username":"person",
                "login_status":"unknown",
                "remember_password":true,
                "remember_session":true,
                "auto_grouping":false,
                "password":"saved-password",
                "session":{
                    "cookie":"session=abc",
                    "access_token":"",
                    "refresh_token":"refresh"
                },
                "balance":12.0,
                "balance_observed_at":"2026-12-20T01:02:03Z",
                "last_updated_at":"2026-12-20T01:02:03Z",
                "login_observed_at":"2026-12-20T01:59:59Z",
                "session_issued_at":"2026-12-20T01:02:03.123456Z",
                "session_limit_at":"2026-12-20T01:02:03.100000Z",
                "auto_login_unconfirmed":true,
                "user_id":"42",
                "resource_status":"idle",
                "resource_error":"none",
                "resources":[{
                    "id":"sub2api-7",
                    "name":"Key",
                    "api_name":"Key",
                    "api_base":"https://relay.example.test/v1",
                    "key_hint":"",
                    "enabled":true,
                    "models":["gpt-test"],
                    "models_observed_at":"2026-12-20T01:02:03Z",
                    "models_group_id":"8",
                    "group_id":"7",
                    "group_name":"7"
                }],
                "resource_keys":{" key-a ":"  sk-value  "},
                "station_resource_names":{" key-a ":"  Station Key  "},
                "station_resource_groups":{" key-a ":"7","key-int":"8"},
                "groups":[
                    {"id":"7","name":"Seven","multiplier":0.75},
                    {"id":"8","name":"Eight","multiplier":0.0},
                    {"id":"9","name":"9"},
                    {"id":"10","name":"Ten"},
                    {"id":"11","name":"Eleven"}
                ]
            })
        );
    }

    #[test]
    fn private_account_rejects_invalid_required_fields_and_collections() {
        let base = || {
            json!({
                "id":"account-a",
                "station_id":"station-a",
                "type":"newapi",
                "label":"Relay"
            })
        };
        let with = |patch: Value| {
            let mut value = base();
            value
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            value
        };
        let invalid = [
            with(json!({"type":"other"})),
            with(json!({"label":Value::Null})),
            with(json!({"label":"Relay\nOther"})),
            with(json!({"label":"x".repeat(161)})),
            with(json!({"username":"x".repeat(321)})),
            with(json!({"remember_password":true,"password":"x".repeat(4097)})),
            with(json!({"station_id":"   "})),
            with(json!({"origin":"http://remote.example.test"})),
            with(json!({"session":[]})),
            with(json!({"session":{"token":"unknown"}})),
            with(json!({"session":{"cookie":"bad\nvalue"}})),
            with(json!({"session":{"refresh_token":"x".repeat(32769)}})),
            with(json!({"balance":true})),
            with(json!({"balance":"12"})),
            with(json!({"groups":"not-a-list"})),
            with(json!({"groups":["not-an-object"]})),
            with(json!({"groups":[{"id":"g","name":"One"},{"id":" g ","name":"Dup"}]})),
            with(json!({"groups":[{"id":"   ","name":"Blank"}]})),
            with(json!({"groups":[{"id":"g","name":"bad\nname"}]})),
            with(json!({"groups":[{"id":"g","name":"x".repeat(161)}]})),
            with(
                json!({"groups":(0..257).map(|index| json!({"id":format!("g-{index}"),"name":"Group"})).collect::<Vec<_>>()}),
            ),
        ];
        for case in invalid {
            assert_eq!(reloaded_account(&case), Err(IO), "{case}");
        }
        let ignored_password = with(json!({
            "remember_password":false,
            "password":"bad\npassword"
        }));
        assert_eq!(reloaded_account(&ignored_password).unwrap()["password"], "");
        let invalid_timestamps = reloaded_account(&with(json!({
            "last_updated_at":"2026-12-20T01:02:03z",
            "session_issued_at":"2026-12-20T01:02:03",
            "session_limit_at":42
        })))
        .unwrap();
        assert_eq!(invalid_timestamps["last_updated_at"], "");
        assert_eq!(invalid_timestamps["session_issued_at"], "");
        assert_eq!(invalid_timestamps["session_limit_at"], "");
    }

    #[test]
    fn signed_in_requires_a_usable_remembered_session() {
        let base = |session: Value, remember_session: Value| {
            json!({
                "id":"account-a",
                "station_id":"station-a",
                "type":"newapi",
                "label":"Relay",
                "login_status":"signed_in",
                "login_observed_at":"2026-12-20T01:02:03.123Z",
                "remember_session":remember_session,
                "session":session
            })
        };
        for raw in [
            base(json!({}), json!(true)),
            base(json!({"refresh_token":"refresh-only"}), json!(true)),
            base(json!({"cookie":"session=abc"}), json!(false)),
        ] {
            let account = reloaded_account(&raw).unwrap();
            assert_eq!(account["login_status"], "unknown");
            assert_eq!(account["login_observed_at"], "");
            assert_eq!(account["session"], json!({}));
        }
        let account = reloaded_account(&base(
            json!({"cookie":"session=abc","refresh_token":"refresh"}),
            json!(0),
        ))
        .unwrap();
        assert_eq!(account["login_status"], "signed_in");
        assert_eq!(account["login_observed_at"], "2026-12-20T01:02:03Z");
        assert_eq!(account["remember_session"], true);
        assert_eq!(
            account["session"],
            json!({"cookie":"session=abc","access_token":"","refresh_token":"refresh"})
        );
    }

    #[test]
    fn durable_document_drops_memory_only_and_unknown_account_fields() {
        let document = json!({
            "version":3,
            "stations":[{"id":"s","name":"Site","origin":"https://site.test","type":"newapi"}],
            "accounts":[{
                "id":"a","station_id":"s","type":"newapi","label":"A",
                "origin":"https://site.test",
                "station_resource_names":{"key":"Station name"},
                "groups_available":true,
                "unknown":"drop"
            }],
            "pending_credential_cleanups":[],
            "removed_stations":[],
            "removed_accounts":[],
            "unknown_top_level":true
        });
        let stored = durable_document(&document);
        assert!(stored.get("unknown_top_level").is_none());
        let account = stored["accounts"][0].as_object().unwrap();
        assert!(account.get("origin").is_none());
        assert!(account.get("station_resource_names").is_none());
        assert!(account.get("groups_available").is_none());
        assert!(account.get("unknown").is_none());
        assert_eq!(account["id"], "a");
        assert_eq!(account["label"], "A");
    }
}
