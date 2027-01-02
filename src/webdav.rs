mod http;
pub(crate) mod merge;
pub(crate) mod recovery;
pub(crate) mod tasks;
use crate::config::{Config, save};
use anyhow::{Context, Result, ensure};
use chrono::{SecondsFormat, Utc};
use reqwest::Url;
use serde::Deserialize;
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
const LIMIT: usize = 16 * 1024 * 1024;
const MANIFEST_LIMIT: usize = 64 * 1024;
const DIGESTS_LIMIT: usize = 64 * 1024;
const DEFAULT_RESPONSE_LIMIT: usize = 4 * 1024;
const DEFAULT_REMOTE_NAME: &str = "young-router-config.json";
const LEGACY_REMOTE_NAMES: [&str; 1] = ["litellm-config.json"];
const INCOMPATIBLE_BUNDLE_CODE: &str = "webdav_sync_incompatible";
const NAMES: [&str; 3] = [
    "config.yaml",
    "config.disabled-models.yaml",
    "relay-accounts.json",
];
type Documents = BTreeMap<String, String>;
type Digests = BTreeMap<String, Option<String>>;

struct StrictJson(Value);

impl<'de> Deserialize<'de> for StrictJson {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StrictVisitor;

        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictJson;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("strict JSON")
            }

            fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson(Value::Bool(value)))
            }

            fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson(Value::Number(value.into())))
            }

            fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson(Value::Number(value.into())))
            }

            fn visit_f64<E>(self, value: f64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(|value| StrictJson(Value::Number(value)))
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson(Value::String(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson(Value::String(value)))
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson(Value::Null))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson(Value::Null))
            }

            fn visit_some<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                StrictJson::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut values: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut result = Vec::new();
                while let Some(value) = values.next_element::<StrictJson>()? {
                    result.push(value.0);
                }
                Ok(StrictJson(Value::Array(result)))
            }

            fn visit_map<A>(self, mut values: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut result = serde_json::Map::new();
                let mut seen = BTreeSet::new();
                while let Some(key) = values.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate JSON key: {key}"
                        )));
                    }
                    result.insert(key, values.next_value::<StrictJson>()?.0);
                }
                Ok(StrictJson(Value::Object(result)))
            }
        }

        deserializer.deserialize_any(StrictVisitor)
    }
}

#[cfg(test)]
mod host_task_sidecar_tests {
    use super::*;
    use axum::{
        Router,
        body::Bytes,
        extract::State,
        http::{Method, StatusCode},
    };
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Dav(Arc<Mutex<BTreeMap<String, Vec<u8>>>>);

    async fn route(
        State(dav): State<Dav>,
        method: Method,
        uri: axum::http::Uri,
        body: Bytes,
    ) -> (StatusCode, Bytes) {
        let path = uri.path().to_owned();
        match method.as_str() {
            "PUT" => {
                dav.0.lock().unwrap().insert(path, body.to_vec());
                (StatusCode::CREATED, Bytes::new())
            }
            "PROPFIND" => {
                let files = dav
                    .0
                    .lock()
                    .unwrap()
                    .keys()
                    .map(|name| format!("<d:response><d:href>{name}</d:href></d:response>"))
                    .collect::<String>();
                (
                    StatusCode::MULTI_STATUS,
                    Bytes::from(format!(
                        r#"<d:multistatus xmlns:d="DAV:">{files}</d:multistatus>"#
                    )),
                )
            }
            "GET" => match dav.0.lock().unwrap().get(&path).cloned() {
                Some(bytes) => (StatusCode::OK, Bytes::from(bytes)),
                None => (StatusCode::NOT_FOUND, Bytes::new()),
            },
            _ => (StatusCode::METHOD_NOT_ALLOWED, Bytes::new()),
        }
    }

    #[tokio::test]
    async fn task_status_sidecar_roundtrips_without_executable_paths() {
        let dav = Dav::default();
        let app = Router::new()
            .fallback(axum::routing::any(route))
            .with_state(dav.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("webdav-sync.enabled"), "1").unwrap();
        fs::write(
            dir.path().join("webdav-sync.json"),
            json!({"url":format!("http://{address}/dav/config.json"),"sync_interval_minutes":2})
                .to_string(),
        )
        .unwrap();
        let client = tasks::Dav::open(&runtime).unwrap();
        let rows = vec![
            json!({"kind":"host","id":"host:lv-media-sync","title":"Media","enabled":true,"interval_minutes":60,"executable":"/private/job"}),
            json!({"kind":"shared_prompt","id":format!("shared:{}",uuid::Uuid::new_v4()),"enabled":false,"prompt":"private","last_result":"private"}),
        ];
        client.publish("LV", &rows).await.unwrap();
        client.publish("desktop-2", &rows).await.unwrap();
        let statuses = client.statuses().await.unwrap();
        assert_eq!(statuses.len(), 2);
        assert!(
            statuses
                .iter()
                .all(|s| s["tasks"].as_array().unwrap().len() == 2)
        );
        assert!(statuses.iter().any(|status| status["source"] == "LV"));
        assert!(
            statuses
                .iter()
                .any(|status| status["source"] == "desktop-2")
        );
        let bytes = dav.0.lock().unwrap()["/dav/assistant-host-tasks-LV.json"].clone();
        assert!(!String::from_utf8(bytes).unwrap().contains("private"));
        client.publish("LV", &[]).await.unwrap();
        assert!(
            client
                .statuses()
                .await
                .unwrap()
                .iter()
                .any(|s| s["source"] == "LV" && s["tasks"] == json!([]))
        );
        server.abort();
    }
}

fn strict_json(data: &[u8]) -> Result<Value> {
    serde_json::from_slice::<StrictJson>(data)
        .map(|value| value.0)
        .map_err(Into::into)
}

#[derive(Debug)]
pub(super) struct CodedError {
    pub(super) code: &'static str,
    pub(super) message: String,
}

impl fmt::Display for CodedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CodedError {}

pub(super) fn coded_error(code: &'static str, message: impl Into<String>) -> anyhow::Error {
    CodedError {
        code,
        message: message.into(),
    }
    .into()
}

pub(super) fn error_code(error: &anyhow::Error) -> Option<&'static str> {
    error.downcast_ref::<CodedError>().map(|error| error.code)
}

#[derive(Debug)]
pub(super) struct HttpError {
    pub(super) method: String,
    pub(super) url: Url,
    pub(super) status: u16,
    pub(super) reason: String,
    pub(super) body: Vec<u8>,
}

impl HttpError {
    pub(super) fn is_checkpoint(&self) -> bool {
        self.status == 403 && looks_like_vercel_checkpoint(&self.body)
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} failed: HTTP {} {}",
            self.method,
            diagnostic_url(&self.url),
            self.status,
            self.reason
        )?;
        if self.is_checkpoint() {
            f.write_str(
                "\nVercel protection rejected the request before it reached WebDAV. Check that the URL query uses x-vercel-protection-bypass=<secret> with '=' and that the secret matches this Vercel project.",
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for HttpError {}
fn document_name(name: &str) -> Option<&'static str> {
    match name {
        "config.yaml" => Some("config"),
        "config.disabled-models.yaml" => Some("disabled_models"),
        "relay-accounts.json" => Some("relay_accounts"),
        _ => None,
    }
}
fn document_path(document: &str) -> Option<&'static str> {
    match document {
        "config" => Some("config.yaml"),
        "disabled_models" => Some("config.disabled-models.yaml"),
        "relay_accounts" => Some("relay-accounts.json"),
        _ => None,
    }
}
fn paths(config: &Path) -> [PathBuf; 3] {
    [
        config.into(),
        config.with_extension("disabled-models.yaml"),
        crate::relay::data_path(config, NAMES[2]),
    ]
}
fn read(config: &Path) -> Result<Documents> {
    let mut docs = Documents::new();
    for (name, path) in NAMES.into_iter().zip(paths(config)) {
        ensure!(!path.is_symlink(), "symlink in WebDAV source");
        if path.try_exists()? {
            docs.insert(name.into(), fs::read_to_string(path)?);
        }
    }
    Ok(docs)
}
fn summary(d: &Documents) -> Result<Value> {
    let config = Config::parse(d.get(NAMES[0]).context("missing config.yaml")?)?.doc;
    let disabled = if let Some(s) = d.get(NAMES[1]) {
        crate::core::validate_disabled(Some(s))
            .map_err(|_| anyhow::anyhow!("invalid disabled models"))?;
        let v: Value = serde_yaml::from_str(s)?;
        ensure!(v.get("model_list").is_none(), "invalid disabled models");
        v["disabled_model_list"]
            .as_array()
            .context("invalid disabled models")?
            .len()
    } else {
        0
    };
    if let Some(s) = d.get(NAMES[2]) {
        let v = strict_json(s.as_bytes())
            .map_err(|error| anyhow::anyhow!("relay-accounts.json is not valid JSON: {error}"))?;
        ensure!(
            v["accounts"].is_array()
                && (v["version"] == 1
                    || (v["version"] == 3
                        && v["stations"].is_array()
                        && v["pending_credential_cleanups"].is_array())),
            "invalid relay account document"
        );
    }
    Ok(
        json!({"providers":config["providers"].as_object().map_or(0,|p|p.len()),"active_models":config["model_list"].as_array().unwrap().len(),"disabled_models":disabled}),
    )
}
fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn digest(s: &str) -> String {
    sha256_hex(s)
}

const RELAY_OBSERVATION_FIELDS: [&str; 15] = [
    "auto_login_unconfirmed",
    "balance",
    "balance_observed_at",
    "groups",
    "last_updated_at",
    "login_observed_at",
    "resource_error",
    "resource_keys",
    "resource_status",
    "resources",
    "session",
    "session_limit_at",
    "station_resource_groups",
    "station_resource_names",
    "user_id",
];

fn canonical_json(value: &Value) -> Result<String> {
    fn write(value: &Value, out: &mut String) -> Result<()> {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Value::Number(value) => out.push_str(&value.to_string()),
            Value::String(value) => out.push_str(&serde_json::to_string(value)?),
            Value::Array(values) => {
                out.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write(value, out)?;
                }
                out.push(']');
            }
            Value::Object(values) => {
                out.push('{');
                let sorted: BTreeMap<_, _> = values.iter().collect();
                for (index, (key, value)) in sorted.into_iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(key)?);
                    out.push(':');
                    write(value, out)?;
                }
                out.push('}');
            }
        }
        Ok(())
    }
    let mut out = String::new();
    write(value, &mut out)?;
    Ok(out)
}

fn python_pretty_sorted(value: &Value) -> Result<String> {
    fn write(value: &Value, depth: usize, out: &mut String) -> Result<()> {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Value::Number(value) => out.push_str(&value.to_string()),
            Value::String(value) => out.push_str(&serde_json::to_string(value)?),
            Value::Array(values) if values.is_empty() => out.push_str("[]"),
            Value::Array(values) => {
                out.push_str("[\n");
                for (index, value) in values.iter().enumerate() {
                    out.push_str(&"  ".repeat(depth + 1));
                    write(value, depth + 1, out)?;
                    if index + 1 < values.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push_str(&"  ".repeat(depth));
                out.push(']');
            }
            Value::Object(values) if values.is_empty() => out.push_str("{}"),
            Value::Object(values) => {
                out.push_str("{\n");
                let sorted: BTreeMap<_, _> = values.iter().collect();
                for (index, (key, value)) in sorted.into_iter().enumerate() {
                    out.push_str(&"  ".repeat(depth + 1));
                    out.push_str(&serde_json::to_string(key)?);
                    out.push_str(": ");
                    write(value, depth + 1, out)?;
                    if index + 1 < values.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push_str(&"  ".repeat(depth));
                out.push('}');
            }
        }
        Ok(())
    }

    let mut out = String::new();
    write(value, 0, &mut out)?;
    Ok(out)
}

fn python_order_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(Value::Array(values)) => format!(
            "[{}]",
            values
                .iter()
                .map(|value| python_order_text(Some(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Some(Value::Object(values)) => format!(
            "{{{}}}",
            values
                .iter()
                .map(|(key, value)| format!("'{}': {}", key, python_order_text(Some(value))))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn relay_rows(value: Option<&Value>, order: &str) -> Vec<Value> {
    let mut rows: Vec<Value> = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|row| row.is_object())
        .cloned()
        .collect();
    rows.sort_by_key(|row| python_order_text(row.get(order)));
    rows
}

fn login_observation_at(account: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    matches!(
        account.get("login_status").and_then(Value::as_str),
        Some("signed_in" | "signed_out" | "expired")
    )
    .then(|| {
        account
            .get("login_observed_at")
            .and_then(Value::as_str)
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value.trim()).ok())
    })
    .flatten()
}

fn falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(value) => !*value,
        Value::Number(value) => value.as_f64() == Some(0.0),
        Value::String(value) => value.is_empty(),
        Value::Array(values) => values.is_empty(),
        Value::Object(values) => values.is_empty(),
    }
}

fn durable_relay_bytes(data: &str) -> Option<String> {
    let document: Value = serde_json::from_str(data).ok()?;
    let object = document.as_object()?;
    let mut accounts = Vec::new();
    for mut account in relay_rows(object.get("accounts"), "id") {
        let observed_login = login_observation_at(&account).is_some();
        if let Some(row) = account.as_object_mut() {
            for field in RELAY_OBSERVATION_FIELDS {
                row.remove(field);
            }
            if row.get("session_issued_at").is_some_and(falsy) {
                row.remove("session_issued_at");
            }
            if !observed_login {
                row.remove("login_status");
            }
        }
        accounts.push(account);
    }
    let mut cleanups = relay_rows(object.get("pending_credential_cleanups"), "account_id");
    cleanups.sort_by_key(|row| canonical_json(row).unwrap_or_default());
    let mut durable = object.clone();
    for field in [
        "accounts",
        "stations",
        "pending_credential_cleanups",
        "removed_stations",
        "removed_accounts",
    ] {
        durable.remove(field);
    }
    durable.insert(
        "stations".into(),
        Value::Array(relay_rows(object.get("stations"), "id")),
    );
    durable.insert("accounts".into(), Value::Array(accounts));
    durable.insert("pending_credential_cleanups".into(), Value::Array(cleanups));
    durable.insert(
        "removed_stations".into(),
        Value::Array(relay_rows(object.get("removed_stations"), "id")),
    );
    durable.insert(
        "removed_accounts".into(),
        Value::Array(relay_rows(object.get("removed_accounts"), "id")),
    );
    canonical_json(&Value::Object(durable)).ok()
}

fn content_digest(name: &str, data: &str) -> String {
    if name == NAMES[2]
        && let Some(durable) = durable_relay_bytes(data)
    {
        return sha256_hex(durable);
    }
    sha256_hex(data)
}

#[derive(Clone, Debug)]
struct Snapshot {
    manifest: Option<Value>,
    digests: Option<Digests>,
    contents: Option<Documents>,
}

fn snapshot_from_bundle(manifest: Value, contents: Documents) -> Snapshot {
    let digests = NAMES
        .into_iter()
        .map(|name| {
            (
                name.into(),
                contents.get(name).map(|data| content_digest(name, data)),
            )
        })
        .collect();
    Snapshot {
        manifest: Some(manifest),
        digests: Some(digests),
        contents: Some(contents),
    }
}

fn snapshot_from_contents(contents: &Documents, stamp: &str, mode: u64) -> Result<Snapshot> {
    let files: Vec<Value> = NAMES
        .into_iter()
        .map(|name| match contents.get(name) {
            Some(data) => json!({
                "path": name,
                "present": true,
                "bytes": data.len(),
                "sha256": sha256_hex(data),
                "mode": mode,
                "modified_at": stamp,
            }),
            None => json!({"path": name, "present": false}),
        })
        .collect();
    let manifest = json!({
        "app": "young-router",
        "version": 1,
        "format": "json",
        "created_at": stamp,
        "summary": summary(contents)?,
        "files": files,
    });
    Ok(snapshot_from_bundle(manifest, contents.clone()))
}

fn local_snapshot(config: &Path) -> Result<Snapshot> {
    let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut contents = Documents::new();
    let mut files = Vec::new();
    for (name, path) in NAMES.into_iter().zip(paths(config)) {
        ensure!(!path.is_symlink(), "symlink in WebDAV source");
        if !path.try_exists()? {
            ensure!(name != NAMES[0], "Missing config file: {}", path.display());
            files.push(json!({"path": name, "present": false}));
            continue;
        }
        let data = fs::read_to_string(&path)?;
        let metadata = fs::metadata(&path)?;
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() as u64 & 0o777
        };
        #[cfg(not(unix))]
        let mode = 384u64;
        let modified_at = chrono::DateTime::<Utc>::from(metadata.modified()?)
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        files.push(json!({
            "path": name,
            "present": true,
            "bytes": data.len(),
            "sha256": sha256_hex(&data),
            "mode": mode,
            "modified_at": modified_at,
        }));
        contents.insert(name.into(), data);
    }
    let manifest = json!({
        "app": "young-router",
        "version": 1,
        "format": "json",
        "created_at": stamp,
        "summary": summary(&contents)?,
        "files": files,
    });
    Ok(snapshot_from_bundle(manifest, contents))
}

fn encode_snapshot(snapshot: &Snapshot) -> Result<String> {
    let manifest = snapshot
        .manifest
        .as_ref()
        .context("The WebDAV sync bundle has no files")?;
    let contents = snapshot
        .contents
        .as_ref()
        .context("The WebDAV sync bundle has no files")?;
    let mut manifest = manifest.clone();
    let files = manifest["files"]
        .as_array_mut()
        .context("The WebDAV sync bundle has no files")?;
    for entry in files.iter_mut() {
        if entry["present"] == true {
            let name = entry["path"].as_str().context("invalid WebDAV file")?;
            let data = contents.get(name).context("missing WebDAV file")?;
            entry["content"] = data.clone().into();
        }
    }
    manifest["format"] = "json".into();
    let data = python_pretty_sorted(&manifest)?;
    ensure!(
        data.len() <= LIMIT,
        "WebDAV sync bundle exceeds the 16 MiB limit"
    );
    Ok(data)
}

fn encode(d: &Documents) -> Result<String> {
    let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    encode_snapshot(&snapshot_from_contents(d, &stamp, 384)?)
}

