//! Managed-account credit observations shared with the gateway balance gate.
//!
//! Core owns the worker that can answer a managed account's remaining credit,
//! while the gateway is the process that decides which routes may answer. The
//! gateway reads `account-credits.json` beside the relay account document; this
//! module writes what a live WorkBuddy read stated and keeps that observation
//! fresh when no provider pane is open.

use crate::{Shared, config::text};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

pub(crate) const DOCUMENT_VERSION: u64 = 1;
pub(crate) const DOCUMENT_FILENAME: &str = "account-credits.json";
const REFRESH_INTERVAL: Duration = Duration::from_secs(240);
static PUBLISH_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn path(config: &Path) -> PathBuf {
    crate::relay::data_path(config, DOCUMENT_FILENAME)
}

fn utc_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn stamp(observed_at: Option<&str>) -> String {
    observed_at
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(utc_now)
}

fn clean_credits(credits: &Value) -> Option<Value> {
    let object = credits.as_object()?;
    if object.get("unlimited").and_then(Value::as_bool) == Some(true) {
        return Some(json!({"unlimited": true}));
    }
    let total = object.get("total")?.as_f64()?;
    total.is_finite().then_some(json!({"total": total}))
}

fn clean_rate(value: &Value) -> Option<f64> {
    let rate = value.as_f64()?;
    (rate.is_finite() && rate >= 0.).then_some(rate)
}

pub(crate) fn stated_credit_total(credits: &Value) -> Option<f64> {
    let object = credits.as_object()?;
    if object.get("unlimited").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let total = object.get("total")?.as_f64()?;
    total.is_finite().then_some(total)
}

fn clean_rates(rates: &Value) -> Option<Map<String, Value>> {
    let mut cleaned = Map::new();
    for (key, value) in rates.as_object()? {
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        if let Some(rate) = clean_rate(value) {
            cleaned.insert(key.to_owned(), json!(rate));
        }
    }
    (!cleaned.is_empty()).then_some(cleaned)
}

fn clean_paid_fallbacks(value: &Value) -> Option<Map<String, Value>> {
    let object = value.as_object()?;
    let mut cleaned = Map::new();
    for (free, paid) in object {
        let free = free.trim();
        let Some(paid) = paid
            .as_str()
            .map(str::trim)
            .filter(|paid| !paid.is_empty() && *paid != free)
        else {
            continue;
        };
        if !free.is_empty() {
            cleaned.insert(free.to_owned(), json!(paid));
        }
    }
    Some(cleaned)
}

fn paid_fallbacks_from_models(models: &Value) -> Option<Map<String, Value>> {
    let mut fallbacks = Map::new();
    for entry in models.as_array()? {
        let Some(free) = entry["id"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(paid) = entry["paidFallbackId"]
            .as_str()
            .map(str::trim)
            .filter(|paid| !paid.is_empty() && *paid != free)
        else {
            continue;
        };
        fallbacks.insert(free.to_owned(), json!(paid));
    }
    Some(fallbacks)
}

fn strip_credit_suffix(raw: &str) -> &str {
    let trimmed = raw.trim_end();
    for suffix in ["credits", "credit"] {
        let Some(start) = trimmed.len().checked_sub(suffix.len()) else {
            continue;
        };
        if trimmed.is_char_boundary(start) && trimmed[start..].eq_ignore_ascii_case(suffix) {
            return trimmed[..start].trim_end();
        }
    }
    trimmed
}

pub(crate) fn model_rate(entry: &Value) -> Option<f64> {
    for key in ["rate", "creditMultiplier"] {
        if let Some(rate) = entry.get(key).and_then(clean_rate) {
            return Some(rate);
        }
    }
    let billing = entry.get("billing")?.as_object()?;
    if let Some(raw) = billing
        .get("credits")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        let raw = raw
            .strip_prefix(['x', 'X', '×'])
            .map_or(raw, str::trim_start);
        let candidate = strip_credit_suffix(raw);
        if let Ok(rate) = candidate.parse::<f64>()
            && rate.is_finite()
            && rate >= 0.
        {
            return Some(rate);
        }
        return None;
    }
    billing
        .get("free")
        .and_then(Value::as_bool)
        .is_some_and(|free| free)
        .then_some(0.)
}