fn validate_bundle_header(manifest: &Value) -> Result<()> {
    let object = manifest
        .as_object()
        .context("WebDAV sync bundle must be a JSON object")?;
    let expected = ["app", "version", "format", "created_at", "summary", "files"];
    if object.len() != expected.len() || expected.iter().any(|key| !object.contains_key(*key)) {
        return Err(coded_error(
            INCOMPATIBLE_BUNDLE_CODE,
            "WebDAV sync bundle has unexpected top-level fields",
        ));
    }
    if manifest["app"] != "young-router" || manifest["version"] != 1 {
        return Err(coded_error(
            INCOMPATIBLE_BUNDLE_CODE,
            "WebDAV sync bundle was not created by this Mothaw version",
        ));
    }
    if manifest["format"] != "json" {
        return Err(coded_error(
            INCOMPATIBLE_BUNDLE_CODE,
            "WebDAV sync bundle must use the current JSON format",
        ));
    }
    if manifest["created_at"]
        .as_str()
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err(coded_error(
            INCOMPATIBLE_BUNDLE_CODE,
            "WebDAV sync bundle is missing created_at",
        ));
    }
    Ok(())
}

fn decode_bundle(data: &[u8]) -> Result<(Value, Documents)> {
    ensure!(
        data.len() <= LIMIT,
        "WebDAV sync bundle exceeds the 16 MiB limit"
    );
    if !data
        .iter()
        .skip_while(|byte| byte.is_ascii_whitespace())
        .next()
        .is_some_and(|byte| *byte == b'{')
    {
        anyhow::bail!("WebDAV sync bundle must be JSON");
    }
    let loaded = strict_json(data)
        .map_err(|error| anyhow::anyhow!("WebDAV sync bundle is not valid JSON: {error}"))?;
    ensure!(
        loaded.is_object(),
        "WebDAV sync bundle must be a JSON object"
    );
    validate_bundle_header(&loaded)?;
    let list = loaded["files"]
        .as_array()
        .context("WebDAV sync bundle files must be a list")?;
    ensure!(
        list.len() == NAMES.len(),
        "WebDAV sync bundle must contain exactly the current configuration files"
    );
    let mut by_name = BTreeMap::new();
    for raw in list {
        let entry = raw
            .as_object()
            .context("WebDAV sync bundle file entries must be JSON objects")?;
        let name = entry
            .get("path")
            .and_then(Value::as_str)
            .context("WebDAV sync bundle file entry is missing path")?;
        ensure!(
            NAMES.contains(&name),
            "Unsafe or unexpected file in WebDAV sync bundle: {name}"
        );
        ensure!(
            by_name.insert(name, raw.clone()).is_none(),
            "WebDAV sync bundle has duplicate file entry: {name}"
        );
    }
    let mut docs = Documents::new();
    let mut manifest_files = Vec::new();
    for name in NAMES {
        let raw = by_name
            .remove(name)
            .with_context(|| format!("WebDAV sync bundle is missing file entry: {name}"))?;
        let mut entry = raw
            .as_object()
            .context("WebDAV sync bundle file entries must be JSON objects")?
            .clone();
        let present = entry
            .get("present")
            .and_then(Value::as_bool)
            .with_context(|| {
                format!("WebDAV sync bundle file {name} needs a boolean present field")
            })?;
        ensure!(
            name != NAMES[0] || present,
            "WebDAV sync bundle is missing required file {name}"
        );
        let content = entry.remove("content");
        if !present {
            ensure!(
                content.is_none(),
                "WebDAV sync bundle absent file {name} must not contain content"
            );
            ensure!(
                entry
                    .keys()
                    .all(|key| matches!(key.as_str(), "path" | "present")),
                "WebDAV sync bundle absent file {name} has unexpected metadata"
            );
            manifest_files.push(Value::Object(entry));
            continue;
        }
        let raw_content = content
            .as_ref()
            .and_then(Value::as_str)
            .with_context(|| format!("WebDAV sync bundle file {name} is missing text content"))?;
        ensure!(
            entry.get("bytes").and_then(Value::as_u64) == Some(raw_content.len() as u64),
            "WebDAV sync bundle file {name} has an invalid byte count"
        );
        ensure!(
            entry.get("sha256").and_then(Value::as_str) == Some(sha256_hex(raw_content).as_str()),
            "WebDAV sync bundle file {name} has an invalid sha256"
        );
        ensure!(
            entry
                .get("mode")
                .and_then(Value::as_u64)
                .is_some_and(|mode| mode <= 0o777),
            "WebDAV sync bundle file {name} has an invalid mode"
        );
        ensure!(
            entry
                .get("modified_at")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty()),
            "WebDAV sync bundle file {name} is missing modified_at"
        );
        ensure!(
            entry.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "path" | "present" | "bytes" | "sha256" | "mode" | "modified_at"
                )
            }),
            "WebDAV sync bundle file {name} has unexpected metadata"
        );
        docs.insert(name.into(), raw_content.to_owned());
        manifest_files.push(Value::Object(entry));
    }
    let expected_summary = summary(&docs)?;
    ensure!(
        loaded["summary"].is_object() && loaded["summary"] == expected_summary,
        "WebDAV sync bundle summary does not match its configuration files"
    );
    let mut manifest = loaded;
    manifest["files"] = Value::Array(manifest_files);
    Ok((manifest, docs))
}

fn decode(s: &[u8]) -> Result<Documents> {
    decode_bundle(s).map(|(_, docs)| docs)
}

fn normalize_vercel_query_parts(query: &str) -> String {
    let key = "x-vercel-protection-bypass";
    let parts: Vec<String> = query
        .split('&')
        .map(|part| {
            if part.len() > key.len()
                && part
                    .get(..key.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(key))
                && part.as_bytes()[key.len()] == b':'
            {
                format!("{}={}", &part[..key.len()], &part[key.len() + 1..])
            } else {
                part.to_owned()
            }
        })
        .collect();
    parts.join("&")
}

fn normalize_vercel_query(raw: &str) -> String {
    let Some(question) = raw.find('?') else {
        return raw.to_owned();
    };
    let (prefix, rest) = raw.split_at(question + 1);
    let (query, fragment) = rest
        .split_once('#')
        .map_or((rest, None), |(query, fragment)| (query, Some(fragment)));
    let normalized = normalize_vercel_query_parts(query);
    if normalized == query {
        return raw.to_owned();
    }
    let mut out = format!("{prefix}{normalized}");
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

fn query_key_sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key == "x-vercel-protection-bypass"
        || ["secret", "token", "password", "passwd", "apikey", "api_key"]
            .iter()
            .any(|marker| key.contains(marker))
}

fn encode_query_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' | b'*' => {
                out.push(*byte as char)
            }
            b' ' => out.push('+'),
            byte => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn decode_query_component(value: &str) -> String {
    percent_encoding::percent_decode_str(&value.replace('+', " "))
        .decode_utf8_lossy()
        .into_owned()
}

fn redact_query(query: &str) -> String {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            let key = decode_query_component(key);
            let value = if query_key_sensitive(&key) {
                "***".to_owned()
            } else {
                decode_query_component(value)
            };
            format!(
                "{}={}",
                encode_query_component(&key),
                encode_query_component(&value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn diagnostic_url(url: &Url) -> String {
    redacted_url(url)
}

fn redacted_url(url: &Url) -> String {
    let mut url = url.clone();
    if let Some(query) = url.query() {
        let normalized = normalize_vercel_query_parts(query);
        let redacted = redact_query(&normalized);
        url.set_query((!redacted.is_empty()).then_some(redacted.as_str()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        let _ = url.set_username("***");
        let _ = url.set_password(None);
    }
    url.to_string()
}

fn looks_like_vercel_checkpoint(body: &[u8]) -> bool {
    if body.is_empty() {
        return false;
    }
    let prefix = &body[..body.len().min(4096)];
    String::from_utf8_lossy(prefix)
        .to_ascii_lowercase()
        .contains("vercel security checkpoint")
}

fn manifest_name(remote_name: &str) -> String {
    remote_name.strip_suffix(".json").map_or_else(
        || format!("{remote_name}.manifest.json"),
        |stem| format!("{stem}.manifest.json"),
    )
}

fn digests_name(remote_name: &str) -> String {
    remote_name.strip_suffix(".json").map_or_else(
        || format!("{remote_name}.digests.json"),
        |stem| format!("{stem}.digests.json"),
    )
}

fn bundle_name(url: &Url) -> Result<String> {
    let name = url
        .path_segments()
        .and_then(Iterator::last)
        .context("missing WebDAV bundle name")?;
    Ok(percent_encoding::percent_decode_str(name)
        .decode_utf8()?
        .into_owned())
}

fn sibling_url(url: &Url, name: &str) -> Result<Url> {
    let mut out = url.clone();
    out.set_fragment(None);
    out.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid WebDAV URL"))?
        .pop()
        .push(name);
    Ok(out)
}

fn manifest_url(url: &Url) -> Result<Url> {
    sibling_url(url, &manifest_name(&bundle_name(url)?))
}

fn digests_url(url: &Url) -> Result<Url> {
    sibling_url(url, &digests_name(&bundle_name(url)?))
}

fn collection_url(url: &Url) -> Result<Url> {
    let mut out = url.clone();
    out.set_fragment(None);
    out.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid WebDAV collection URL"))?
        .pop()
        .push("");
    Ok(out)
}

fn archived_bundle_name(remote_name: &str) -> String {
    let trimmed = remote_name.trim();
    let source = if trimmed.is_empty() {
        "config.json"
    } else {
        trimmed
    };
    let without_trailing = source.trim_end_matches('/');
    let name = if without_trailing.is_empty() || without_trailing == "." {
        ""
    } else {
        without_trailing.rsplit('/').next().unwrap_or_default()
    };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let suffixes = if name.ends_with('.') {
        String::new()
    } else {
        let trimmed_dots = name.trim_start_matches('.');
        let mut parts = trimmed_dots.split('.');
        parts.next();
        parts.map(|part| format!(".{part}")).collect::<String>()
    };
    if suffixes.is_empty() {
        format!("{name}.bak-{stamp}")
    } else {
        format!(
            "{}.bak-{stamp}{suffixes}",
            &name[..name.len() - suffixes.len()]
        )
    }
}

fn manifest_identity(manifest: &Value) -> Result<String> {
    let mut payload = serde_json::Map::new();
    for key in ["app", "version", "format", "created_at", "summary", "files"] {
        payload.insert(
            key.into(),
            manifest.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    Ok(sha256_hex(canonical_json(&Value::Object(payload))?))
}

fn build_digest_record(manifest: &Value, digests: &Digests) -> Result<String> {
    let files: serde_json::Map<String, Value> = NAMES
        .into_iter()
        .map(|name| {
            (
                name.into(),
                digests
                    .get(name)
                    .and_then(Clone::clone)
                    .map_or(Value::Null, Value::String),
            )
        })
        .collect();
    let record = json!({
        "app": "young-router",
        "version": 1,
        "manifest": manifest_identity(manifest)?,
        "files": files,
    });
    python_pretty_sorted(&record)
}

fn read_digest_record(data: &[u8], manifest: &Value) -> Option<Digests> {
    let record: Value = serde_json::from_slice(data).ok()?;
    let record = record.as_object()?;
    if record.get("app") != Some(&Value::String("young-router".into()))
        || record.get("version") != Some(&json!(1))
        || record.get("manifest") != Some(&Value::String(manifest_identity(manifest).ok()?))
    {
        return None;
    }
    let files = record.get("files")?.as_object()?;
    if files.len() != NAMES.len() || NAMES.iter().any(|name| !files.contains_key(*name)) {
        return None;
    }
    let mut digests = Digests::new();
    for name in NAMES {
        match files.get(name)? {
            Value::Null => {
                digests.insert(name.into(), None);
            }
            Value::String(value) => {
                digests.insert(name.into(), Some(value.clone()));
            }
            _ => return None,
        }
    }
    Some(digests)
}

fn manifest_fingerprints(manifest: Option<&Value>) -> BTreeMap<String, Option<String>> {
    let mut fingerprints = BTreeMap::new();
    let Some(files) = manifest
        .and_then(|manifest| manifest.get("files"))
        .and_then(Value::as_array)
    else {
        return fingerprints;
    };
    for entry in files {
        let Some(name) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        let fingerprint = if entry.get("present").and_then(Value::as_bool) == Some(true) {
            entry
                .get("sha256")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };
        fingerprints.insert(name.to_owned(), fingerprint);
    }
    fingerprints
}

fn digest_of<'a>(digests: Option<&'a Digests>, name: &str) -> Option<&'a str> {
    digests
        .and_then(|digests| digests.get(name))
        .and_then(Option::as_deref)
}

fn fingerprint_matches(
    left: Option<&Option<String>>,
    right: Option<&Option<String>>,
    left_digest: Option<&str>,
    right_digest: Option<&str>,
) -> bool {
    if let (Some(left), Some(right)) = (left_digest, right_digest) {
        return left == right;
    }
    left.and_then(Option::as_ref) == right.and_then(Option::as_ref)
}

fn snapshots_match(left: &Snapshot, right: &Snapshot) -> bool {
    let left_fp = manifest_fingerprints(left.manifest.as_ref());
    let right_fp = manifest_fingerprints(right.manifest.as_ref());
    if left_fp.keys().collect::<BTreeSet<_>>() != right_fp.keys().collect::<BTreeSet<_>>() {
        return false;
    }
    left_fp.keys().all(|name| {
        fingerprint_matches(
            left_fp.get(name),
            right_fp.get(name),
            digest_of(left.digests.as_ref(), name),
            digest_of(right.digests.as_ref(), name),
        )
    })
}

#[cfg(test)]
fn plain_snapshot(
    fingerprints: BTreeMap<String, Option<String>>,
    digests: Option<Digests>,
    created_at: &str,
) -> Snapshot {
    let files: Vec<Value> = fingerprints
        .into_iter()
        .map(|(name, fingerprint)| match fingerprint {
            Some(fingerprint) => json!({
                "path": name,
                "present": true,
                "sha256": fingerprint,
                "modified_at": created_at,
            }),
            None => json!({"path": name, "present": false}),
        })
        .collect();
    Snapshot {
        manifest: Some(json!({"created_at": created_at, "files": files})),
        digests,
        contents: None,
    }
}

#[cfg(test)]
fn test_snapshot_from_contents(contents: &Documents) -> Snapshot {
    snapshot_from_contents(contents, "2026-01-01T00:00:00Z", 384).unwrap()
}

fn newest_modified_epoch(manifest: Option<&Value>) -> Option<i64> {
    manifest
        .and_then(|manifest| manifest.get("files"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|entry| entry.get("present").and_then(Value::as_bool) == Some(true))
        .filter_map(|entry| {
            entry
                .get("modified_at")
                .and_then(Value::as_str)
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.timestamp())
        })
        .max()
}

fn completed_baseline_digests(base: &Snapshot, local: &Snapshot, remote: &Snapshot) -> Digests {
    let mut completed = base.digests.clone().unwrap_or_default();
    let local_fp = manifest_fingerprints(local.manifest.as_ref());
    let remote_fp = manifest_fingerprints(remote.manifest.as_ref());
    for (name, base_fingerprint) in manifest_fingerprints(base.manifest.as_ref()) {
        if completed.get(&name).is_some_and(Option::is_some) {
            continue;
        }
        let Some(base_fingerprint) = base_fingerprint else {
            continue;
        };
        let digest = if local_fp.get(&name) == Some(&Some(base_fingerprint.clone())) {
            digest_of(local.digests.as_ref(), &name)
        } else if remote_fp.get(&name) == Some(&Some(base_fingerprint)) {
            digest_of(remote.digests.as_ref(), &name)
        } else {
            None
        };
        if let Some(digest) = digest {
            completed.insert(name, Some(digest.to_owned()));
        }
    }
    completed
}

fn smart_sync_plan(local: &Snapshot, remote: &Snapshot, base: &Snapshot) -> &'static str {
    if remote.manifest.is_none() {
        return "push";
    }
    let local_fp = manifest_fingerprints(local.manifest.as_ref());
    let remote_fp = manifest_fingerprints(remote.manifest.as_ref());
    let names: BTreeSet<String> = local_fp.keys().chain(remote_fp.keys()).cloned().collect();
    if names.iter().all(|name| {
        fingerprint_matches(
            local_fp.get(name),
            remote_fp.get(name),
            digest_of(local.digests.as_ref(), name),
            digest_of(remote.digests.as_ref(), name),
        )
    }) {
        return "unchanged";
    }
    let Some(base_manifest) = base.manifest.as_ref() else {
        let local_stamp = newest_modified_epoch(local.manifest.as_ref());
        let remote_stamp = remote
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.get("created_at"))
            .and_then(Value::as_str)
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.timestamp());
        return if local_stamp
            .zip(remote_stamp)
            .is_some_and(|(local, remote)| local > remote)
        {
            "push"
        } else {
            "pull"
        };
    };
    let base_fp = manifest_fingerprints(Some(base_manifest));
    let base_digests = completed_baseline_digests(base, local, remote);
    let mut local_moved = BTreeSet::new();
    let mut remote_moved = BTreeSet::new();
    for name in names {
        if fingerprint_matches(
            local_fp.get(&name),
            remote_fp.get(&name),
            digest_of(local.digests.as_ref(), &name),
            digest_of(remote.digests.as_ref(), &name),
        ) {
            continue;
        }
        let local_unchanged = fingerprint_matches(
            local_fp.get(&name),
            base_fp.get(&name),
            digest_of(local.digests.as_ref(), &name),
            digest_of(Some(&base_digests), &name),
        );
        let remote_unchanged = fingerprint_matches(
            remote_fp.get(&name),
            base_fp.get(&name),
            digest_of(remote.digests.as_ref(), &name),
            digest_of(Some(&base_digests), &name),
        );
        if local_unchanged && remote_unchanged {
            return "conflict";
        }
        if local_unchanged {
            remote_moved.insert(name);
        } else if remote_unchanged {
            local_moved.insert(name);
        } else {
            return "conflict";
        }
    }
    let mergeable = |names: &BTreeSet<String>| names.iter().all(|name| name == NAMES[2]);
    if !local_moved.is_empty() && !remote_moved.is_empty() {
        if mergeable(&local_moved) {
            return "pull";
        }
        if mergeable(&remote_moved) {
            return "push";
        }
        return "conflict";
    }
    if !local_moved.is_empty() {
        return "push";
    }
    if !remote_moved.is_empty() {
        return "pull";
    }
    "conflict"
}

fn stored_contents(state: &Value, manifest: Option<&Value>) -> Option<Documents> {
    let stored = state.get("contents")?.as_object()?;
    let files = manifest?.get("files")?.as_array()?;
    let mut expected = BTreeMap::new();
    for entry in files {
        let object = entry.as_object()?;
        let name = object.get("path")?.as_str()?;
        expected.insert(name.to_owned(), object.get("present")?.as_bool()?);
    }
    if expected.is_empty() {
        return None;
    }
    let mut contents = Documents::new();
    for (name, present) in expected {
        let text = stored.get(&name);
        if !present {
            if text.is_some() {
                return None;
            }
            continue;
        }
        contents.insert(name, text?.as_str()?.to_owned());
    }
    Some(contents)
}

fn stored_digests(state: &Value) -> Option<Digests> {
    let stored = state.get("digests")?.as_object()?;
    let mut digests = Digests::new();
    for (name, value) in stored {
        let value = match value {
            Value::Null => None,
            Value::String(value) => Some(value.clone()),
            _ => return None,
        };
        digests.insert(name.clone(), value);
    }
    Some(digests)
}

fn baseline_snapshot(state: &Value) -> Snapshot {
    let manifest = state
        .get("manifest")
        .filter(|value| value.is_object())
        .cloned();
    Snapshot {
        digests: stored_digests(state),
        contents: stored_contents(state, manifest.as_ref()),
        manifest,
    }
}

fn save_sync_state(path: &Path, remote_url: &str, snapshot: &Snapshot, action: &str) -> Result<()> {
    let mut data = json!({
        "version": 1,
        "updated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "action": action,
        "remote_url": remote_url,
        "remote_name": DEFAULT_REMOTE_NAME,
        "manifest": snapshot.manifest,
    });
    if let Some(digests) = &snapshot.digests {
        let files: serde_json::Map<String, Value> = digests
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    value.clone().map_or(Value::Null, Value::String),
                )
            })
            .collect();
        data["digests"] = Value::Object(files);
    }
    if let Some(contents) = &snapshot.contents {
        data["contents"] = json!(contents);
        if python_pretty_sorted(&data)?.len() > 8 * 1024 * 1024 {
            data.as_object_mut().unwrap().remove("contents");
        }
    }
    save(path, &python_pretty_sorted(&data)?)
}
fn sync_state_action(action: &str, decision: &str) -> &'static str {
    match (action, decision) {
        ("sync", "push") => "sync-push",
        ("sync", "pull") => "sync-pull",
        ("sync", "merge") => "sync-merge",
        ("sync", _) => "sync",
        (_, "push") => "push",
        (_, "pull") => "pull",
        _ => "sync",
    }
}
#[derive(Default)]
struct InstallResult {
    installed: Vec<PathBuf>,
    removed: Vec<PathBuf>,
    backups: Vec<PathBuf>,
}