fn rates_from_models(models: &Value) -> Option<Map<String, Value>> {
    let mut rates = Map::new();
    for entry in models.as_array()? {
        let id = entry["id"].as_str().map(str::trim).unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        if let Some(rate) = model_rate(entry) {
            rates.insert(id.to_owned(), json!(rate));
        }
    }
    (!rates.is_empty()).then_some(rates)
}

fn read_json(path: &Path) -> Option<Value> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn version_matches(value: &Value) -> bool {
    value["version"].as_f64() == Some(DOCUMENT_VERSION as f64)
}

/// The valid per-account observations in one document, or an empty map.
pub(crate) fn read_observations(config: &Path) -> Map<String, Value> {
    let Some(document) = read_json(&path(config)).filter(version_matches) else {
        return Map::new();
    };
    let Some(accounts) = document.get("accounts").and_then(Value::as_object) else {
        return Map::new();
    };
    let mut observations = Map::new();
    for (provider, row) in accounts {
        let provider = provider.trim();
        if provider.is_empty() || !row.is_object() {
            continue;
        }
        if !row
            .get("auth_kind")
            .and_then(Value::as_str)
            .is_some_and(|kind| !kind.trim().is_empty())
        {
            continue;
        }
        let mut observation = row.clone();
        if let Some(rates) = observation.get_mut("rates") {
            *rates = Value::Object(clean_rates(rates).unwrap_or_default());
        }
        if let Some(fallbacks) = observation.get_mut("paid_fallbacks") {
            *fallbacks = Value::Object(clean_paid_fallbacks(fallbacks).unwrap_or_default());
        }
        observations.insert(provider.to_owned(), observation);
    }
    observations
}

fn read_document(config: &Path) -> Option<Map<String, Value>> {
    let mut document = read_json(&path(config))
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    if let Some(version) = document.get("version").filter(|value| !value.is_null())
        && version.as_f64() != Some(DOCUMENT_VERSION as f64)
    {
        return None;
    }
    document.insert("version".into(), json!(DOCUMENT_VERSION));
    if !document.get("accounts").is_some_and(Value::is_object) {
        document.insert("accounts".into(), json!({}));
    }
    Some(document)
}

fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut keys: Vec<_> = object.keys().collect();
            keys.sort();
            let mut ordered = Map::new();
            for key in keys {
                ordered.insert(key.clone(), sorted(&object[key]));
            }
            Value::Object(ordered)
        }
        Value::Array(values) => Value::Array(values.iter().map(sorted).collect()),
        value => value.clone(),
    }
}

fn atomic_write_json(path: &Path, payload: &Map<String, Value>) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let Ok(mut temporary) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    let Ok(body) = serde_json::to_string_pretty(&sorted(&Value::Object(payload.clone()))) else {
        return false;
    };
    if temporary.write_all(format!("{body}\n").as_bytes()).is_err()
        || temporary.as_file().sync_all().is_err()
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    temporary.persist(path).is_ok()
}

fn publish(config: &Path, provider_id: &str, changes: Map<String, Value>) -> bool {
    let provider = provider_id.trim();
    if provider.is_empty() {
        return false;
    }
    let _guard = PUBLISH_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let Some(mut document) = read_document(config) else {
        return false;
    };
    let accounts = document
        .entry("accounts")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("accounts object installed by read_document");
    let mut row = accounts
        .get(provider)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if changes
        .iter()
        .all(|(key, value)| row.get(key) == Some(value))
    {
        return false;
    }
    row.extend(changes);
    accounts.insert(provider.to_owned(), Value::Object(row));
    atomic_write_json(&path(config), &document)
}

pub(crate) fn observe_credits(
    config: &Path,
    provider_id: &str,
    auth_kind: &str,
    state: &str,
    credits: Option<&Value>,
    observed_at: Option<&str>,
) -> bool {
    let normalized_state = state.trim();
    let mut changes = Map::new();
    changes.insert("auth_kind".into(), json!(auth_kind.trim()));
    changes.insert("state".into(), json!(normalized_state));
    if let Some(clean) = credits.and_then(clean_credits) {
        changes.insert("credits".into(), clean);
        changes.insert("credits_observed_at".into(), json!(stamp(observed_at)));
    } else if normalized_state != "signed-in" {
        changes.insert("credits".into(), Value::Null);
        changes.insert("credits_observed_at".into(), json!(""));
    }
    publish(config, provider_id, changes)
}

pub(crate) fn observe_rates(
    config: &Path,
    provider_id: &str,
    rates: &Value,
    observed_at: Option<&str>,
) -> bool {
    let Some(clean) = clean_rates(rates) else {
        return false;
    };
    let mut changes = Map::new();
    changes.insert("rates".into(), Value::Object(clean));
    changes.insert("rates_observed_at".into(), json!(stamp(observed_at)));
    publish(config, provider_id, changes)
}

fn observe_paid_fallbacks(
    config: &Path,
    provider_id: &str,
    fallbacks: &Map<String, Value>,
    observed_at: Option<&str>,
) -> bool {
    let mut changes = Map::new();
    changes.insert(
        "paid_fallbacks".into(),
        Value::Object(clean_paid_fallbacks(&Value::Object(fallbacks.clone())).unwrap_or_default()),
    );
    changes.insert(
        "paid_fallbacks_observed_at".into(),
        json!(stamp(observed_at)),
    );
    publish(config, provider_id, changes)
}

/// The latest live catalog's official paid pairing for one model. `None`
/// means no live catalog snapshot exists (use the saved route metadata);
/// `Some(None)` is a fresh snapshot that explicitly has no pairing.
pub(crate) fn paid_fallback_for(
    config: &Path,
    provider_id: &str,
    model_id: &str,
) -> Option<Option<String>> {
    let observations = read_observations(config);
    let fallbacks = observations
        .get(provider_id)?
        .get("paid_fallbacks")?
        .as_object()?;
    Some(
        fallbacks
            .get(model_id.trim())
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|paid| !paid.is_empty())
            .map(str::to_owned),
    )
}

fn managed_auth_kind(provider_id: &str) -> Option<&'static str> {
    match provider_id.trim() {
        "workbuddy" => Some("workbuddy_login"),
        "workbuddy-global" => Some("workbuddy_global_login"),
        _ => None,
    }
}