fn install(config: &Path, old: &Documents, new: &Documents) -> Result<InstallResult> {
    summary(new)?;
    ensure!(&read(config)? == old, "local changes during sync");
    let mut changed = Vec::new();
    let mut result = InstallResult::default();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    for (n, path) in NAMES.into_iter().zip(paths(config)) {
        if old.get(n) == new.get(n) {
            continue;
        }
        if let Some(raw) = old.get(n) {
            let backup = path.with_file_name(format!(
                "{}.bak-webdav-{stamp}",
                path.file_name().unwrap().to_string_lossy()
            ));
            save(&backup, raw)?;
            result.backups.push(backup);
        }
        changed.push((n, path));
    }
    for (index, (n, path)) in changed.iter().enumerate() {
        let op = if let Some(raw) = new.get(*n) {
            save(path, raw).map(|_| result.installed.push(path.clone()))
        } else {
            fs::remove_file(path)
                .map(|_| result.removed.push(path.clone()))
                .map_err(Into::into)
        };
        if let Err(e) = op {
            for (k, p) in changed[..index].iter().rev() {
                if let Some(s) = old.get(*k) {
                    save(p, s)?
                } else {
                    fs::remove_file(p)?
                }
            }
            return Err(e);
        }
    }
    for (_, path) in changed {
        let prefix = format!(
            "{}.bak-webdav-",
            path.file_name().unwrap().to_string_lossy()
        );
        let mut backups = vec![];
        for e in fs::read_dir(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )? {
            let e = e?;
            let name = e.file_name();
            if let Some(stamp) = name.to_string_lossy().strip_prefix(&prefix)
                && stamp.len() == 15
                && stamp.bytes().enumerate().all(|(i, c)| {
                    if i == 8 || i == 15 {
                        c == b'-'
                    } else {
                        c.is_ascii_digit()
                    }
                })
                && e.file_type()?.is_file()
            {
                backups.push(e.path());
            }
        }
        backups.sort();
        for p in backups.into_iter().rev().skip(5) {
            fs::remove_file(p)?;
        }
    }
    Ok(result)
}
fn read_json(p: &Path) -> Result<Value> {
    if p.try_exists()? {
        Ok(serde_json::from_slice(&fs::read(p)?)?)
    } else {
        Ok(json!({}))
    }
}
fn marker_path(dir: &Path) -> PathBuf {
    std::env::var_os("LITELLM_WEBDAV_SYNC_ENABLED_FILE")
        .filter(|s| !s.is_empty())
        .map(expand_user_path)
        .unwrap_or_else(|| dir.join("webdav-sync.enabled"))
}
fn enabled(dir: &Path) -> Result<bool> {
    match fs::symlink_metadata(marker_path(dir)) {
        Ok(meta) => {
            ensure!(meta.is_file(), "invalid WebDAV enable marker");
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
fn settings_path(dir: &Path) -> PathBuf {
    std::env::var_os("LITELLM_WEBDAV_SYNC_SETTINGS")
        .filter(|s| !s.is_empty())
        .map(expand_user_path)
        .unwrap_or_else(|| dir.parent().unwrap().join("webdav-sync.json"))
}
fn state_path(dir: &Path) -> PathBuf {
    std::env::var_os("LITELLM_WEBDAV_SYNC_STATE")
        .filter(|s| !s.is_empty())
        .map(expand_user_path)
        .unwrap_or_else(|| dir.join("webdav-sync-state.json"))
}
fn status_path(dir: &Path) -> PathBuf {
    std::env::var_os("LITELLM_WEBDAV_SYNC_STATUS_FILE")
        .filter(|s| !s.is_empty())
        .map(expand_user_path)
        .unwrap_or_else(|| dir.join("webdav-sync-status.json"))
}

fn probe_outcomes() -> &'static Mutex<BTreeMap<PathBuf, &'static str>> {
    static OUTCOMES: OnceLock<Mutex<BTreeMap<PathBuf, &'static str>>> = OnceLock::new();
    OUTCOMES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn record_probe_outcome(dir: &Path, ok: bool) {
    probe_outcomes()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(dir.to_path_buf(), if ok { "ok" } else { "failed" });
}

fn last_probe_outcome(dir: &Path) -> &'static str {
    probe_outcomes()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(dir)
        .copied()
        .unwrap_or("unknown")
}

/// The Service pane's WebDAV projection. A real status record, including a
/// probe, is the newest observation; the last successful sync baseline only
/// supplies the outcome when there is no status record yet.
pub(crate) fn service_summary(dir: &Path) -> Value {
    let status = read_json(&status_path(dir)).unwrap_or_else(|_| json!({}));
    let baseline = read_json(&state_path(dir)).unwrap_or_else(|_| json!({}));
    let mut checked_at = status
        .get("checked_at")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut action = status
        .get("action")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut ok = status.get("ok").and_then(Value::as_bool);
    if checked_at.is_none() {
        checked_at = baseline
            .get("updated_at")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(value) = baseline.get("action").and_then(Value::as_str) {
            action = Some(value.to_owned());
        }
        if checked_at.is_some() {
            ok = Some(true);
        }
    }
    let bounded = |value: Option<String>, limit: usize| match value {
        Some(value) if !value.is_empty() => Value::String(value.chars().take(limit).collect()),
        _ => Value::Null,
    };
    json!({
        "enabled": enabled(dir).unwrap_or(false),
        "ok": ok,
        "checked_at": bounded(checked_at, 40),
        "action": bounded(action, 80),
    })
}

fn expand_user_path(value: std::ffi::OsString) -> PathBuf {
    let path = PathBuf::from(value);
    if path == Path::new("~") {
        return std::env::var_os("HOME").map(PathBuf::from).unwrap_or(path);
    }
    if let Ok(suffix) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(suffix);
        }
    }
    path
}
fn normalize_interval_for_settings(value: Option<&Value>) -> Result<u64> {
    let minutes = match value {
        None | Some(Value::Null) => 30,
        Some(Value::String(value)) if value.trim().is_empty() => 30,
        Some(Value::String(value)) => value
            .trim()
            .parse::<i64>()
            .context("sync_interval_minutes must be a whole number of minutes")?,
        Some(Value::Number(value)) => value
            .as_i64()
            .or_else(|| value.as_f64().map(|value| value.trunc() as i64))
            .context("sync_interval_minutes must be a whole number of minutes")?,
        Some(_) => anyhow::bail!("sync_interval_minutes must be a whole number of minutes"),
    };
    ensure!(minutes >= 0, "sync_interval_minutes must be 0 or greater");
    Ok(minutes.min(1440) as u64)
}

fn normalize_url_query(raw: &str) -> String {
    normalize_vercel_query(raw)
}

fn strip_url_userinfo(raw: &str, username: &mut String, password: &mut String) -> Result<String> {
    let mut url = Url::parse(raw)?;
    let url_username = percent_encoding::percent_decode_str(url.username())
        .decode_utf8_lossy()
        .into_owned();
    let url_password = url.password().map(|value| {
        percent_encoding::percent_decode_str(value)
            .decode_utf8_lossy()
            .into_owned()
    });
    if username.is_empty() && !url_username.is_empty() {
        *username = url_username;
    }
    if password.is_empty()
        && let Some(value) = url_password
        && !value.is_empty()
    {
        *password = value;
    }
    if !url.username().is_empty() || url.password().is_some() {
        url.set_username("")
            .map_err(|_| anyhow::anyhow!("invalid WebDAV URL"))?;
        url.set_password(None)
            .map_err(|_| anyhow::anyhow!("invalid WebDAV URL"))?;
    }
    Ok(url.to_string())
}

fn text_value(raw: &Value, field: &str, trim: bool) -> Result<String> {
    let value = match raw.get(field) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(_) => anyhow::bail!("invalid WebDAV {field}"),
    };
    Ok(if trim { value.trim().to_owned() } else { value })
}

fn normalize_settings_value(raw: &Value) -> Result<Value> {
    ensure!(
        raw.is_object(),
        "WebDAV sync settings must be a JSON object"
    );
    let mut url = text_value(raw, "url", true)?;
    let mut username = text_value(raw, "username", true)?;
    let mut password = text_value(raw, "password", false)?;
    if !url.is_empty() {
        url = normalize_url_query(&url);
        url = strip_url_userinfo(&url, &mut username, &mut password)?;
    }
    let interval = normalize_interval_for_settings(raw.get("sync_interval_minutes"))?;
    let timeout = sync_timeout(raw)?;
    let timeout_value = match raw.get("timeout_seconds") {
        Some(Value::Number(value)) if value.as_i64().is_some() => Value::Number(value.clone()),
        Some(Value::Number(_)) => json!(timeout),
        Some(Value::String(value)) if !value.trim().is_empty() => json!(timeout),
        _ => json!(timeout),
    };
    Ok(json!({
        "url": url,
        "username": username,
        "password": password,
        "remote_name": DEFAULT_REMOTE_NAME,
        "sync_interval_minutes": interval,
        "timeout_seconds": timeout_value,
    }))
}

fn settings(dir: &Path) -> Result<Value> {
    let mut v = read_json(&settings_path(dir))?;
    ensure!(v.is_object(), "invalid WebDAV settings");
    for (k, e) in [
        ("url", "LITELLM_WEBDAV_URL"),
        ("username", "LITELLM_WEBDAV_USERNAME"),
        ("password", "LITELLM_WEBDAV_PASSWORD"),
        (
            "sync_interval_minutes",
            "LITELLM_WEBDAV_SYNC_INTERVAL_MINUTES",
        ),
    ] {
        if let Ok(x) = std::env::var(e) {
            v[k] = json!(x)
        }
    }
    normalize_settings_value(&v)
}
fn projection(dir: &Path, config: &Path, revision: u64, s: &Value, active: bool) -> Result<Value> {
    let normalized = normalize_settings_value(s)?;
    let url = normalized["url"].as_str().unwrap_or_default();
    let configured = !url.trim().is_empty();
    let interval = normalized["sync_interval_minutes"]
        .as_u64()
        .context("invalid interval")?;
    let timeout = sync_timeout(&normalized)?;
    let status = read_json(&status_path(dir))?;
    let blocked_until = if status["action"] == "probe" {
        read_json(&state_path(dir))?["blocked_until"]
            .as_i64()
            .filter(|at| *at > Utc::now().timestamp())
    } else {
        status["blocked_until"]
            .as_i64()
            .filter(|at| *at > Utc::now().timestamp())
    };
    let state = if status["action"] == "probe"
        || status["ok"] == false
        || status["blocked_until"].is_number()
    {
        read_json(&state_path(dir))?
    } else {
        status.clone()
    };
    let last_sync = match (state["updated_at"].as_str(), state["action"].as_str()) {
        (Some(at), Some(action)) if !at.trim().is_empty() => {
            json!({"at":at,"action":action})
        }
        _ => Value::Null,
    };
    let present = normalized["password"]
        .as_str()
        .is_some_and(|p| !p.is_empty());
    let result_action = status["operation"]
        .as_str()
        .or_else(|| status["action"].as_str())
        .unwrap_or_default();
    let last_result = if matches!(result_action, "sync" | "push" | "pull") {
        json!({
            "ok":status["ok"].as_bool().unwrap_or(true),
            "action":result_action,
            "code":status["code"].as_str().unwrap_or_default(),
            "at":status["updated_at"].as_str().or_else(||status["checked_at"].as_str()).unwrap_or_default(),
        })
    } else {
        Value::Null
    };
    let conflict = conflict_projection(dir, config)?;
    Ok(
        json!({"domain":"webdav","revision":revision,"enabled":active,"configured":configured,
        "url":url,"username":normalized["username"].as_str().unwrap_or_default(),
        "remote_name":DEFAULT_REMOTE_NAME,
        "sync_interval_minutes":interval,"sync_interval":interval,"timeout_seconds":timeout,"timeout":timeout,
        "last_probe":last_probe_outcome(dir),"password":if present { "configured" } else { "" },"password_configured":present,"last_sync":last_sync,
        "last_result":last_result,"conflict":conflict,"blocked_until":blocked_until}),
    )
}
fn conflict_path(dir: &Path) -> PathBuf {
    std::env::var_os("LITELLM_WEBDAV_CONFLICT_FILE")
        .filter(|value| !value.is_empty())
        .map(expand_user_path)
        .unwrap_or_else(|| dir.join("webdav-conflict.json"))
}

struct ConflictRecord {
    recorded_at: String,
    remote_created_at: String,
    files: BTreeMap<String, String>,
}