fn workbuddy_entries(document: &Value) -> impl Iterator<Item = (String, &Value)> {
    document
        .get("providers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(provider, entry)| managed_auth_kind(provider).is_some() && entry.is_object())
        .map(|(provider, entry)| (provider.clone(), entry))
}

fn observe_entry(config: &Path, provider_id: &str, entry: &Value) -> bool {
    let Some(auth_kind) = managed_auth_kind(provider_id) else {
        return false;
    };
    let Some(state) = entry
        .get("state")
        .and_then(Value::as_str)
        .filter(|state| !state.trim().is_empty())
    else {
        return false;
    };
    observe_credits(
        config,
        provider_id,
        auth_kind,
        state,
        entry.get("credits"),
        None,
    )
}

/// Publish the credit statements carried by one WorkBuddy status document.
pub(crate) fn record_workbuddy_status(config: &Path, document: &Value) -> bool {
    let mut published = false;
    for (provider, entry) in workbuddy_entries(document) {
        published |= observe_entry(config, &provider, entry);
    }
    published
}

/// Publish the account state and per-model rates carried by one catalog read.
pub(crate) fn record_workbuddy_models(config: &Path, provider_id: &str, document: &Value) -> bool {
    let Some(auth_kind) = managed_auth_kind(provider_id) else {
        return false;
    };
    let mut published = false;
    if let Some(status) = document.get("status").filter(|status| status.is_object())
        && let Some(state) = status
            .get("state")
            .and_then(Value::as_str)
            .filter(|state| !state.trim().is_empty())
    {
        published |= observe_credits(
            config,
            provider_id,
            auth_kind,
            state,
            status.get("credits"),
            None,
        );
    }
    if let Some(rates) = document.get("models").and_then(rates_from_models) {
        published |= observe_rates(config, provider_id, &Value::Object(rates), None);
    }
    if let Some(fallbacks) = document.get("models").and_then(paid_fallbacks_from_models) {
        published |= observe_paid_fallbacks(config, provider_id, &fallbacks, None);
    }
    published
}

fn has_enabled_managed_provider(document: &Value) -> bool {
    document
        .get("providers")
        .and_then(Value::as_object)
        .is_some_and(|providers| {
            providers.values().any(|provider| {
                provider.get("enabled") != Some(&Value::Bool(false))
                    && matches!(
                        provider["x-young-router-provider-auth"]["kind"].as_str(),
                        Some("workbuddy_login" | "workbuddy_global_login")
                    )
            })
        })
}

#[derive(PartialEq)]
struct ObservationFacts {
    auth_kind: String,
    state: String,
    credits: Value,
    rates: BTreeMap<String, f64>,
    paid_fallbacks: BTreeMap<String, String>,
}

fn credits_fact(credits: &Value) -> Value {
    match stated_credit_total(credits) {
        Some(total) => json!({"total": total}),
        None if credits["unlimited"] == true => json!({"unlimited": true}),
        None => Value::Null,
    }
}

fn observation_facts(config: &Path) -> BTreeMap<String, ObservationFacts> {
    let Some(document) = read_json(&path(config)).filter(version_matches) else {
        return BTreeMap::new();
    };
    let Some(accounts) = document.get("accounts").and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    let mut facts = BTreeMap::new();
    for (provider, row) in accounts {
        if !row.is_object() {
            continue;
        }
        let rates = row["rates"]
            .as_object()
            .map(|rates| {
                rates
                    .iter()
                    .filter_map(|(model, rate)| Some((model.clone(), clean_rate(rate)?)))
                    .collect()
            })
            .unwrap_or_default();
        let paid_fallbacks = row["paid_fallbacks"]
            .as_object()
            .map(|fallbacks| {
                fallbacks
                    .iter()
                    .filter_map(|(model, paid)| {
                        Some((model.clone(), paid.as_str()?.trim().to_owned()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        facts.insert(
            provider.clone(),
            ObservationFacts {
                auth_kind: text(&row["auth_kind"]).to_owned(),
                state: text(&row["state"]).to_owned(),
                credits: credits_fact(&row["credits"]),
                rates,
                paid_fallbacks,
            },
        );
    }
    facts
}

/// Read every configured managed account and publish what the worker states.
///
/// The reader is supplied by the caller so the refresh contract can be driven
/// without a live Node worker. It returns the worker's status or catalog
/// document for one operation.
pub(crate) async fn refresh_managed_account_credits<F, Fut>(
    config_path: &Path,
    configured: &Value,
    known_rates: &mut HashSet<String>,
    mut read: F,
) -> bool
where
    F: FnMut(&'static str, Value) -> Fut,
    Fut: Future<Output = Result<Value, String>>,
{
    if !has_enabled_managed_provider(configured) {
        return false;
    }
    let before = observation_facts(config_path);
    let status = match read("workbuddy_status", json!({"refresh": true})).await {
        Ok(document) => document,
        Err(_) => return false,
    };
    if status.get("available") != Some(&Value::Bool(true)) {
        return false;
    }
    record_workbuddy_status(config_path, &status);
    let signed_in: Vec<String> = workbuddy_entries(&status)
        .filter(|(_, entry)| entry["state"].as_str() == Some("signed-in"))
        .map(|(provider, _)| provider)
        .collect();
    for provider in signed_in {
        if known_rates.contains(&provider) {
            continue;
        }
        let Ok(catalog) = read(
            "workbuddy_models",
            json!({"provider": provider, "refresh": false}),
        )
        .await
        else {
            continue;
        };
        if catalog.get("models").and_then(rates_from_models).is_none() {
            continue;
        }
        known_rates.insert(provider.clone());
        record_workbuddy_models(config_path, &provider, &catalog);
    }
    observation_facts(config_path) != before
}

/// Keep the gateway's managed-account credit gate armed with no window open.
pub(crate) fn scheduler(app: Shared) -> impl Future<Output = ()> {
    async move {
        let mut known_rates = HashSet::new();
        loop {
            let configured = app
                .core
                .lock()
                .ok()
                .and_then(|core| core.projected().ok())
                .unwrap_or(Value::Null);
            let configured =
                if crate::managed_worker_requirements_in_document(&configured).workbuddy {
                    configured
                } else {
                    Value::Null
                };
            let worker = app.clone();
            let observation_changed =
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let observation_flag = observation_changed.clone();
            let changed = refresh_managed_account_credits(
                &app.file,
                &configured,
                &mut known_rates,
                move |operation, params| {
                    let worker = worker.clone();
                    let observation_flag = observation_flag.clone();
                    async move {
                        let runtime = crate::admin::workbuddy_runtime(&worker)
                            .await
                            .map_err(|error| error)?;
                        let result = runtime
                            .operation(operation, &params)
                            .await
                            .map_err(|error| error.to_string())?;
                        if operation == "workbuddy_status" {
                            if !crate::workbuddy::remember_status(&worker.file, &result).is_empty()
                            {
                                observation_flag.store(true, std::sync::atomic::Ordering::Release);
                            }
                        } else if operation == "workbuddy_models"
                            && let Some(provider) = params["provider"].as_str()
                        {
                            if crate::workbuddy::remember_models(&worker.file, provider, &result) {
                                observation_flag.store(true, std::sync::atomic::Ordering::Release);
                            }
                            let windows = crate::workbuddy::model_windows(&result["models"]);
                            let reasoning =
                                crate::workbuddy::workbuddy_model_reasoning(&result["models"]);
                            if !windows.is_empty() || !reasoning.is_empty() {
                                crate::model_contexts::remember_published(
                                    &worker.file,
                                    provider,
                                    windows.iter().map(|(name, window)| (name.clone(), *window)),
                                    reasoning.into_iter(),
                                );
                            }
                            if !windows.is_empty()
                                && let Ok(mut core) = worker.core.lock()
                            {
                                core.remember_listing_windows(provider, windows);
                            }
                            // Provider catalogs can change the published
                            // reasoning ladders (and windows) the managed
                            // Codex catalog file carries.  The startup sync
                            // may have run before this first live read, so
                            // refresh the sidecar once the reading lands.
                            let _ = crate::client_model_sync::refresh_static_codex_catalog(&worker);
                        }
                        Ok(result)
                    }
                },
            )
            .await;
            let changed = changed || observation_changed.load(std::sync::atomic::Ordering::Acquire);
            if changed && let Ok(mut core) = app.core.lock() {
                let revision = core.advance_projection_revision();
                drop(core);
                app.activity.publish(revision, "managed_account.credits");
            }
            tokio::time::sleep(REFRESH_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn config_path(root: &Path) -> PathBuf {
        root.join(".litellm-runtime/config.yaml")
    }

    fn document(root: &Path) -> Value {
        read_json(&path(&config_path(root))).expect("account credits document")
    }

    fn workbuddy_configuration() -> Value {
        json!({
            "providers": {
                "wb": {
                    "enabled": true,
                    "api_base": "os.environ/YOUNG_ROUTER_WORKBUDDY_BASE",
                    "x-young-router-provider-auth": {
                        "kind": "workbuddy_login",
                        "credential_ref": "wb-account"
                    }
                }
            }
        })
    }

    #[test]
    fn credit_and_rates_merge_under_one_account() {
        let root = tempfile::tempdir().unwrap();
        let config = config_path(root.path());
        assert!(observe_credits(
            &config,
            "workbuddy",
            "workbuddy_login",
            "signed-in",
            Some(&json!({"total": 0, "packages": [{"remain": 0}]})),
            Some("2026-11-27T09:00:00Z"),
        ));
        assert!(observe_rates(
            &config,
            "workbuddy",
            &json!({"glm-5.4": 0.69, "free-model": 0.0}),
            Some("2026-11-27T09:00:00Z"),
        ));
        let document = document(root.path());
        assert_eq!(document["version"], 1);
        let row = &document["accounts"]["workbuddy"];
        assert_eq!(row["auth_kind"], "workbuddy_login");
        assert_eq!(row["state"], "signed-in");
        assert_eq!(row["credits"], json!({"total": 0.0}));
        assert_eq!(row["credits_observed_at"], "2026-11-27T09:00:00Z");
        assert_eq!(row["rates"], json!({"glm-5.4": 0.69, "free-model": 0.0}));
        assert_eq!(row["rates_observed_at"], "2026-11-27T09:00:00Z");
        assert_eq!(stated_credit_total(&row["credits"]), Some(0.0));
        let observations = read_observations(&config);
        assert_eq!(observations["workbuddy"], *row);
    }

    #[test]
    fn unstated_credit_keeps_the_last_stated_total_and_stamp() {
        let root = tempfile::tempdir().unwrap();
        let config = config_path(root.path());
        observe_credits(
            &config,
            "workbuddy",
            "workbuddy_login",
            "signed-in",
            Some(&json!({"total": 0})),
            Some("2026-11-27T09:00:00Z"),
        );
        for credits in [None, Some(json!({"unavailable": true}))] {
            observe_credits(
                &config,
                "workbuddy",
                "workbuddy_login",
                "signed-in",
                credits.as_ref(),
                Some("2026-11-27T09:05:00Z"),
            );
            let row = &document(root.path())["accounts"]["workbuddy"];
            assert_eq!(row["credits"], json!({"total": 0.0}));
            assert_eq!(row["credits_observed_at"], "2026-11-27T09:00:00Z");
        }
    }

    #[test]
    fn signed_out_clears_a_spendable_credit() {
        let root = tempfile::tempdir().unwrap();
        let config = config_path(root.path());
        observe_credits(
            &config,
            "workbuddy",
            "workbuddy_login",
            "signed-in",
            Some(&json!({"total": 0})),
            None,
        );
        observe_credits(
            &config,
            "workbuddy",
            "workbuddy_login",
            "signed-out",
            None,
            None,
        );
        let row = &document(root.path())["accounts"]["workbuddy"];
        assert_eq!(row["state"], "signed-out");
        assert_eq!(row["credits"], Value::Null);
        assert_eq!(row["credits_observed_at"], "");
        assert_eq!(stated_credit_total(&row["credits"]), None);
    }

    #[test]
    fn unlimited_is_never_a_spendable_total() {
        assert_eq!(stated_credit_total(&json!({"unlimited": true})), None);
        assert_eq!(stated_credit_total(&json!({"total": true})), None);
        assert_eq!(stated_credit_total(&json!({"total": "0"})), None);
        assert_eq!(stated_credit_total(&json!({"total": 0})), Some(0.0));
        assert_eq!(
            clean_credits(&json!({"total": 3.5})),
            Some(json!({"total": 3.5}))
        );
        assert_eq!(clean_credits(&json!({"total": true})), None);
        assert_eq!(
            clean_credits(&json!({"unlimited": true})),
            Some(json!({"unlimited": true}))
        );
    }

    #[test]
    fn document_from_another_version_is_not_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let config = config_path(root.path());
        let file = path(&config);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            json!({"version": 99, "accounts": {"workbuddy": {"future": true}}}).to_string(),
        )
        .unwrap();
        assert!(!observe_credits(
            &config,
            "workbuddy",
            "workbuddy_login",
            "signed-in",
            Some(&json!({"total": 0})),
            None,
        ));
        assert_eq!(document(root.path())["version"], 99);
        assert!(read_observations(&config).is_empty());
    }

    #[test]
    fn unreadable_document_is_replaced_by_the_next_observation() {
        let root = tempfile::tempdir().unwrap();
        let config = config_path(root.path());
        let file = path(&config);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "not-json").unwrap();
        assert!(observe_credits(
            &config,
            "workbuddy",
            "workbuddy_login",
            "signed-in",
            Some(&json!({"total": 0})),
            None,
        ));
        assert_eq!(document(root.path())["version"], 1);
        assert_eq!(read_observations(&config).len(), 1);
    }

    #[test]
    fn observation_document_lives_beside_the_runtime_configuration() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join(".litellm-runtime/config.yaml");
        assert_eq!(
            path(&runtime),
            root.path().join(".litellm-runtime/account-credits.json")
        );
        let plain = root.path().join("router.yaml");
        assert_eq!(
            path(&plain),
            root.path().join(".litellm-runtime/account-credits.json")
        );
    }

    #[test]
    fn workbuddy_models_publishes_status_credit_and_rates() {
        let root = tempfile::tempdir().unwrap();
        let config = config_path(root.path());
        assert!(record_workbuddy_models(
            &config,
            "workbuddy",
            &json!({
                "status": {"state": "signed-in", "credits": {"total": 0}},
                "models": [
                    {"id": "glm-5.4", "creditMultiplier": 0.69},
                    {"id": "free-model", "billing": {"credits": "x0.0 credits"}},
                    {"id": "unpriced"}
                ]
            }),
        ));
        let row = &document(root.path())["accounts"]["workbuddy"];
        assert_eq!(row["credits"], json!({"total": 0.0}));
        assert_eq!(row["rates"], json!({"free-model": 0.0, "glm-5.4": 0.69}));
        assert!(
            row["credits_observed_at"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        record_workbuddy_models(
            &config,
            "workbuddy",
            &json!({"status": {"state": "signed-in"}, "models": [{"id": "unpriced"}]}),
        );
        assert_eq!(
            document(root.path())["accounts"]["workbuddy"]["rates"],
            json!({"free-model": 0.0, "glm-5.4": 0.69})
        );
    }

    #[test]
    fn workbuddy_models_publishes_and_clears_paid_fallbacks() {
        let root = tempfile::tempdir().unwrap();
        let config = config_path(root.path());
        record_workbuddy_models(
            &config,
            "workbuddy",
            &json!({
                "status": {"state": "signed-in"},
                "models": [
                    {"id": "free", "creditMultiplier": 0.0, "paidFallbackId": "paid"}
                ]
            }),
        );
        assert_eq!(
            document(root.path())["accounts"]["workbuddy"]["paid_fallbacks"],
            json!({"free": "paid"})
        );
        assert_eq!(
            paid_fallback_for(&config, "workbuddy", "free"),
            Some(Some("paid".into()))
        );
        record_workbuddy_models(
            &config,
            "workbuddy",
            &json!({"models": [{"id": "free", "creditMultiplier": 0.0}]}),
        );
        assert_eq!(
            document(root.path())["accounts"]["workbuddy"]["paid_fallbacks"],
            json!({})
        );
        assert_eq!(paid_fallback_for(&config, "workbuddy", "free"), Some(None));
    }

    #[test]
    fn model_rate_reads_all_catalog_spellings() {
        assert_eq!(model_rate(&json!({"rate": 0.69})), Some(0.69));
        assert_eq!(model_rate(&json!({"creditMultiplier": 0.0})), Some(0.0));
        assert_eq!(
            model_rate(&json!({"billing": {"credits": "x0.79 credits"}})),
            Some(0.79)
        );
        assert_eq!(
            model_rate(&json!({"billing": {"credits": "0.5 Credit"}})),
            Some(0.5)
        );
        assert_eq!(model_rate(&json!({"billing": {"free": true}})), Some(0.0));
        assert_eq!(model_rate(&json!({"billing": {"credits": "-1"}})), None);
        assert_eq!(model_rate(&json!({"creditMultiplier": -0.5})), None);
        assert_eq!(model_rate(&json!({"id": "missing"})), None);
    }

    #[tokio::test]
    async fn headless_refresh_publishes_zero_credit_and_rates_once() {
        let root = tempfile::tempdir().unwrap();
        let config = config_path(root.path());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let read = move |operation: &'static str, params: Value| {
            let seen = seen.clone();
            async move {
                seen.lock()
                    .unwrap()
                    .push((operation.to_owned(), params.clone()));
                Ok(match operation {
                    "workbuddy_status" => json!({
                        "available": true,
                        "providers": {
                            "workbuddy": {
                                "state": "signed-in",
                                "nickname": "Example",
                                "domain": "workbuddy.cn",
                                "credits": {"total": 0.0, "packages": []}
                            },
                            "workbuddy-global": {"state": "signed-out"}
                        }
                    }),
                    "workbuddy_models" => json!({
                        "available": true,
                        "status": {"state": "signed-in", "credits": {"total": 0.0}},
                        "models": [
                            {"id": "minimax-m4", "creditMultiplier": 0.5},
                            {"id": "free-model", "creditMultiplier": 0.0}
                        ]
                    }),
                    _ => Value::Null,
                })
            }
        };
        let mut known = HashSet::new();
        let configured = workbuddy_configuration();
        assert!(refresh_managed_account_credits(&config, &configured, &mut known, read).await);
        let saved = document(root.path());
        let row = &saved["accounts"]["workbuddy"];
        assert_eq!(row["state"], "signed-in");
        assert_eq!(row["credits"], json!({"total": 0.0}));
        assert!(
            row["credits_observed_at"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(row["rates"], json!({"minimax-m4": 0.5, "free-model": 0.0}));
        assert_eq!(saved["accounts"]["workbuddy-global"]["state"], "signed-out");
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert_eq!(calls.lock().unwrap()[0].0, "workbuddy_status");
        assert_eq!(calls.lock().unwrap()[0].1["refresh"], true);
        assert_eq!(calls.lock().unwrap()[1].0, "workbuddy_models");
        assert_eq!(calls.lock().unwrap()[1].1["provider"], "workbuddy");
        assert_eq!(calls.lock().unwrap()[1].1["refresh"], false);

        let read_again = {
            let seen = calls.clone();
            move |operation: &'static str, params: Value| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push((operation.to_owned(), params));
                    Ok(if operation == "workbuddy_status" {
                        json!({
                            "available": true,
                            "providers": {
                                "workbuddy": {
                                    "state": "signed-in",
                                    "nickname": "Example",
                                    "domain": "workbuddy.cn",
                                    "credits": {"total": 0.0, "packages": []}
                                }
                            }
                        })
                    } else {
                        Value::Null
                    })
                }
            }
        };
        assert!(
            !refresh_managed_account_credits(&config, &configured, &mut known, read_again).await
        );
        assert_eq!(calls.lock().unwrap().len(), 3);
        assert_eq!(calls.lock().unwrap()[2].0, "workbuddy_status");
        assert_eq!(
            document(root.path())["accounts"]["workbuddy"]["credits"],
            json!({"total": 0.0})
        );
    }

    #[tokio::test]
    async fn refresh_skips_unconfigured_or_unavailable_accounts() {
        let root = tempfile::tempdir().unwrap();
        let config = config_path(root.path());
        let calls = Arc::new(Mutex::new(0usize));
        let seen = calls.clone();
        let ordinary = json!({
            "providers": {
                "relay": {
                    "enabled": true,
                    "api_base": "https://example.test/v1",
                    "x-young-router-provider-auth": {"kind": "api_key"}
                }
            }
        });
        let mut known = HashSet::new();
        let untouched = {
            let seen = seen.clone();
            move |_operation: &'static str, _params: Value| {
                let seen = seen.clone();
                async move {
                    *seen.lock().unwrap() += 1;
                    Ok(json!({"available": true, "providers": {}}))
                }
            }
        };
        assert!(!refresh_managed_account_credits(&config, &ordinary, &mut known, untouched).await);
        assert_eq!(*calls.lock().unwrap(), 0);
        assert!(!path(&config).exists());

        let unavailable = {
            let seen = seen.clone();
            move |_operation: &'static str, _params: Value| {
                let seen = seen.clone();
                async move {
                    *seen.lock().unwrap() += 1;
                    Ok(json!({"available": false, "providers": {}}))
                }
            }
        };
        assert!(
            !refresh_managed_account_credits(
                &config,
                &workbuddy_configuration(),
                &mut known,
                unavailable
            )
            .await
        );
        assert_eq!(*calls.lock().unwrap(), 1);
        assert!(!path(&config).exists());
    }
}