fn read_conflict(dir: &Path) -> Option<ConflictRecord> {
    let path = conflict_path(dir);
    let size = fs::metadata(&path).ok()?.len();
    if size > (LIMIT * 2 + 4096) as u64 {
        return None;
    }
    let value: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let object = value.as_object()?;
    let files = object
        .get("files")
        .and_then(Value::as_object)
        .map(|files| {
            files
                .iter()
                .filter_map(|(name, text)| {
                    text.as_str().map(|text| (name.clone(), text.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ConflictRecord {
        recorded_at: object
            .get("recorded_at")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        remote_created_at: object
            .get("remote_created_at")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        files,
    })
}

fn save_conflict(dir: &Path, files: &Documents, remote_created_at: Option<&str>) -> Result<()> {
    let recorded_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut record = json!({
        "version": 1,
        "recorded_at": recorded_at,
        "remote_created_at": remote_created_at,
        "files": files,
    });
    let mut encoded = python_pretty_sorted(&record)?;
    if encoded.len() > LIMIT * 2 {
        record["files"] = json!({});
        encoded = python_pretty_sorted(&record)?;
    }
    save(&conflict_path(dir), &encoded)
}

fn sync_target_path(config: &Path, name: &str) -> PathBuf {
    match name {
        "config.yaml" => config.to_path_buf(),
        "config.disabled-models.yaml" => config.with_extension("disabled-models.yaml"),
        "relay-accounts.json" => crate::relay::data_path(config, name),
        _ => PathBuf::new(),
    }
}

fn conflict_projection(dir: &Path, config: &Path) -> Result<Value> {
    let Some(record) = read_conflict(dir) else {
        return Ok(Value::Null);
    };
    let files: Vec<Value> = NAMES
        .into_iter()
        .filter_map(|name| {
            document_name(name).map(|document| {
                let local = fs::read(sync_target_path(config, name)).ok();
                let remote = record.files.get(name);
                json!({
                    "name": document,
                    "changed": local.as_deref() != remote.map(String::as_bytes),
                    "local_present": local.is_some(),
                    "remote_present": remote.is_some(),
                })
            })
        })
        .collect();
    Ok(json!({
        "at": record.recorded_at,
        "remote_at": record.remote_created_at,
        "comparable": !record.files.is_empty(),
        "files": files,
    }))
}

fn manifest_summary_line(prefix: &str, manifest: &Value) -> String {
    let summary = manifest.get("summary").filter(|value| value.is_object());
    let field = |value: Option<&Value>| match value {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Bool(value)) => value.to_string(),
        _ => "?".into(),
    };
    format!(
        "{prefix}: providers={} active_models={} disabled_models={} created_at={}",
        field(summary.and_then(|value| value.get("providers"))),
        field(summary.and_then(|value| value.get("active_models"))),
        field(summary.and_then(|value| value.get("disabled_models"))),
        field(manifest.get("created_at")),
    )
}

fn format_seconds(value: f64) -> String {
    if value.fract() == 0.0 {
        return format!("{value:.0}");
    }
    let integer_digits = value.abs().log10().floor() as i32 + 1;
    let decimals = (6 - integer_digits).max(0) as usize;
    format!("{value:.decimals$}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn sync_interval(s: &Value) -> Result<u64> {
    let minutes = match &s["sync_interval_minutes"] {
        Value::Null => 30,
        Value::String(v) if v.trim().is_empty() => 30,
        Value::String(v) => v.trim().parse::<u64>().context("invalid interval")?,
        v => v.as_u64().context("invalid interval")?,
    };
    ensure!(minutes <= 1440, "invalid WebDAV interval");
    Ok(minutes)
}
fn sync_timeout(s: &Value) -> Result<f64> {
    let timeout = match &s["timeout_seconds"] {
        Value::Null => 30.,
        Value::String(v) if v.trim().is_empty() => 30.,
        Value::String(v) => v.trim().parse::<f64>().context("invalid timeout")?,
        v => v.as_f64().context("invalid timeout")?,
    };
    ensure!(
        timeout.is_finite() && (1. ..=600.).contains(&timeout),
        "invalid timeout"
    );
    Ok(timeout)
}
#[derive(Clone)]
pub(crate) struct Draft {
    pub(crate) base_revision: u64,
    baseline: Option<String>,
    was_enabled: bool,
    initial_values: Value,
    values: Value,
    active: bool,
}

fn normalized_action(action: &Value) -> String {
    action
        .get("type")
        .or_else(|| action.get("action"))
        .or_else(|| action.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .replace(['-', '.', '/'], "_")
        .to_ascii_lowercase()
}

pub(crate) fn sync_action(action: &Value) -> Option<&'static str> {
    match normalized_action(action).as_str() {
        "push" | "webdav_push" => Some("push"),
        "pull" | "webdav_pull" => Some("pull"),
        "sync" | "webdav_sync" => Some("sync"),
        _ => None,
    }
}

fn baseline(dir: &Path) -> Result<Option<String>> {
    let path = settings_path(dir);
    ensure!(!path.is_symlink(), "invalid settings path");
    if path.try_exists()? {
        Ok(Some(fs::read_to_string(path)?))
    } else {
        Ok(None)
    }
}
pub(crate) fn snapshot(
    dir: &Path,
    config: &Path,
    revision: u64,
    draft: Option<&Draft>,
) -> Result<Value> {
    if let Some(d) = draft {
        projection(dir, config, revision, &d.values, d.active)
    } else {
        projection(dir, config, revision, &settings(dir)?, enabled(dir)?)
    }
}
impl Draft {
    pub(crate) fn dirty(&self) -> bool {
        self.values != self.initial_values || self.active != self.was_enabled
    }

    pub(crate) fn package_export(&self) -> Value {
        json!({"domain":"webdav","settings":self.values,"enabled":self.active})
    }

    pub(crate) fn package_import(&mut self, payload: &Value) -> Result<()> {
        ensure!(
            payload.as_object().is_some_and(|fields| {
                fields.len() == 3
                    && payload["domain"] == "webdav"
                    && payload["settings"].is_object()
                    && payload["enabled"].is_boolean()
            }),
            "invalid WebDAV package"
        );
        let settings = payload["settings"].as_object().unwrap();
        let password = settings
            .get("password")
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("invalid WebDAV password"))
            })
            .transpose()?
            .unwrap_or_default()
            .to_owned();
        let mut fields = settings.clone();
        fields.remove("password");
        fields.insert("enabled".into(), payload["enabled"].clone());
        self.values = json!({});
        self.patch(&json!({"type":"replace","payload":fields}))?;
        self.set_password(&password);
        ensure!(self.valid(), "invalid WebDAV package");
        Ok(())
    }

    pub(crate) fn set_password(&mut self, password: &str) {
        self.values["password"] = password.into();
    }
    pub(crate) fn load(dir: &Path, base_revision: u64) -> Result<Self> {
        let was_enabled = enabled(dir)?;
        let baseline = baseline(dir)?;
        let mut values = if let Some(raw) = &baseline {
            normalize_settings_value(&serde_json::from_str(raw)?)?
        } else {
            normalize_settings_value(&json!({}))?
        };
        values.as_object_mut().unwrap().remove("remote_name");
        let initial_values = values.clone();
        Ok(Self {
            base_revision,
            baseline,
            was_enabled,
            initial_values,
            values,
            active: was_enabled,
        })
    }
    pub(crate) fn patch(&mut self, action: &Value) -> Result<()> {
        let old_origin = endpoint(&self.values).ok().map(|url| url.origin());
        let payload = action.get("payload").unwrap_or(action);
        let data = payload
            .get("settings")
            .or_else(|| payload.get("values"))
            .unwrap_or(payload);
        let name = normalized_action(action);
        let patch_style = matches!(
            name.as_str(),
            "set" | "patch" | "replace" | "set_raw" | "setraw"
        );
        match name.as_str() {
            "enable" | "webdav_enable" => self.active = true,
            "disable" | "webdav_disable" => self.active = false,
            "clear_password" | "clearpassword" => self.values["password"] = "".into(),
            "restore_defaults" | "defaults" => {
                self.values = json!({
                    "url":"",
                    "username":"",
                    "password":"",
                    "sync_interval_minutes":30,
                    "timeout_seconds":30,
                });
                self.active = false;
            }
            "reset" | "cancel" | "reload" => {
                self.values = self.initial_values.clone();
                self.active = self.was_enabled;
            }
            "set" | "patch" | "replace" | "set_raw" | "setraw" => {
                for (key, value) in data.as_object().context("invalid WebDAV fields")? {
                    let field = match key.as_str() {
                        "timeout" => "timeout_seconds",
                        "sync_interval" => "sync_interval_minutes",
                        k => k,
                    };
                    if matches!(field, "remote_name" | "sync_direction" | "direction") {
                        continue;
                    }
                    match field {
                        "enabled" => self.active = value.as_bool().context("invalid enabled")?,
                        "clear_password" if value.is_boolean() => {
                            if value == true {
                                self.values["password"] = "".into()
                            }
                        }
                        "url" | "username" | "password" => {
                            let s = value.as_str().context("invalid WebDAV text")?;
                            ensure!(
                                field == "password" || !s.chars().any(char::is_control),
                                "invalid text"
                            );
                            if field == "password" && s == "__YOUNG_ROUTER_RETAIN_EXISTING__" {
                                continue;
                            }
                            self.values[field] = value.clone();
                        }
                        "timeout_seconds" | "sync_interval_minutes" => {
                            self.values[field] = value.clone()
                        }
                        "type" | "domain" | "name" if std::ptr::eq(data, action) => (),
                        _ => anyhow::bail!("unsupported WebDAV setting"),
                    }
                }
            }
            _ => anyhow::bail!("invalid WebDAV action"),
        }
        if self.values["url"].as_str().is_some_and(|s| !s.is_empty()) {
            let normalized = normalize_settings_value(&self.values)?;
            endpoint(&normalized)?;
        }
        if patch_style
            && let Some(old) = old_origin
            && endpoint(&self.values)
                .ok()
                .is_none_or(|url| url.origin() != old)
        {
            self.values["password"] = "".into();
            if data.get("username").is_none() {
                self.values["username"] = "".into();
            }
        }
        normalize_settings_value(&self.values)?;
        Ok(())
    }
    pub(crate) fn valid(&self) -> bool {
        !self.active
            || normalize_settings_value(&self.values).is_ok_and(|s| {
                !s["url"].as_str().unwrap_or_default().trim().is_empty() && endpoint(&s).is_ok()
            })
    }
    pub(crate) fn changed(&self, dir: &Path) -> Result<bool> {
        Ok(baseline(dir)? != self.baseline || enabled(dir)? != self.was_enabled)
    }
    pub(crate) fn apply(&self, dir: &Path) -> Result<()> {
        ensure!(
            self.valid() && !self.changed(dir)?,
            "WebDAV settings changed"
        );
        let file = settings_path(dir);
        let marker = marker_path(dir);
        let normalized = normalize_settings_value(&self.values)?;
        save(&file, &python_pretty_sorted(&normalized)?)?;
        if self.active != self.was_enabled {
            let result = if self.active {
                save(&marker, "1\n")
            } else {
                fs::remove_file(&marker).map_err(Into::into)
            };
            if let Err(error) = result {
                if let Some(raw) = &self.baseline {
                    save(&file, raw)?
                } else {
                    fs::remove_file(file)?;
                }
                return Err(error);
            }
        }
        Ok(())
    }
}
fn endpoint(s: &Value) -> Result<Url> {
    let normalized = normalize_settings_value(s)?;
    let raw = normalized["url"]
        .as_str()
        .context("WebDAV not configured")?;
    ensure!(!raw.is_empty(), "WebDAV not configured");
    let mut u = Url::parse(raw)?;
    ensure!(
        matches!(u.scheme(), "http" | "https") && u.username().is_empty() && u.password().is_none(),
        "invalid WebDAV URL"
    );
    let path = u.path().to_ascii_lowercase();
    ensure!(
        !path.ends_with(".tar.gz") && !path.ends_with(".tgz"),
        "WebDAV tar/tgz bundles are no longer supported; use a .json bundle"
    );
    if !path.ends_with(".json") {
        u.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid WebDAV URL"))?
            .pop_if_empty()
            .push(DEFAULT_REMOTE_NAME);
    }
    u.set_fragment(None);
    Ok(u)
}
pub async fn run(dir: &Path, config: &Path, action: &str) -> Result<String> {
    if action == "status" {
        return status_report(dir, config).await;
    }
    let mut output = Vec::new();
    match synchronize(dir, config, action, None, Some(&mut output)).await {
        Ok(_) if matches!(action, "push" | "pull" | "sync") => Ok(output.join("\n")),
        Ok(result) => Ok(result.decision),
        Err(error) => {
            if !output.is_empty() {
                println!("{}", output.join("\n"));
            }
            Err(error)
        }
    }
}

async fn status_report(dir: &Path, config: &Path) -> Result<String> {
    let file = settings_path(dir);
    let values = settings(dir)?;
    ensure!(
        values["url"]
            .as_str()
            .is_some_and(|url| !url.trim().is_empty()),
        "WebDAV sync is not configured"
    );
    let timeout = sync_timeout(&values)?;
    let url = endpoint(&values)?;
    let mut lines = vec![
        format!("Settings file: {}", file.display()),
        format!(
            "WebDAV URL: {}",
            redacted_url(&Url::parse(values["url"].as_str().unwrap_or_default())?)
        ),
        format!("Remote bundle: {}", redacted_url(&url)),
        format!(
            "Username: {}",
            values["username"]
                .as_str()
                .filter(|value| !value.is_empty())
                .unwrap_or("(none)")
        ),
        format!(
            "Password: {}",
            if values["password"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
            {
                "set"
            } else {
                "(none)"
            }
        ),
        format!(
            "Sync interval: {} minutes",
            values["sync_interval_minutes"]
                .as_u64()
                .context("invalid interval")?
        ),
        format!("HTTP timeout: {} seconds", format_seconds(timeout)),
        format!("Local config: {}", config.display()),
    ];
    let local = if config.try_exists()? {
        let local = local_snapshot(config)?;
        lines.push(manifest_summary_line(
            "Local snapshot",
            local.manifest.as_ref().context("missing local manifest")?,
        ));
        local
    } else {
        lines.push("Local snapshot: missing config.yaml".into());
        Snapshot {
            manifest: None,
            digests: None,
            contents: None,
        }
    };

    let client = http::Client::new(&values, timeout, &status_path(dir), redacted_url(&url))?;
    let remote = match client.get(&url, LIMIT).await {
        Ok(reply) => match decode_bundle(&reply.body) {
            Ok((manifest, contents)) => {
                let snapshot = snapshot_from_bundle(manifest, contents);
                lines.push(manifest_summary_line(
                    "Remote snapshot",
                    snapshot
                        .manifest
                        .as_ref()
                        .context("missing remote manifest")?,
                ));
                lines.push(format!(
                    "Remote digests: {}",
                    if snapshot.digests.is_some() {
                        "present"
                    } else {
                        "missing (bytes are compared)"
                    }
                ));
                snapshot
            }
            Err(error) => {
                lines.push(format!("Remote snapshot: could not read manifest: {error}"));
                Snapshot {
                    manifest: None,
                    digests: None,
                    contents: None,
                }
            }
        },
        Err(error) if http_status(&error).is_some_and(bundle_missing_status) => {
            lines.push(format!(
                "Remote snapshot: missing bundle at {}",
                redacted_url(&url)
            ));
            Snapshot {
                manifest: None,
                digests: None,
                contents: None,
            }
        }
        Err(error) => {
            lines.push(format!("Remote snapshot: could not read manifest: {error}"));
            Snapshot {
                manifest: None,
                digests: None,
                contents: None,
            }
        }
    };

    match read_json(&state_path(dir)).map(|state| baseline_snapshot(&state)) {
        Ok(base) => {
            if let Some(manifest) = base.manifest.as_ref() {
                lines.push(manifest_summary_line("Sync baseline", manifest));
                lines.push(format!(
                    "Baseline digests: {}",
                    if base.digests.is_some() {
                        "present"
                    } else {
                        "missing (bytes are compared)"
                    }
                ));
                if local.manifest.is_some() && remote.manifest.is_some() {
                    let mut plan = smart_sync_plan(&local, &remote, &base).to_owned();
                    if plan == "conflict" {
                        let mergeable = match (
                            base.contents.as_ref(),
                            local.contents.as_ref(),
                            remote.contents.as_ref(),
                        ) {
                            (Some(base), Some(local), Some(remote)) => {
                                merge::merge(base, local, remote).is_ok()
                            }
                            _ => false,
                        };
                        plan.push_str(if mergeable {
                            " (the next sync merges both sides)"
                        } else {
                            " (the two sides collide)"
                        });
                    }
                    lines.push(format!("Sync plan: {plan}"));
                }
            } else {
                lines.push("Sync baseline: missing".into());
            }
        }
        Err(error) => lines.push(format!("Sync baseline: could not read state: {error}")),
    }

    match client.head(&url).await {
        Ok(reply) => lines.push(format!(
            "Remote bundle: present bytes={} modified={}",
            reply.header("content-length").unwrap_or("?"),
            reply.header("last-modified").unwrap_or("?"),
        )),
        Err(error) if http_status(&error) == Some(404) => {
            lines.push("Remote bundle: missing".into())
        }
        Err(error) => return Err(error),
    }
    Ok(lines.join("\n"))
}

// The network round trip can take seconds. Never keep the Core lock across it:
// recheck both the editor revision and disk contents just before installation.
async fn synchronize(
    dir: &Path,
    config: &Path,
    action: &str,
    live: Option<(&crate::App, u64)>,
    cli: Option<&mut Vec<String>>,
) -> Result<TransferResult> {
    let s = settings(dir)?;
    let result = transfer(dir, config, action, live, s, cli).await;
    if let Err(error) = &result
        && matches!(action, "sync" | "push" | "pull")
    {
        record_failure(dir, action, error_code(error))?;
    }
    result
}

fn record_failure(dir: &Path, action: &str, code: Option<&str>) -> Result<()> {
    let path = status_path(dir);
    let mut status = read_json(&path)?;
    if !status.is_object() {
        status = json!({});
    }
    status["ok"] = false.into();
    status["action"] = action.into();
    status["operation"] = action.into();
    if let Some(code) = code {
        status["code"] = code.into();
    } else {
        status.as_object_mut().unwrap().remove("code");
    }
    status["updated_at"] = Utc::now().to_rfc3339().into();
    save(&path, &status.to_string())
}

fn sync_failure(code: &str, message: &'static str) -> crate::core::Failure {
    let code = match code {
        "webdav_sync_conflict" => "webdav_sync_conflict",
        "webdav_sync_unsaved" => "webdav_sync_unsaved",
        "webdav_sync_incompatible" => "webdav_sync_incompatible",
        _ => "webdav_sync_failed",
    };
    (code, message)
}

/// Run one explicit WebDAV operation against the applied configuration. The
/// network exchange happens outside the Core lock; `transfer` rechecks both
/// the Core revision and on-disk configuration before installing a download.
pub(crate) async fn sync_live(
    app: &crate::App,
    action: &str,
) -> Result<Value, crate::core::Failure> {
    let unsupported = ("invalid_request", "Invalid WebDAV operation");
    if !matches!(action, "sync" | "push" | "pull") {
        return Err(unsupported);
    }
    let (revision, ready) = {
        let core = app.core.lock().map_err(|_| unsupported)?;
        (
            core.rev,
            core.sync_ready(&app.file) && core.webdav_draft().is_none(),
        )
    };
    if !ready {
        record_failure(&app.runtime, action, Some("webdav_sync_unsaved"))
            .map_err(|_| ("persistence_error", "Cannot save configuration"))?;
        return Err(sync_failure(
            "webdav_sync_unsaved",
            "Save or discard pending changes before WebDAV sync",
        ));
    }
    if !enabled(&app.runtime).map_err(|_| ("invalid_config", "WebDAV is not configured"))? {
        return Err(sync_failure(
            "webdav_sync_failed",
            "WebDAV is not configured",
        ));
    }
    match synchronize(&app.runtime, &app.file, action, Some((app, revision)), None).await {
        Ok(outcome) => {
            let _ = fs::remove_file(conflict_path(&app.runtime));
            let current = app.core.lock().map(|core| core.rev).unwrap_or(revision);
            let mut summary = serde_json::Map::new();
            summary.insert("action".into(), outcome.decision.into());
            if let Some(extra) = outcome.summary.as_object() {
                for (key, value) in extra {
                    summary.insert(key.clone(), value.clone());
                }
            }
            Ok(json!({
                "revision":current,
                "domain":"webdav",
                "action_summary":summary,
            }))
        }
        Err(error) => {
            let code = error_code(&error).unwrap_or("webdav_sync_failed");
            Err(match code {
                "webdav_sync_conflict" => sync_failure(
                    code,
                    "WebDAV sync stopped because both ends changed the same content",
                ),
                "webdav_sync_unsaved" => {
                    sync_failure(code, "Save or discard pending changes before WebDAV sync")
                }
                "webdav_sync_incompatible" => sync_failure(
                    code,
                    "The remote WebDAV bundle is not compatible with this version",
                ),
                _ => {
                    let message = format!("{error:#}");
                    let message: &'static str = Box::leak(message.into_boxed_str());
                    sync_failure(code, message)
                }
            })
        }
    }
}

/// Read one document pair left by a stopped sync. This is the WebDAV half of
/// the editor lease contract: `text` is the local file and `baseline` is the
/// remote copy that collided with it.
pub(crate) fn conflict_document(
    config: &Path,
    dir: &Path,
    document: &str,
) -> Result<(String, String), crate::core::Failure> {
    let name =
        document_path(document).ok_or(("invalid_editor", "The requested editor is unavailable"))?;
    let local_path = sync_target_path(config, name);
    let local = if local_path
        .try_exists()
        .map_err(|_| ("editor_unavailable", "The requested editor is unavailable"))?
    {
        fs::read_to_string(local_path)
            .map_err(|_| ("editor_unavailable", "The requested editor is unavailable"))?
    } else {
        String::new()
    };
    let conflict =
        read_conflict(dir).ok_or(("editor_unavailable", "The requested editor is unavailable"))?;
    let baseline = conflict.files.get(name).cloned().unwrap_or_default();
    Ok((local, baseline))
}

pub(crate) async fn probe(app: &crate::App, params: &Value) -> Result<Value, crate::core::Failure> {
    let invalid = ("invalid_request", "Invalid WebDAV probe settings");
    let draft = app.core.lock().map_err(|_| invalid)?.webdav_draft();
    let mut candidate = if let Some(d) = draft {
        d
    } else {
        let mut d = Draft::load(&app.runtime, 0).map_err(|_| invalid)?;
        d.values = settings(&app.runtime).map_err(|_| invalid)?;
        d
    };
    if let Some(values) = params.get("values").or_else(|| params.get("settings")) {
        let fields = values.as_object().ok_or(invalid)?;
        if fields
            .keys()
            .any(|k| matches!(k.as_str(), "password" | "clear_password" | "enabled"))
        {
            return Err(invalid);
        }
        let previous = endpoint(&candidate.values).ok();
        candidate
            .patch(&json!({"type":"patch","values":values}))
            .map_err(|_| invalid)?;
        let target = endpoint(&candidate.values).map_err(|_| invalid)?;
        if previous.is_none_or(|url| url.origin() != target.origin()) {
            candidate.values["password"] = "".into();
            candidate.values["username"] = "".into();
        }
    }
    endpoint(&candidate.values).map_err(|_| invalid)?;
    let result = transfer(
        &app.runtime,
        &app.file,
        "form_probe",
        None,
        candidate.values,
        None,
    )
    .await;
    let transient = params.get("values").is_some() || params.get("settings").is_some();
    if !transient {
        let path = status_path(&app.runtime);
        let mut status = read_json(&path).map_err(|_| invalid)?;
        if !status.is_object() {
            return Err(invalid);
        }
        status["checked_at"] = Utc::now().to_rfc3339().into();
        status["ok"] = result.is_ok().into();
        status["action"] = "probe".into();
        save(&path, &status.to_string())
            .map_err(|_| ("persistence_error", "Cannot save WebDAV probe status"))?;
        record_probe_outcome(&app.runtime, result.is_ok());
    }
    let Ok(access) = result.map(|result| result.decision) else {
        return Ok(json!({"ok":false,"protocols":["webdav"],"detail":"WebDAV probe failed"}));
    };
    let detail = match access.as_str() {
        "read_only" => "WebDAV collection is read-only",
        "missing" => "WebDAV collection does not exist yet",
        _ => "WebDAV probe succeeded",
    };
    Ok(json!({"ok":true,"writable":access!="read_only","protocols":["webdav"],"detail":detail}))
}

fn collection_access(data: &[u8]) -> &'static str {
    let Ok(xml) = std::str::from_utf8(data) else {
        return "unknown";
    };
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return "unknown";
    };
    let mut granted = BTreeSet::new();
    for privilege in doc.descendants().filter(|node| {
        node.is_element()
            && node.tag_name().namespace() == Some("DAV:")
            && node.tag_name().name() == "privilege"
    }) {
        for child in privilege.children().filter(roxmltree::Node::is_element) {
            if child.tag_name().namespace() == Some("DAV:") {
                granted.insert(child.tag_name().name().to_owned());
            }
        }
    }
    if granted.is_empty() {
        return "unknown";
    }
    if granted
        .iter()
        .any(|name| matches!(name.as_str(), "write" | "write-content" | "bind" | "all"))
    {
        "writable"
    } else {
        "read_only"
    }
}

struct TransferResult {
    decision: String,
    summary: Value,
}

fn snapshot_summary_line(prefix: &str, snapshot: Option<&Snapshot>) -> String {
    match snapshot.and_then(|snapshot| snapshot.manifest.as_ref()) {
        Some(manifest) => manifest_summary_line(prefix, manifest),
        None => format!("{prefix}: ?"),
    }
}

fn append_install_lines(lines: &mut Vec<String>, installed: &InstallResult) {
    for path in &installed.installed {
        lines.push(format!("Installed: {}", path.display()));
    }
    for path in &installed.removed {
        lines.push(format!("Removed: {}", path.display()));
    }
    for path in &installed.backups {
        lines.push(format!("Backup: {}", path.display()));
    }
}

fn sync_observation_lines(local: &Snapshot, remote: Option<&Snapshot>) -> Vec<String> {
    let mut lines = vec![snapshot_summary_line("Local snapshot", Some(local))];
    if remote
        .and_then(|snapshot| snapshot.manifest.as_ref())
        .is_some()
    {
        lines.push(snapshot_summary_line("Remote snapshot", remote));
    }
    lines
}

fn append_sync_completion_lines(
    lines: &mut Vec<String>,
    url: &str,
    remote: Option<&Snapshot>,
    archived_remote: Option<&str>,
    decision: &str,
    bundle_bytes: Option<usize>,
    synced: &Snapshot,
    installed: &InstallResult,
) {
    if remote
        .and_then(|snapshot| snapshot.manifest.as_ref())
        .is_none()
    {
        if let Some(archived) = archived_remote {
            lines.push(format!(
                "Remote snapshot: kept the unreadable bundle as {archived}; pushed local config to {url}"
            ));
        } else {
            lines.push(format!(
                "Remote snapshot: missing bundle; pushed local config to {url}"
            ));
        }
        lines.push(format!("Bundle bytes: {}", bundle_bytes.unwrap_or(0)));
        lines.push(snapshot_summary_line("Synced snapshot", Some(synced)));
        return;
    }
    match decision {
        "unchanged" => lines.push("WebDAV sync: already up to date".into()),
        "push" => {
            lines.push(format!(
                "WebDAV sync: took this machine's newer snapshot; pushed to {url}"
            ));
            lines.push(format!("Bundle bytes: {}", bundle_bytes.unwrap_or(0)));
            lines.push(snapshot_summary_line("Synced snapshot", Some(synced)));
        }
        "merge" => {
            lines.push(format!(
                "WebDAV sync: merged both sides' edits and pushed them to {url}"
            ));
            append_install_lines(lines, installed);
        }
        _ => {
            lines.push(format!(
                "WebDAV sync: took the remote's newer snapshot; pulled from {url}"
            ));
            lines.push(snapshot_summary_line("Synced snapshot", Some(synced)));
            append_install_lines(lines, installed);
        }
    }
}

fn emit_cli(cli: &mut Option<&mut Vec<String>>, lines: impl IntoIterator<Item = String>) {
    if let Some(output) = cli.as_deref_mut() {
        output.extend(lines);
    }
}

fn transfer_cli_output(
    action: &str,
    url: &Url,
    local: &Snapshot,
    remote: Option<&Snapshot>,
    archived_remote: Option<&str>,
    decision: &str,
    bundle_bytes: Option<usize>,
    synced: &Snapshot,
    installed: &InstallResult,
) -> String {
    let url = redacted_url(url);
    let mut lines = Vec::new();
    match action {
        "push" => {
            lines.push(format!("Pushed Mothaw config to {url}"));
            lines.push(format!("Bundle bytes: {}", bundle_bytes.unwrap_or(0)));
            lines.push(snapshot_summary_line("Local snapshot", Some(synced)));
        }
        "pull" => {
            lines.push(format!("Pulled Mothaw config from {url}"));
            lines.push(snapshot_summary_line("Remote snapshot", remote));
            if installed.installed.is_empty()
                && installed.removed.is_empty()
                && installed.backups.is_empty()
            {
                lines.push("WebDAV pull: already up to date".into());
            }
            append_install_lines(&mut lines, installed);
        }
        "sync" => {
            lines.extend(sync_observation_lines(local, remote));
            append_sync_completion_lines(
                &mut lines,
                &url,
                remote,
                archived_remote,
                decision,
                bundle_bytes,
                synced,
                installed,
            );
        }
        _ => lines.push(decision.to_owned()),
    }
    lines.join("\n")
}

fn bundle_missing_status(status: u16) -> bool {
    matches!(status, 403 | 404 | 405 | 409 | 410 | 501)
}

fn http_status(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<HttpError>().map(|error| error.status)
}

async fn remote_exists(client: &http::Client, url: &Url) -> Result<bool> {
    match client.head(url).await {
        Ok(_) => Ok(true),
        Err(error) if http_status(&error) == Some(404) => Ok(false),
        Err(error) => Err(error),
    }
}

async fn adopt_legacy_remote(
    client: &http::Client,
    target: &Url,
    target_known_missing: bool,
) -> Result<Option<Value>> {
    if !target_known_missing && remote_exists(client, target).await? {
        return Ok(None);
    }
    for legacy in LEGACY_REMOTE_NAMES {
        let source = sibling_url(target, legacy)?;
        if !remote_exists(client, &source).await? {
            continue;
        }
        let data = client.get(&source, LIMIT).await?.body;
        client
            .put(target, data, "application/json; charset=utf-8")
            .await?;
        let mut removals = vec![source.clone()];
        let source_manifest = sibling_url(&source, &manifest_name(legacy))?;
        if remote_exists(client, &source_manifest).await? {
            let manifest = client.get(&source_manifest, MANIFEST_LIMIT).await?.body;
            client
                .put(
                    &manifest_url(target)?,
                    manifest,
                    "application/json; charset=utf-8",
                )
                .await?;
            removals.insert(0, source_manifest);
        }
        let mut removed = true;
        for url in removals {
            if client.delete(&url).await.is_err() {
                removed = false;
            }
        }
        return Ok(Some(json!({"name": legacy, "removed": removed})));
    }
    Ok(None)
}

async fn archive_remote_bundle(client: &http::Client, url: &Url) -> Result<String> {
    let data = client.get(url, LIMIT).await?.body;
    let name = archived_bundle_name(DEFAULT_REMOTE_NAME);
    client
        .put(
            &sibling_url(url, &name)?,
            data,
            "application/json; charset=utf-8",
        )
        .await?;
    Ok(name)
}

fn sidecar_error_is_allowed(error: &anyhow::Error) -> bool {
    matches!(
        http_status(error),
        Some(403 | 404 | 405 | 409 | 500 | 502 | 503 | 504)
    )
}

async fn try_mkcol(client: &http::Client, url: &Url) -> Result<()> {
    match client
        .request("MKCOL", url, None, &[], DEFAULT_RESPONSE_LIMIT)
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if matches!(http_status(&error), Some(301 | 302 | 403 | 405 | 409)) => Ok(()),
        Err(error) if error.downcast_ref::<HttpError>().is_some() => Err(error),
        Err(_) => Ok(()),
    }
}

async fn upload_snapshot(
    client: &http::Client,
    url: &Url,
    snapshot: &Snapshot,
    etag: Option<String>,
    conditional_missing: bool,
) -> Result<usize> {
    let data = encode_snapshot(snapshot)?;
    let bundle_bytes = data.len();
    let mut headers = vec![(
        "Content-Type".into(),
        "application/json; charset=utf-8".into(),
    )];
    if let Some(tag) = etag {
        headers.push(("If-Match".into(), tag));
    } else if conditional_missing {
        headers.push(("If-None-Match".into(), "*".into()));
    }
    try_mkcol(client, &collection_url(url)?).await?;
    client
        .request(
            "PUT",
            url,
            Some(data.into_bytes()),
            &headers,
            DEFAULT_RESPONSE_LIMIT,
        )
        .await?;
    let manifest = snapshot
        .manifest
        .as_ref()
        .context("The WebDAV sync bundle has no files")?;
    let manifest_data = python_pretty_sorted(manifest)?;
    match client
        .put(
            &manifest_url(url)?,
            manifest_data.into_bytes(),
            "application/json; charset=utf-8",
        )
        .await
    {
        Ok(_) => {
            if let Some(digests) = &snapshot.digests {
                let record = build_digest_record(manifest, digests)?;
                if let Err(error) = client
                    .put(
                        &digests_url(url)?,
                        record.into_bytes(),
                        "application/json; charset=utf-8",
                    )
                    .await
                    && !sidecar_error_is_allowed(&error)
                {
                    return Err(error);
                }
            }
        }
        Err(error) if sidecar_error_is_allowed(&error) => {}
        Err(error) => return Err(error),
    }
    Ok(bundle_bytes)
}

async fn publish_remote_digests(client: &http::Client, url: &Url, snapshot: &Snapshot) {
    let (Some(manifest), Some(digests)) = (snapshot.manifest.as_ref(), snapshot.digests.as_ref())
    else {
        return;
    };
    let Ok(record) = build_digest_record(manifest, digests) else {
        return;
    };
    let Ok(target) = digests_url(url) else {
        return;
    };
    let _ = client
        .put(
            &target,
            record.into_bytes(),
            "application/json; charset=utf-8",
        )
        .await;
}

enum ProbeBundle {
    Head { status: u16, bytes: String },
    Get { head_status: u16, bytes: usize },
    Missing,
}

struct ProbeResult {
    access: String,
    bundle: ProbeBundle,
}

async fn probe_collection(client: &http::Client, url: &Url) -> Result<String> {
    let collection = collection_url(url)?;
    match client
        .request(
            "PROPFIND",
            &collection,
            None,
            &[("Depth".into(), "0".into())],
            DEFAULT_RESPONSE_LIMIT,
        )
        .await
    {
        Ok(reply) => Ok(collection_access(&reply.body).to_owned()),
        Err(error) if http_status(&error) == Some(404) => Ok("missing".to_owned()),
        Err(error) if matches!(http_status(&error), Some(403 | 405 | 501)) => {
            Ok("unknown".to_owned())
        }
        Err(error) => return Err(error),
    }
}

async fn probe_remote(client: &http::Client, url: &Url) -> Result<ProbeResult> {
    let access = probe_collection(client, url).await?;
    match client.head(url).await {
        Ok(reply) => Ok(ProbeResult {
            access,
            bundle: ProbeBundle::Head {
                status: reply.status,
                bytes: reply.header("content-length").unwrap_or("?").to_owned(),
            },
        }),
        Err(error) if matches!(http_status(&error), Some(403 | 405 | 501)) => {
            let head_status = http_status(&error).unwrap();
            match client.get(url, LIMIT).await {
                Ok(reply) => Ok(ProbeResult {
                    access,
                    bundle: ProbeBundle::Get {
                        head_status,
                        bytes: reply.body.len(),
                    },
                }),
                Err(inner) if http_status(&inner).is_some_and(bundle_missing_status) => {
                    Ok(ProbeResult {
                        access,
                        bundle: ProbeBundle::Missing,
                    })
                }
                Err(inner) => Err(inner),
            }
        }
        Err(error) if http_status(&error).is_some_and(bundle_missing_status) => Ok(ProbeResult {
            access,
            bundle: ProbeBundle::Missing,
        }),
        Err(error) => Err(error),
    }
}

async fn probe_ipc(client: &http::Client, url: &Url) -> Result<String> {
    let access = probe_collection(client, url).await?;
    match client.head(url).await {
        Ok(_) => {}
        Err(error) if http_status(&error).is_some_and(bundle_missing_status) => {}
        Err(error) => return Err(error),
    }
    Ok(access)
}

async fn transfer(
    dir: &Path,
    config: &Path,
    action: &str,
    live: Option<(&crate::App, u64)>,
    s: Value,
    mut cli: Option<&mut Vec<String>>,
) -> Result<TransferResult> {
    let status = status_path(dir);
    let normalized = normalize_settings_value(&s)?;
    let url = endpoint(&normalized)?;
    let remote_key = redacted_url(&url);
    let timeout = sync_timeout(&normalized)?;
    let client = http::Client::new(&normalized, timeout, &status, remote_key.clone())?;

    if action == "form_probe" {
        let access = probe_ipc(&client, &url).await?;
        return Ok(TransferResult {
            decision: access,
            summary: json!({}),
        });
    }
    if action == "probe" {
        let ProbeResult { access, bundle } = probe_remote(&client, &url).await?;
        let collection = diagnostic_url(&collection_url(&url)?);
        let heading = match access.as_str() {
            "read_only" => format!(
                "Collection is read-only: {collection}\nPush and Sync cannot write here; point the URL at a writable folder."
            ),
            "missing" => {
                format!("Collection is not there yet: {collection} (the first push creates it)")
            }
            _ => format!("Collection: {access} {collection}"),
        };
        let bundle_line = match bundle {
            ProbeBundle::Head { status, bytes } => format!(
                "WebDAV probe OK via configured remote file: {}\nRemote bundle HEAD: status={status} bytes={bytes}\nTest did not create a collection, upload, or delete anything.",
                diagnostic_url(&url)
            ),
            ProbeBundle::Get { head_status, bytes } => format!(
                "WebDAV probe OK via configured remote file: {}\nRemote bundle HEAD unavailable: HTTP {head_status}; verified with GET instead\nRemote bundle GET: bytes={bytes}\nTest did not create, upload, or delete anything.",
                diagnostic_url(&url)
            ),
            ProbeBundle::Missing => format!(
                "WebDAV probe OK: {collection}\nRemote bundle: missing at {}\nTest did not create, upload, or delete anything. Use Push or Sync to create the configured remote file.",
                diagnostic_url(&url)
            ),
        };
        return Ok(TransferResult {
            decision: format!("{heading}\n{bundle_line}"),
            summary: json!({}),
        });
    }

    let mut summary = serde_json::Map::new();
    if action == "push"
        && let Ok(Some(adopted)) = adopt_legacy_remote(&client, &url, false).await
    {
        summary.insert("adopted_remote".into(), adopted);
    }

    let state = state_path(dir);
    let previous = read_json(&state)?;
    let base = if action == "sync" {
        baseline_snapshot(&previous)
    } else {
        Snapshot {
            manifest: None,
            digests: None,
            contents: None,
        }
    };
    let local = match local_snapshot(config) {
        Ok(local) => local,
        Err(_) if action == "pull" => Snapshot {
            manifest: None,
            digests: None,
            contents: Some(read(config).unwrap_or_default()),
        },
        Err(error) => return Err(error),
    };
    let local_docs = local.contents.clone().unwrap_or_default();

    let mut remote = None;
    let mut etag = None;
    let mut remote_created_at = None;
    let mut remote_was_present = false;
    let mut remote_digests_current = false;
    let mut archived_remote = None;
    if action != "push" {
        let mut adopted = false;
        let reply = loop {
            match client.get(&url, LIMIT).await {
                Ok(reply) => break Some(reply),
                Err(error)
                    if !adopted && http_status(&error).is_some_and(bundle_missing_status) =>
                {
                    if let Ok(Some(item)) = adopt_legacy_remote(&client, &url, true).await {
                        summary.insert("adopted_remote".into(), item);
                        adopted = true;
                        continue;
                    }
                    if action == "sync" {
                        break None;
                    }
                    return Err(error);
                }
                Err(error)
                    if action == "sync"
                        && http_status(&error).is_some_and(bundle_missing_status) =>
                {
                    break None;
                }
                Err(error) => return Err(error),
            }
        };
        if let Some(reply) = reply {
            remote_was_present = true;
            etag = reply.header("etag").map(str::to_owned);
            match decode_bundle(&reply.body) {
                Ok((manifest, contents)) => {
                    remote_created_at = manifest["created_at"].as_str().map(str::to_owned);
                    let mut snapshot = snapshot_from_bundle(manifest, contents);
                    if action == "sync" {
                        let manifest = snapshot.manifest.as_ref().unwrap();
                        if let Ok(reply) = client.get(&digests_url(&url)?, DIGESTS_LIMIT).await
                            && let Some(digests) = read_digest_record(&reply.body, manifest)
                        {
                            remote_digests_current = true;
                            snapshot.digests = Some(digests);
                        }
                    }
                    remote = Some(snapshot);
                }
                Err(error)
                    if action == "sync" && error_code(&error) == Some(INCOMPATIBLE_BUNDLE_CODE) =>
                {
                    let archived = archive_remote_bundle(&client, &url).await?;
                    summary.insert("archived_remote".into(), archived.clone().into());
                    archived_remote = Some(archived);
                    etag = None;
                }
                Err(error) => return Err(error),
            }
        }
    }

    if action == "sync" {
        emit_cli(&mut cli, sync_observation_lines(&local, remote.as_ref()));
    }

    let mut next = local_docs.clone();
    let mut agreed = local.clone();
    let mut upload = false;
    let mut download = false;
    let mut publish_digests = false;
    let mut bundle_bytes = None;
    let mut installed = InstallResult::default();
    let decision: &str;
    match action {
        "push" => {
            upload = true;
            decision = "push";
        }
        "pull" => {
            let remote_snapshot = remote.as_ref().context("WebDAV remote bundle is missing")?;
            agreed = remote_snapshot.clone();
            publish_digests = true;
            decision = "pull";
            if local.manifest.is_none() || !snapshots_match(&local, remote_snapshot) {
                next = merge::pull(&local_docs, remote_snapshot.contents.as_ref().unwrap())?;
                download = local_docs != next;
            }
        }
        "sync" => match remote.as_ref() {
            None => {
                upload = true;
                decision = "push";
            }
            Some(remote_snapshot) => {
                let plan = smart_sync_plan(&local, remote_snapshot, &base);
                match plan {
                    "unchanged" => {
                        agreed = remote_snapshot.clone();
                        publish_digests = !remote_digests_current;
                        decision = "unchanged";
                    }
                    "push" => {
                        upload = true;
                        decision = "push";
                    }
                    "pull" => {
                        next =
                            merge::pull(&local_docs, remote_snapshot.contents.as_ref().unwrap())?;
                        agreed = remote_snapshot.clone();
                        download = local_docs != next;
                        publish_digests = !remote_digests_current;
                        decision = "pull";
                    }
                    _ => {
                        let merged = match (
                            base.contents.as_ref(),
                            local.contents.as_ref(),
                            remote_snapshot.contents.as_ref(),
                        ) {
                            (Some(base), Some(local), Some(remote)) => {
                                merge::merge(base, local, remote).ok()
                            }
                            _ => None,
                        };
                        let Some(merged) = merged else {
                            save_conflict(
                                dir,
                                remote_snapshot.contents.as_ref().unwrap(),
                                remote_created_at.as_deref(),
                            )?;
                            return Err(coded_error(
                                "webdav_sync_conflict",
                                "WebDAV sync stopped because both ends changed the same content; compare them in the app and keep one side",
                            ));
                        };
                        let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
                        agreed = snapshot_from_contents(&merged, &stamp, 384)?;
                        next = merged;
                        upload = true;
                        download = local_docs != next;
                        summary.insert("outcome".into(), "merge".into());
                        decision = "merge";
                    }
                }
            }
        },
        _ => anyhow::bail!("invalid WebDAV operation"),
    }

    if upload {
        if let Some((app, revision)) = live {
            let core = app.core.lock().unwrap();
            if core.rev != revision || !core.sync_ready(config) || read(config)? != local_docs {
                return Err(coded_error(
                    "webdav_sync_unsaved",
                    "local configuration changed before upload",
                ));
            }
        }
        bundle_bytes = Some(
            upload_snapshot(
                &client,
                &url,
                &agreed,
                etag,
                action == "sync" && !remote_was_present,
            )
            .await?,
        );
    }
    if publish_digests {
        publish_remote_digests(&client, &url, &agreed).await;
    }
    if let Some((app, revision)) = live {
        let mut core = app.core.lock().unwrap();
        if core.rev != revision || !core.sync_ready(config) || read(config)? != local_docs {
            return Err(coded_error(
                "webdav_sync_unsaved",
                "local configuration changed during synchronization",
            ));
        }
        if download {
            let source = next.get(NAMES[0]).context("missing config")?.clone();
            let cfg = Config::parse(&source)?;
            installed = install(config, &local_docs, &next)?;
            core.accept_sync(app, source, next.get(NAMES[1]).cloned(), cfg);
            if core.rev == revision && local_docs.get(NAMES[2]) != next.get(NAMES[2]) {
                core.advance_settings_revision(1);
                let _ = core.persist_metadata(app);
                app.activity.publish(core.rev, "webdav.sync");
            }
        }
    } else if download {
        installed = install(config, &local_docs, &next)?;
    }

    let mut result = json!({
        "version":1,
        "ok":true,
        "action":decision,
        "operation":action,
        "updated_at":Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "remote_url":remote_key,
    });
    save(&status, &result.to_string())?;
    let _ = fs::remove_file(conflict_path(dir));
    let state_action = sync_state_action(action, decision);
    save_sync_state(&state, &remote_key, &agreed, state_action)?;
    result["contents"] = json!(next);
    match action {
        "push" | "pull" => emit_cli(
            &mut cli,
            vec![transfer_cli_output(
                action,
                &url,
                &local,
                remote.as_ref(),
                archived_remote.as_deref(),
                decision,
                bundle_bytes,
                &agreed,
                &installed,
            )],
        ),
        "sync" => {
            let mut lines = Vec::new();
            append_sync_completion_lines(
                &mut lines,
                &remote_key,
                remote.as_ref(),
                archived_remote.as_deref(),
                decision,
                bundle_bytes,
                &agreed,
                &installed,
            );
            emit_cli(&mut cli, lines);
        }
        _ => {}
    }
    Ok(TransferResult {
        decision: decision.into(),
        summary: Value::Object(summary),
    })
}

fn schedule(v: &Value) -> Result<Option<std::time::Duration>> {
    if v["url"].as_str().is_none_or(|s| s.trim().is_empty()) {
        return Ok(None);
    }
    let minutes = sync_interval(v)?;
    if minutes == 0 {
        return Ok(None);
    }
    let interval =
        std::time::Duration::from_secs(minutes.checked_mul(60).context("invalid WebDAV interval")?);
    tokio::time::Instant::now()
        .checked_add(interval)
        .context("invalid WebDAV interval")?;
    Ok(Some(interval))
}

const INITIAL_SYNC_DELAY: std::time::Duration = std::time::Duration::from_secs(120);
const SCHEDULER_POLL: std::time::Duration = std::time::Duration::from_secs(30);
const SETTLE_DELAY: std::time::Duration = std::time::Duration::from_secs(30);
const SETTLE_GRACE: std::time::Duration = std::time::Duration::from_secs(120);

#[derive(Default)]
struct SyncTiming {
    configured: Option<std::time::Duration>,
    started: Option<tokio::time::Instant>,
    last_attempt: Option<tokio::time::Instant>,
    due_since: Option<tokio::time::Instant>,
    failures: u32,
    conflict: bool,
    conflict_marker: bool,
    blocked_until: Option<tokio::time::Instant>,
    last_revision: Option<u64>,
    last_activity: Option<tokio::time::Instant>,
}

impl SyncTiming {
    fn configure(&mut self, interval: Option<std::time::Duration>, now: tokio::time::Instant) {
        if self.configured != interval {
            self.configured = interval;
            self.started = Some(now);
            self.last_attempt = None;
            self.due_since = None;
            self.failures = 0;
            self.conflict = false;
            self.blocked_until = None;
        }
    }

    fn kick(&mut self, now: tokio::time::Instant) {
        self.failures = 0;
        self.conflict = false;
        self.blocked_until = None;
        self.last_activity = Some(now);
    }

    fn observe_conflict_marker(&mut self, present: bool, now: tokio::time::Instant) {
        match (self.conflict_marker, present) {
            (false, true) => self.conflict = true,
            (true, false) => self.kick(now),
            _ => {}
        }
        self.conflict_marker = present;
    }

    fn next(
        &mut self,
        interval: std::time::Duration,
        now: tokio::time::Instant,
        last_sync_age: Option<std::time::Duration>,
        revision: u64,
    ) -> (bool, Option<std::time::Duration>) {
        if self.last_revision != Some(revision) {
            if self.last_revision.is_some() {
                self.kick(now);
            }
            self.last_revision = Some(revision);
        }
        if self.conflict {
            self.due_since = None;
            return (false, None);
        }
        if let Some(until) = self.blocked_until {
            if until > now {
                return (false, Some(until.duration_since(now)));
            }
            self.blocked_until = None;
        }
        let factor = 1u32 << self.failures.min(3);
        let due = if let Some(attempt) = self.last_attempt {
            (interval * factor).saturating_sub(now.saturating_duration_since(attempt))
        } else if let Some(age) = last_sync_age {
            interval.saturating_sub(age.min(interval))
        } else {
            INITIAL_SYNC_DELAY
                .saturating_sub(now.saturating_duration_since(self.started.unwrap_or(now)))
        };
        if due > std::time::Duration::ZERO {
            self.due_since = None;
            return (false, Some(due.min(std::time::Duration::from_secs(300))));
        }
        let due_since = *self.due_since.get_or_insert(now);
        let quiet = self
            .last_activity
            .map(|at| now.saturating_duration_since(at))
            .unwrap_or(SETTLE_DELAY);
        let settle = SETTLE_DELAY.saturating_sub(quiet);
        let grace = SETTLE_GRACE.saturating_sub(now.saturating_duration_since(due_since));
        let wait = settle.min(grace);
        if wait.is_zero() {
            (true, None)
        } else {
            (false, Some(wait.min(std::time::Duration::from_secs(300))))
        }
    }

    fn attempted(
        &mut self,
        now: tokio::time::Instant,
        result: &str,
        blocked_until: Option<tokio::time::Instant>,
    ) {
        self.last_attempt = Some(now);
        self.due_since = None;
        match result {
            "push" | "pull" | "merge" | "unchanged" => self.failures = 0,
            "webdav_sync_unsaved" => {}
            "webdav_sync_conflict" => {
                self.conflict = true;
                self.failures = 0;
            }
            _ if blocked_until.is_some() => {
                self.blocked_until = blocked_until;
                self.failures = 0;
            }
            _ => self.failures = self.failures.saturating_add(1),
        }
    }
}

fn epoch_age(at: Option<&str>) -> Option<std::time::Duration> {
    let at = chrono::DateTime::parse_from_rfc3339(at?).ok()?.timestamp();
    let now = chrono::Utc::now().timestamp();
    Some(std::time::Duration::from_secs(
        now.saturating_sub(at).max(0) as u64,
    ))
}

fn blocked_until(dir: &Path) -> Option<tokio::time::Instant> {
    let until = read_json(&status_path(dir)).ok()?["blocked_until"].as_i64()?;
    let remaining = until.saturating_sub(chrono::Utc::now().timestamp()).max(0) as u64;
    (remaining > 0).then(|| tokio::time::Instant::now() + std::time::Duration::from_secs(remaining))
}

pub async fn scheduler(app: crate::Shared, dir: PathBuf) {
    use crate::activity::{Outcome, TaskId};
    use tokio::time::{Instant, sleep};
    let mut timing = SyncTiming::default();
    loop {
        let now = Instant::now();
        let configured = enabled(&dir).and_then(|active| {
            if active {
                schedule(&settings(&dir)?)
            } else {
                Ok(None)
            }
        });
        match configured {
            Ok(Some(interval)) => {
                timing.configure(Some(interval), now);
                let (revision, ready) = {
                    let core = app.core.lock().unwrap();
                    (
                        core.rev,
                        core.sync_ready(&app.file) && core.webdav_draft().is_none(),
                    )
                };
                let state = read_json(&state_path(&dir)).unwrap_or_else(|_| json!({}));
                if timing.blocked_until.is_none() {
                    timing.blocked_until = blocked_until(&dir);
                }
                timing.observe_conflict_marker(conflict_path(&dir).exists(), now);
                let (due, delay) = timing.next(
                    interval,
                    now,
                    epoch_age(state["updated_at"].as_str()),
                    revision,
                );
                if timing.conflict {
                    app.activity
                        .scheduled
                        .plan_blocked(TaskId::WebdavSync, interval);
                } else {
                    app.activity.scheduled.plan(
                        TaskId::WebdavSync,
                        Some(interval),
                        delay.map(|delay| now + delay),
                    );
                }
                if due {
                    app.activity.scheduled.begin(TaskId::WebdavSync);
                    let result = if ready {
                        match synchronize(&dir, &app.file, "sync", Some((&app, revision)), None)
                            .await
                        {
                            Ok(outcome) => outcome.decision,
                            Err(_) => read_json(&status_path(&dir))
                                .ok()
                                .and_then(|v| v["code"].as_str().map(str::to_owned))
                                .unwrap_or_else(|| "webdav_sync_failed".to_string()),
                        }
                    } else {
                        "webdav_sync_unsaved".to_string()
                    };
                    let outcome = match result.as_str() {
                        "webdav_sync_unsaved" => Outcome::Skipped,
                        "push" | "pull" | "merge" | "unchanged" => Outcome::Succeeded,
                        _ => Outcome::Failed,
                    };
                    let blocked = blocked_until(&dir);
                    timing.attempted(Instant::now(), &result, blocked);
                    let code = if matches!(result.as_str(), "push" | "pull" | "merge" | "unchanged")
                    {
                        "ok"
                    } else {
                        result.as_str()
                    };
                    let blocked_until_epoch = read_json(&status_path(&dir))
                        .ok()
                        .and_then(|v| v["blocked_until"].as_i64());
                    app.activity.scheduled.finish(
                        TaskId::WebdavSync,
                        outcome,
                        json!({
                            "phase":"sync",
                            "action":result,
                            "code":code,
                            "blocked":timing.conflict || timing.blocked_until.is_some(),
                            "blocked_until":blocked_until_epoch,
                            "consecutive_failures":timing.failures,
                        }),
                    );
                }
            }
            Ok(None) => {
                timing.configure(None, now);
                app.activity.scheduled.plan(TaskId::WebdavSync, None, None);
            }
            Err(_) => {
                timing.configure(None, now);
                app.activity.scheduled.plan(TaskId::WebdavSync, None, None);
            }
        }
        sleep(SCHEDULER_POLL).await;
    }
}
#[cfg(test)]
mod schedule_tests {
    use super::*;
    #[test]
    fn scheduler_waits_before_first_sync_and_settles_after_activity() {
        let start = tokio::time::Instant::now();
        let interval = std::time::Duration::from_secs(120);
        let mut timing = SyncTiming::default();
        timing.configure(Some(interval), start);
        assert_eq!(
            timing.next(interval, start, None, 1),
            (false, Some(INITIAL_SYNC_DELAY))
        );
        assert_eq!(
            timing.next(interval, start + INITIAL_SYNC_DELAY, None, 1),
            (true, None)
        );
        assert_eq!(
            timing.next(interval, start + INITIAL_SYNC_DELAY, None, 2),
            (false, Some(SETTLE_DELAY))
        );
        assert_eq!(
            timing.next(interval, start + INITIAL_SYNC_DELAY + SETTLE_DELAY, None, 2),
            (true, None)
        );
    }

    #[test]
    fn service_summary_uses_status_until_only_a_sync_baseline_exists() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(
            state_path(&runtime),
            json!({
                "updated_at": "2026-07-29T04:42:00Z",
                "action": "sync",
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(
            service_summary(&runtime),
            json!({
                "enabled": false,
                "ok": true,
                "checked_at": "2026-07-29T04:42:00Z",
                "action": "sync",
            })
        );

        fs::write(marker_path(&runtime), "1\n").unwrap();
        fs::write(
            status_path(&runtime),
            json!({
                "checked_at": "2026-07-29T04:43:00Z",
                "action": "probe",
                "ok": false,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            service_summary(&runtime),
            json!({
                "enabled": true,
                "ok": false,
                "checked_at": "2026-07-29T04:43:00Z",
                "action": "probe",
            })
        );
    }

    #[test]
    fn scheduler_backs_off_failures_and_caps_at_eight_intervals() {
        let start = tokio::time::Instant::now();
        let interval = std::time::Duration::from_secs(120);
        let mut timing = SyncTiming::default();
        timing.configure(Some(interval), start);
        timing.attempted(start, "webdav_sync_failed", None);
        assert_eq!(
            timing.next(interval, start, None, 1),
            (false, Some(interval * 2))
        );
        timing.failures = 8;
        timing.last_attempt = Some(start);
        assert_eq!(
            timing.next(interval, start, None, 1),
            (false, Some(std::time::Duration::from_secs(300)))
        );
    }

    #[test]
    fn scheduler_activity_settle_cannot_starve_past_its_grace() {
        let start = tokio::time::Instant::now();
        let interval = std::time::Duration::from_secs(120);
        let mut timing = SyncTiming::default();
        timing.configure(Some(interval), start);
        assert_eq!(
            timing.next(interval, start, Some(interval * 2), 1),
            (true, None)
        );
        let mut now = start;
        for revision in 2..=6 {
            now += std::time::Duration::from_secs(20);
            let (due, _) = timing.next(interval, now, Some(interval * 2), revision);
            assert!(!due);
        }
        now = start + SETTLE_GRACE;
        assert_eq!(
            timing.next(interval, now, Some(interval * 2), 6),
            (true, None)
        );
    }

    #[test]
    fn conflict_waits_for_a_kick_and_server_block_obeys_its_deadline() {
        let start = tokio::time::Instant::now();
        let interval = std::time::Duration::from_secs(120);
        let mut timing = SyncTiming::default();
        timing.configure(Some(interval), start);
        timing.attempted(start, "webdav_sync_conflict", None);
        assert_eq!(
            timing.next(interval, start + interval, Some(interval * 2), 1),
            (false, None)
        );
        timing.kick(start + interval);
        assert_eq!(
            timing.next(interval, start + interval, Some(interval * 2), 1),
            (false, Some(SETTLE_DELAY))
        );
        let until = start + interval + std::time::Duration::from_secs(3600);
        timing.blocked_until = Some(until);
        assert_eq!(
            timing.next(interval, start + interval, Some(interval * 2), 1),
            (false, Some(std::time::Duration::from_secs(3600)))
        );
    }

    #[test]
    fn removing_conflict_marker_resumes_the_schedule() {
        let start = tokio::time::Instant::now();
        let interval = std::time::Duration::from_secs(120);
        let mut timing = SyncTiming::default();
        timing.configure(Some(interval), start);
        timing.observe_conflict_marker(true, start);
        assert_eq!(
            timing.next(interval, start, Some(interval * 2), 1),
            (false, None)
        );
        timing.observe_conflict_marker(false, start + std::time::Duration::from_secs(10));
        assert_eq!(
            timing.next(
                interval,
                start + std::time::Duration::from_secs(10),
                Some(interval * 2),
                1,
            ),
            (false, Some(SETTLE_DELAY))
        );
    }

    #[test]
    fn intervals() {
        let mut v = json!({"url":"https://example.test/"});
        assert_eq!(schedule(&v).unwrap().unwrap().as_secs(), 1800);
        v["sync_interval_minutes"] = json!("0");
        assert!(schedule(&v).unwrap().is_none());
        v["sync_interval_minutes"] = json!("2");
        assert_eq!(schedule(&v).unwrap().unwrap().as_secs(), 120);
        v["sync_interval_minutes"] = json!("1440");
        assert_eq!(schedule(&v).unwrap().unwrap().as_secs(), 86_400);
        v["sync_interval_minutes"] = json!("1441");
        assert!(schedule(&v).is_err());
        v["sync_interval_minutes"] = json!(-1);
        assert!(schedule(&v).is_err());
    }
    #[test]
    fn timeout_range_is_strict() {
        let mut v = json!({});
        assert_eq!(sync_timeout(&v).unwrap(), 30.);
        v["timeout_seconds"] = json!("600");
        assert_eq!(sync_timeout(&v).unwrap(), 600.);
        for invalid in [json!("0.5"), json!("600.1"), json!("nan"), json!(-1)] {
            v["timeout_seconds"] = invalid;
            assert!(sync_timeout(&v).is_err());
        }
    }
    #[test]
    fn environment_paths_expand_home_prefixes() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if let Some(home) = home {
            assert_eq!(
                expand_user_path("~/.config/webdav.json".into()),
                home.join(".config/webdav.json")
            );
            assert_eq!(
                expand_user_path("/tmp/webdav.json".into()),
                PathBuf::from("/tmp/webdav.json")
            );
        }
    }
    #[test]
    fn conflict_projection_and_document_pair_share_one_record() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.yaml");
        save(&config, "local: true\n").unwrap();
        save(
            &root.path().join("config.disabled-models.yaml"),
            "disabled_model_list: []\n",
        )
        .unwrap();
        save(
            &root.path().join("webdav-conflict.json"),
            &json!({
                "version":1,
                "recorded_at":"2026-01-01T00:00:00Z",
                "remote_created_at":"2026-01-01T00:00:00Z",
                "files":{
                    "config.yaml":"remote: true\n",
                    "config.disabled-models.yaml":"disabled_model_list: []\n"
                }
            })
            .to_string(),
        )
        .unwrap();
        let conflict = conflict_projection(root.path(), &config).unwrap();
        assert_eq!(conflict["comparable"], true);
        assert_eq!(conflict["at"], "2026-01-01T00:00:00Z");
        assert_eq!(conflict["remote_at"], "2026-01-01T00:00:00Z");
        assert_eq!(conflict["files"][0]["name"], "config");
        assert_eq!(conflict["files"][0]["changed"], true);
        assert_eq!(conflict["files"][0]["local_present"], true);
        assert_eq!(conflict["files"][0]["remote_present"], true);
        assert_eq!(conflict["files"][1]["changed"], false);
        assert_eq!(conflict["files"][2]["local_present"], false);
        assert_eq!(conflict["files"][2]["remote_present"], false);
        let (text, baseline) = conflict_document(&config, root.path(), "config").unwrap();
        assert_eq!(text, "local: true\n");
        assert_eq!(baseline, "remote: true\n");
        assert!(conflict_document(&config, root.path(), "../config").is_err());
    }
    #[test]
    fn projection_surfaces_failure_and_clears_after_success() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join(".litellm-runtime");
        let config = root.path().join("config.yaml");
        fs::create_dir_all(&runtime).unwrap();
        save(
            &runtime.join("webdav-sync-state.json"),
            &json!({"action":"pull","updated_at":"2026-01-01T00:00:00Z"}).to_string(),
        )
        .unwrap();
        save(
            &runtime.join("webdav-sync-status.json"),
            &json!({"ok":false,"operation":"sync","action":"sync","code":"webdav_sync_conflict","updated_at":"2026-01-01T00:01:00Z"}).to_string(),
        )
        .unwrap();
        let settings = json!({"url":"https://dav.example/root/","sync_interval_minutes":15,"timeout_seconds":20});
        let view = projection(&runtime, &config, 4, &settings, true).unwrap();
        assert_eq!(view["password"], "");
        assert_eq!(view["password_configured"], false);
        assert_eq!(view["last_result"]["ok"], false);
        assert_eq!(view["last_result"]["code"], "webdav_sync_conflict");
        assert_eq!(view["last_result"]["action"], "sync");
        assert_eq!(view["last_sync"]["action"], "pull");
        save(
            &runtime.join("webdav-sync-status.json"),
            &json!({"ok":true,"operation":"sync","action":"push","updated_at":"2026-01-01T00:02:00Z"}).to_string(),
        )
        .unwrap();
        let view = projection(&runtime, &config, 4, &settings, true).unwrap();
        assert_eq!(view["last_result"]["ok"], true);
        assert_eq!(view["last_result"]["action"], "sync");
        assert_eq!(view["last_sync"]["action"], "push");
        save(
            &runtime.join("webdav-sync-state.json"),
            &json!({"action":"push","updated_at":"2026-01-01T00:02:00Z"}).to_string(),
        )
        .unwrap();
        save(
            &runtime.join("webdav-sync-status.json"),
            &json!({"ok":false,"action":"probe","updated_at":"2026-01-01T00:03:00Z"}).to_string(),
        )
        .unwrap();
        let view = projection(&runtime, &config, 4, &settings, true).unwrap();
        assert!(view["last_result"].is_null());
        assert_eq!(view["last_sync"]["action"], "push");
    }

    #[test]
    fn projection_tracks_probe_outcomes_independently_from_sync_status() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join(".litellm-runtime");
        let config = root.path().join("config.yaml");
        fs::create_dir_all(&runtime).unwrap();
        let settings = json!({"url":"https://dav.example/root/","username":"fixture-user","password":"fixture-password","sync_interval_minutes":15,"timeout_seconds":20});

        save(
            &runtime.join("webdav-sync-status.json"),
            &json!({"ok":false,"operation":"sync","action":"sync","code":"webdav_sync_conflict","updated_at":"2026-01-01T00:01:00Z"}).to_string(),
        )
        .unwrap();
        let view = projection(&runtime, &config, 1, &settings, true).unwrap();
        assert_eq!(view["last_probe"], "unknown");
        assert_eq!(view["password"], "configured");
        assert_eq!(view["password_configured"], true);
        assert_eq!(view["username"], "fixture-user");
        assert!(!view.to_string().contains("fixture-password"));

        record_probe_outcome(&runtime, true);
        save(
            &runtime.join("webdav-sync-status.json"),
            &json!({"ok":false,"operation":"sync","action":"sync","code":"webdav_sync_failed","updated_at":"2026-01-01T00:02:00Z"}).to_string(),
        )
        .unwrap();
        let view = projection(&runtime, &config, 2, &settings, true).unwrap();
        assert_eq!(view["last_probe"], "ok");

        record_probe_outcome(&runtime, false);
        save(
            &runtime.join("webdav-sync-status.json"),
            &json!({"ok":true,"operation":"sync","action":"push","updated_at":"2026-01-01T00:03:00Z"}).to_string(),
        )
        .unwrap();
        let view = projection(&runtime, &config, 3, &settings, true).unwrap();
        assert_eq!(view["last_probe"], "failed");
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;

    fn cli_snapshot(created_at: &str, providers: u32) -> Snapshot {
        Snapshot {
            manifest: Some(json!({
                "created_at": created_at,
                "summary": {
                    "providers": providers,
                    "active_models": 2,
                    "disabled_models": 3
                }
            })),
            digests: None,
            contents: None,
        }
    }

    fn cli_install() -> InstallResult {
        InstallResult {
            installed: vec![PathBuf::from("/tmp/router.yaml")],
            removed: vec![PathBuf::from("/tmp/router.disabled-models.yaml")],
            backups: vec![PathBuf::from("/tmp/router.yaml.bak-webdav-20261225-010203")],
        }
    }

    #[test]
    fn cli_transfer_summaries_follow_the_original_command_output() {
        let url = Url::parse("https://dav.example.test/dav/config.json").unwrap();
        let local = cli_snapshot("2026-12-25T01:02:03Z", 1);
        let remote = cli_snapshot("2026-12-25T01:03:04Z", 2);
        let installed = cli_install();
        let empty = InstallResult::default();

        assert_eq!(
            transfer_cli_output(
                "push",
                &url,
                &local,
                None,
                None,
                "push",
                Some(42),
                &local,
                &empty,
            ),
            "Pushed Mothaw config to https://dav.example.test/dav/config.json\n\
             Bundle bytes: 42\n\
             Local snapshot: providers=1 active_models=2 disabled_models=3 created_at=2026-12-25T01:02:03Z"
        );
        assert_eq!(
            transfer_cli_output(
                "pull",
                &url,
                &local,
                Some(&remote),
                None,
                "pull",
                None,
                &remote,
                &empty,
            ),
            "Pulled Mothaw config from https://dav.example.test/dav/config.json\n\
             Remote snapshot: providers=2 active_models=2 disabled_models=3 created_at=2026-12-25T01:03:04Z\n\
             WebDAV pull: already up to date"
        );
        assert_eq!(
            transfer_cli_output(
                "pull",
                &url,
                &local,
                Some(&remote),
                None,
                "pull",
                None,
                &remote,
                &installed,
            ),
            "Pulled Mothaw config from https://dav.example.test/dav/config.json\n\
             Remote snapshot: providers=2 active_models=2 disabled_models=3 created_at=2026-12-25T01:03:04Z\n\
             Installed: /tmp/router.yaml\n\
             Removed: /tmp/router.disabled-models.yaml\n\
             Backup: /tmp/router.yaml.bak-webdav-20261225-010203"
        );
        assert_eq!(
            transfer_cli_output(
                "sync",
                &url,
                &local,
                None,
                None,
                "push",
                Some(43),
                &local,
                &empty,
            ),
            "Local snapshot: providers=1 active_models=2 disabled_models=3 created_at=2026-12-25T01:02:03Z\n\
             Remote snapshot: missing bundle; pushed local config to https://dav.example.test/dav/config.json\n\
             Bundle bytes: 43\n\
             Synced snapshot: providers=1 active_models=2 disabled_models=3 created_at=2026-12-25T01:02:03Z"
        );
        assert_eq!(
            transfer_cli_output(
                "sync",
                &url,
                &local,
                None,
                Some("config.20261225T010304Z.json"),
                "push",
                Some(44),
                &local,
                &empty,
            ),
            "Local snapshot: providers=1 active_models=2 disabled_models=3 created_at=2026-12-25T01:02:03Z\n\
             Remote snapshot: kept the unreadable bundle as config.20261225T010304Z.json; pushed local config to https://dav.example.test/dav/config.json\n\
             Bundle bytes: 44\n\
             Synced snapshot: providers=1 active_models=2 disabled_models=3 created_at=2026-12-25T01:02:03Z"
        );
        assert_eq!(
            transfer_cli_output(
                "sync",
                &url,
                &local,
                Some(&remote),
                None,
                "unchanged",
                None,
                &remote,
                &empty,
            ),
            "Local snapshot: providers=1 active_models=2 disabled_models=3 created_at=2026-12-25T01:02:03Z\n\
             Remote snapshot: providers=2 active_models=2 disabled_models=3 created_at=2026-12-25T01:03:04Z\n\
             WebDAV sync: already up to date"
        );
        assert_eq!(
            transfer_cli_output(
                "sync",
                &url,
                &local,
                Some(&remote),
                None,
                "push",
                Some(45),
                &local,
                &empty,
            ),
            "Local snapshot: providers=1 active_models=2 disabled_models=3 created_at=2026-12-25T01:02:03Z\n\
             Remote snapshot: providers=2 active_models=2 disabled_models=3 created_at=2026-12-25T01:03:04Z\n\
             WebDAV sync: took this machine's newer snapshot; pushed to https://dav.example.test/dav/config.json\n\
             Bundle bytes: 45\n\
             Synced snapshot: providers=1 active_models=2 disabled_models=3 created_at=2026-12-25T01:02:03Z"
        );
        assert_eq!(
            transfer_cli_output(
                "sync",
                &url,
                &local,
                Some(&remote),
                None,
                "pull",
                None,
                &remote,
                &installed,
            ),
            "Local snapshot: providers=1 active_models=2 disabled_models=3 created_at=2026-12-25T01:02:03Z\n\
             Remote snapshot: providers=2 active_models=2 disabled_models=3 created_at=2026-12-25T01:03:04Z\n\
             WebDAV sync: took the remote's newer snapshot; pulled from https://dav.example.test/dav/config.json\n\
             Synced snapshot: providers=2 active_models=2 disabled_models=3 created_at=2026-12-25T01:03:04Z\n\
             Installed: /tmp/router.yaml\n\
             Removed: /tmp/router.disabled-models.yaml\n\
             Backup: /tmp/router.yaml.bak-webdav-20261225-010203"
        );
        assert_eq!(
            transfer_cli_output(
                "sync",
                &url,
                &local,
                Some(&remote),
                None,
                "merge",
                Some(46),
                &remote,
                &installed,
            ),
            "Local snapshot: providers=1 active_models=2 disabled_models=3 created_at=2026-12-25T01:02:03Z\n\
             Remote snapshot: providers=2 active_models=2 disabled_models=3 created_at=2026-12-25T01:03:04Z\n\
             WebDAV sync: merged both sides' edits and pushed them to https://dav.example.test/dav/config.json\n\
             Installed: /tmp/router.yaml\n\
             Removed: /tmp/router.disabled-models.yaml\n\
             Backup: /tmp/router.yaml.bak-webdav-20261225-010203"
        );
    }

    #[test]
    fn vercel_bypass_colon_is_normalized_and_stored_remote_name_is_retired() {
        let settings = normalize_settings_value(&json!({
            "url": "https://example.com/dav/resource?x-vercel-protection-bypass:secret-value",
            "remote_name": "litellm-config.json",
        }))
        .unwrap();
        let url = endpoint(&settings).unwrap();
        assert_eq!(
            url.as_str(),
            "https://example.com/dav/resource/young-router-config.json?x-vercel-protection-bypass=secret-value"
        );
        assert_eq!(settings["remote_name"], DEFAULT_REMOTE_NAME);
        assert_eq!(
            manifest_url(&url).unwrap().as_str(),
            "https://example.com/dav/resource/young-router-config.manifest.json?x-vercel-protection-bypass=secret-value"
        );
        assert_eq!(
            digests_url(&url).unwrap().as_str(),
            "https://example.com/dav/resource/young-router-config.digests.json?x-vercel-protection-bypass=secret-value"
        );
    }

    #[test]
    fn explicit_bundle_urls_keep_their_own_sidecars() {
        let a = normalize_settings_value(&json!({
            "url": "https://dav.example.test/dav/a%20one.json?token=x"
        }))
        .unwrap();
        let b = normalize_settings_value(&json!({
            "url": "https://dav.example.test/dav/b.json?token=x"
        }))
        .unwrap();
        assert_eq!(
            manifest_url(&endpoint(&a).unwrap()).unwrap().as_str(),
            "https://dav.example.test/dav/a%20one.manifest.json?token=x"
        );
        assert_eq!(
            digests_url(&endpoint(&a).unwrap()).unwrap().as_str(),
            "https://dav.example.test/dav/a%20one.digests.json?token=x"
        );
        assert_ne!(
            manifest_url(&endpoint(&a).unwrap()).unwrap(),
            manifest_url(&endpoint(&b).unwrap()).unwrap()
        );
    }

    #[test]
    fn checkpoint_errors_explain_bypass_without_leaking_the_secret_or_body() {
        let url = Url::parse(
            "https://example.com/dav/resource/litellm-config.json?x-vercel-protection-bypass=secret-value",
        )
        .unwrap();
        let error = HttpError {
            method: "GET".into(),
            url,
            status: 403,
            reason: "Forbidden".into(),
            body: b"<title>Vercel Security Checkpoint</title>".to_vec(),
        };
        let message = error.to_string();
        assert!(message.contains("Vercel protection rejected the request"));
        assert!(message.contains("x-vercel-protection-bypass=<secret>"));
        assert!(!message.contains("secret-value"));

        let marker = "sk-synthetic-webdav-leak-marker";
        let error = HttpError {
            method: "PUT".into(),
            url: Url::parse("https://example.com/dav/resource/config.json").unwrap(),
            status: 500,
            reason: "Internal Server Error".into(),
            body: format!("upstream echoed Authorization: Bearer {marker}").into_bytes(),
        };
        let message = error.to_string();
        assert!(message.contains("HTTP 500 Internal Server Error"));
        assert!(!message.contains(marker));
        assert!(!message.contains("Authorization"));
    }

    #[test]
    fn collection_access_reads_only_dav_privileges() {
        let multistatus = |privileges: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><d:multistatus xmlns:d="DAV:"><d:response><d:propstat><d:prop><d:current-user-privilege-set>{privileges}</d:current-user-privilege-set></d:prop></d:propstat></d:response></d:multistatus>"#
            )
        };
        assert_eq!(
            collection_access(
                multistatus(
                    "<d:privilege><d:read/></d:privilege><d:privilege><d:write/></d:privilege>"
                )
                .as_bytes()
            ),
            "writable"
        );
        assert_eq!(
            collection_access(multistatus("<d:privilege><d:all/></d:privilege>").as_bytes()),
            "writable"
        );
        assert_eq!(
            collection_access(multistatus("<d:privilege><d:read/></d:privilege>").as_bytes()),
            "read_only"
        );
        assert_eq!(
            collection_access(b"<d:multistatus xmlns:d=\"DAV:\"/>"),
            "unknown"
        );
        assert_eq!(collection_access(b"not xml at all"), "unknown");
        assert_eq!(
            collection_access(
                multistatus("<d:privilege><x:write xmlns:x=\"urn:other\"/></d:privilege>")
                    .as_bytes()
            ),
            "unknown"
        );
    }

    #[test]
    fn incompatible_bundle_headers_carry_their_own_code() {
        let legacy = json!({
            "app": "litellm-menu",
            "version": 1,
            "format": "json",
            "created_at": "2026-07-30T21:05:26Z",
            "summary": {},
            "files": [],
        });
        let error = validate_bundle_header(&legacy).unwrap_err();
        assert_eq!(error_code(&error), Some(INCOMPATIBLE_BUNDLE_CODE));
        assert!(
            error
                .to_string()
                .contains("not created by this Mothaw version")
        );
        assert_eq!(error_code(&anyhow::anyhow!("WebDAV sync failed")), None);
    }

    #[test]
    fn recorded_http_failure_omits_and_clears_its_own_code() {
        let root = tempfile::tempdir().unwrap();
        let path = status_path(root.path());
        save(
            &path,
            &json!({"ok":false,"code":"webdav_sync_conflict","action":"pull"}).to_string(),
        )
        .unwrap();
        let error: anyhow::Error = HttpError {
            method: "GET".into(),
            url: Url::parse("https://webdav.example.test/config.json").unwrap(),
            status: 503,
            reason: "Unavailable".into(),
            body: Vec::new(),
        }
        .into();

        record_failure(root.path(), "sync", error_code(&error)).unwrap();

        let status = read_json(&path).unwrap();
        assert_eq!(status["ok"], false);
        assert_eq!(status["action"], "sync");
        assert_eq!(status["operation"], "sync");
        assert!(status.as_object().unwrap().get("code").is_none());

        let coded = coded_error("webdav_sync_conflict", "fixture conflict");
        record_failure(root.path(), "sync", error_code(&coded)).unwrap();
        assert_eq!(read_json(&path).unwrap()["code"], "webdav_sync_conflict");
    }

    #[test]
    fn archived_bundle_names_keep_the_original_suffixes() {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        assert_eq!(
            archived_bundle_name("menu-config.json"),
            format!("menu-config.bak-{stamp}.json")
        );
        assert_eq!(
            archived_bundle_name("config.tar.gz"),
            format!("config.bak-{stamp}.tar.gz")
        );
        assert_eq!(archived_bundle_name("a.b.c"), format!("a.bak-{stamp}.b.c"));
        assert_eq!(archived_bundle_name("a.b."), format!("a.b..bak-{stamp}"));
        assert_eq!(archived_bundle_name(""), format!("config.bak-{stamp}.json"));
    }

    #[test]
    fn draft_actions_normalize_aliases_and_reset_staged_values() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        save(
            &settings_path(&runtime),
            &json!({
                "url":"https://original.example.test/root/config.json",
                "username":"original",
                "password":"original-password",
                "sync_interval_minutes":45,
                "timeout_seconds":25
            })
            .to_string(),
        )
        .unwrap();

        let mut draft = Draft::load(&runtime, 0).unwrap();
        draft
            .patch(&json!({
                "type":"set.raw",
                "payload":{"username":"draft","sync_interval_minutes":60}
            }))
            .unwrap();
        assert_eq!(draft.values["username"], "draft");
        assert_eq!(draft.values["sync_interval_minutes"], 60);
        assert_eq!(draft.values["password"], "original-password");
        assert!(draft.dirty());

        draft.patch(&json!({"type":"clear.password"})).unwrap();
        assert_eq!(draft.values["password"], "");
        draft.patch(&json!({"type":"enable"})).unwrap();
        draft.patch(&json!({"type":"RELOAD"})).unwrap();
        assert_eq!(draft.values["username"], "original");
        assert_eq!(draft.values["password"], "original-password");
        assert_eq!(draft.values["sync_interval_minutes"], 45);
        assert_eq!(draft.active, false);
        assert!(!draft.dirty());

        for action in ["reset", "cancel", "reload"] {
            draft
                .patch(&json!({"type":"setraw","payload":{"username":action}}))
                .unwrap();
            draft.patch(&json!({"type":"enable"})).unwrap();
            assert!(draft.dirty());
            draft.patch(&json!({"type":action})).unwrap();
            assert!(!draft.dirty(), "{action}");
            assert_eq!(draft.values["username"], "original", "{action}");
            assert_eq!(draft.active, false, "{action}");
        }
    }

    #[test]
    fn live_sync_actions_use_the_original_normalization() {
        for (raw, expected) in [
            ("push", "push"),
            ("webdav_push", "push"),
            ("WEBDAV.PUSH", "push"),
            ("webdav-push", "push"),
            ("webdav/push", "push"),
            ("pull", "pull"),
            ("webdav_pull", "pull"),
            ("sync", "sync"),
            ("webdav_sync", "sync"),
        ] {
            assert_eq!(sync_action(&json!({"type":raw})), Some(expected), "{raw}");
        }
        assert_eq!(sync_action(&json!({"type":"web_dav_push"})), None);
    }

    #[test]
    fn draft_patch_accepts_zero_and_normalizes_long_intervals() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.yaml");
        let mut draft = Draft::load(root.path(), 0).unwrap();
        draft
            .patch(&json!({"type":"patch","payload":{"sync_interval_minutes":"0"}}))
            .unwrap();
        let view = snapshot(root.path(), &config, 1, Some(&draft)).unwrap();
        assert_eq!(view["sync_interval_minutes"], 0);
        assert_eq!(view["sync_interval"], 0);

        draft
            .patch(&json!({"type":"patch","payload":{"sync_interval_minutes":1441}}))
            .unwrap();
        let view = snapshot(root.path(), &config, 2, Some(&draft)).unwrap();
        assert_eq!(view["sync_interval_minutes"], 1440);
        assert_eq!(view["sync_interval"], 1440);
    }

    #[test]
    fn sync_state_actions_use_the_original_names() {
        assert_eq!(sync_state_action("sync", "unchanged"), "sync");
        assert_eq!(sync_state_action("sync", "push"), "sync-push");
        assert_eq!(sync_state_action("sync", "pull"), "sync-pull");
        assert_eq!(sync_state_action("sync", "merge"), "sync-merge");
        assert_eq!(sync_state_action("push", "push"), "push");
        assert_eq!(sync_state_action("pull", "pull"), "pull");
    }

    #[test]
    fn backups_use_local_seconds_and_keep_the_newest_five() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.yaml");
        save(&config, "providers: {}\n").unwrap();
        for day in 1..=7 {
            save(
                &root
                    .path()
                    .join(format!("config.yaml.bak-webdav-202001{day:02}-000000")),
                "old",
            )
            .unwrap();
        }
        let personal = root
            .path()
            .join("config.yaml.bak-before-key-switch-20260920");
        save(&personal, "personal").unwrap();
        let old = Documents::from([(NAMES[0].into(), "providers: {}\n".into())]);
        let new = Documents::from([(NAMES[0].into(), "providers: {}\nmodel_list: []\n".into())]);
        install(&config, &old, &new).unwrap();

        let mut backups: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("config.yaml.bak-webdav-"))
            .collect();
        backups.sort();
        assert_eq!(backups.len(), 5);
        assert!(!backups.contains(&"config.yaml.bak-webdav-20200101-000000".into()));
        let newest = backups.last().unwrap();
        let stamp = newest.strip_prefix("config.yaml.bak-webdav-").unwrap();
        assert_eq!(stamp.len(), 15);
        assert_eq!(stamp.as_bytes()[8], b'-');
        assert!(stamp.bytes().enumerate().all(|(index, byte)| {
            if index == 8 {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        }));
        assert!(personal.exists());
    }

    #[test]
    fn redacted_urls_keep_safe_query_values_and_hide_credentials() {
        let url = Url::parse(
            "https://user:pass@example.com/dav/resource?fixture=hello%20world&token=secret&x-vercel-protection-bypass:abc",
        )
        .unwrap();
        assert_eq!(
            redacted_url(&url),
            "https://***@example.com/dav/resource?fixture=hello+world&token=***&x-vercel-protection-bypass=***"
        );
        assert_eq!(diagnostic_url(&url), redacted_url(&url));
    }

    #[test]
    fn bundle_and_relay_json_reject_duplicate_keys() {
        let contents = Documents::from([(NAMES[0].into(), "model_list: []\n".into())]);
        let snapshot = test_snapshot_from_contents(&contents);
        let encoded = encode_snapshot(&snapshot).unwrap();
        let duplicate = encoded.replacen(
            "\"app\": \"young-router\",",
            "\"app\": \"young-router\",\n  \"app\": \"young-router\",",
            1,
        );
        assert_ne!(duplicate, encoded);
        let error = decode_bundle(duplicate.as_bytes()).unwrap_err();
        assert!(
            error.to_string().contains("duplicate JSON key: app"),
            "{error}"
        );

        let relay = Documents::from([
            (NAMES[0].into(), "model_list: []\n".into()),
            (
                NAMES[2].into(),
                "{\"version\":1,\"accounts\":[],\"accounts\":[]}".into(),
            ),
        ]);
        let error = summary(&relay).unwrap_err();
        assert!(
            error.to_string().contains("duplicate JSON key: accounts"),
            "{error}"
        );
    }

    #[test]
    fn pretty_sidecars_follow_python_sorted_indentation() {
        let value = json!({
            "version": 1,
            "app": "x",
            "files": {"z": null, "a": "✓"},
            "list": [{"b": 2, "a": 1}],
        });
        assert_eq!(
            python_pretty_sorted(&value).unwrap(),
            "{\n  \"app\": \"x\",\n  \"files\": {\n    \"a\": \"✓\",\n    \"z\": null\n  },\n  \"list\": [\n    {\n      \"a\": 1,\n      \"b\": 2\n    }\n  ],\n  \"version\": 1\n}"
        );
    }

    #[test]
    fn digest_records_are_bound_to_the_manifest_they_describe() {
        let contents = Documents::from([
            (NAMES[0].into(), "model_list: []\n".into()),
            (NAMES[2].into(), "{\"version\":1,\"accounts\":[]}".into()),
        ]);
        let snapshot = test_snapshot_from_contents(&contents);
        let manifest = snapshot.manifest.as_ref().unwrap();
        let digests = snapshot.digests.as_ref().unwrap();
        let record = build_digest_record(manifest, digests).unwrap();
        assert_eq!(
            read_digest_record(record.as_bytes(), manifest),
            Some(digests.clone())
        );

        let mut replaced = manifest.clone();
        replaced["created_at"] = "2026-11-08T00:00:00Z".into();
        assert_eq!(read_digest_record(record.as_bytes(), &replaced), None);
        assert_eq!(read_digest_record(b"{not json", manifest), None);
        let mut partial: Value = serde_json::from_str(&record).unwrap();
        partial["files"].as_object_mut().unwrap().remove(NAMES[2]);
        assert_eq!(
            read_digest_record(partial.to_string().as_bytes(), manifest),
            None
        );
    }

    #[test]
    fn relay_content_digest_matches_the_python_oracle() {
        let data = json!({
            "version":3,
            "stations":[{"id":"s","origin":"https://s.example"}],
            "accounts":[{"id":"a","station_id":"s","label":"account","balance":1.0,"last_updated_at":"2026-11-08T03:11:37Z","login_status":"signed_in","login_observed_at":"2026-11-08T03:11:37Z","session":{"cookie":"session=base"},"auto_login_unconfirmed":false}],
            "pending_credential_cleanups":[]
        });
        assert_eq!(
            content_digest(NAMES[2], &data.to_string()),
            "e3bba868201d17757100d3d9a277f2da5728f8fee6597dd5ade04eef5e19d863"
        );
    }

    #[test]
    fn relay_observations_do_not_enter_content_digests_but_login_state_does() {
        let base = json!({
            "version": 3,
            "stations": [{"id":"s","origin":"https://s.example"}],
            "accounts": [{
                "id": "a",
                "station_id": "s",
                "label": "account",
                "balance": 1.0,
                "last_updated_at": "2026-11-08T03:11:37Z",
                "login_status": "signed_in",
                "login_observed_at": "2026-11-08T03:11:37Z",
                "session": {"cookie":"session=base"},
                "auto_login_unconfirmed": false
            }],
            "pending_credential_cleanups": []
        });
        let baseline = content_digest(NAMES[2], &serde_json::to_string_pretty(&base).unwrap());
        for (name, value) in [
            ("balance", json!(99.0)),
            ("last_updated_at", json!("2026-11-08T09:00:00Z")),
            ("login_observed_at", json!("2026-11-08T09:00:00Z")),
            ("session", json!({"cookie":"session=other"})),
            ("auto_login_unconfirmed", json!(true)),
            ("user_id", json!(42)),
        ] {
            let mut changed = base.clone();
            changed["accounts"][0][name] = value;
            assert_eq!(
                baseline,
                content_digest(NAMES[2], &serde_json::to_string_pretty(&changed).unwrap()),
                "{name}"
            );
        }
        for (name, value) in [
            ("label", json!("renamed")),
            ("auto_grouping", json!(false)),
            ("remember_password", json!(false)),
            ("password", json!("new-password")),
            ("username", json!("someone-else")),
            ("login_status", json!("signed_out")),
        ] {
            let mut changed = base.clone();
            changed["accounts"][0][name] = value;
            assert_ne!(
                baseline,
                content_digest(NAMES[2], &serde_json::to_string_pretty(&changed).unwrap()),
                "{name}"
            );
        }
        let mut placeholder = base.clone();
        placeholder["accounts"][0]["login_status"] = json!("unknown");
        assert_eq!(
            content_digest(NAMES[2], &placeholder.to_string()),
            content_digest(
                NAMES[2],
                &json!({
                    "version":3,
                    "stations":[{"id":"s","origin":"https://s.example"}],
                    "accounts":[{"id":"a","station_id":"s","label":"account","balance":1.0,"last_updated_at":"2026-11-08T03:11:37Z","login_status":"","login_observed_at":"","session":{"cookie":"session=base"},"auto_login_unconfirmed":false}],
                    "pending_credential_cleanups":[]
                }).to_string()
            )
        );
    }

    #[test]
    fn smart_plan_uses_compared_digests_and_completed_baselines() {
        let base_fp = BTreeMap::from([
            (NAMES[0].into(), Some("config-base".into())),
            (NAMES[2].into(), Some("relay-base".into())),
        ]);
        let local_fp = BTreeMap::from([
            (NAMES[0].into(), Some("config-local".into())),
            (NAMES[2].into(), Some("relay-local".into())),
        ]);
        let remote_fp = BTreeMap::from([
            (NAMES[0].into(), Some("config-base".into())),
            (NAMES[2].into(), Some("relay-remote".into())),
        ]);
        let base = plain_snapshot(base_fp, None, "2026-09-25T09:00:00Z");
        let local = plain_snapshot(
            local_fp.clone(),
            Some(BTreeMap::from([
                (NAMES[0].into(), Some("config-local".into())),
                (NAMES[2].into(), Some("relay-content".into())),
            ])),
            "2026-09-25T10:00:00Z",
        );
        let remote = plain_snapshot(
            remote_fp,
            Some(BTreeMap::from([
                (NAMES[0].into(), Some("config-base".into())),
                (NAMES[2].into(), Some("relay-content".into())),
            ])),
            "2026-09-25T11:00:00Z",
        );
        assert_eq!(smart_sync_plan(&local, &remote, &base), "push");

        let local_same = plain_snapshot(
            local_fp.clone(),
            Some(BTreeMap::from([
                (NAMES[0].into(), Some("config-base".into())),
                (NAMES[2].into(), Some("relay-content".into())),
            ])),
            "2026-09-25T10:00:00Z",
        );
        assert_eq!(smart_sync_plan(&local_same, &remote, &base), "unchanged");
    }

    #[test]
    fn settings_persist_timeout_and_remove_userinfo_from_the_url() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        let raw = json!({
            "url": "https://embedded:secret@example.com/dav/?x-vercel-protection-bypass:abc",
            "remote_name": "old.json",
            "timeout_seconds": 45.5,
        });
        save(&settings_path(&runtime), &raw.to_string()).unwrap();
        let loaded = settings(&runtime).unwrap();
        assert_eq!(loaded["timeout_seconds"], 45.5);
        assert_eq!(loaded["username"], "embedded");
        assert_eq!(loaded["password"], "secret");
        assert_eq!(loaded["remote_name"], DEFAULT_REMOTE_NAME);
        assert_eq!(
            loaded["url"],
            "https://example.com/dav/?x-vercel-protection-bypass=abc"
        );
        let draft = Draft::load(&runtime, 0).unwrap();
        assert!(draft.values.get("remote_name").is_none());
        draft.apply(&runtime).unwrap();
        let saved: Value =
            serde_json::from_slice(&fs::read(settings_path(&runtime)).unwrap()).unwrap();
        assert_eq!(saved["timeout_seconds"], 45.5);
        assert_eq!(saved["remote_name"], DEFAULT_REMOTE_NAME);
    }
}
