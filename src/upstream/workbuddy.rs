//! In-process WorkBuddy account and catalog handling.
#[path = "workbuddy/auth.rs"]
mod auth;
#[path = "workbuddy/client.rs"]
mod client;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const CN: &str = "workbuddy";
pub const GLOBAL: &str = "workbuddy-global";
pub const PROVIDERS: &[&str] = &[CN, GLOBAL];
pub const SERVICE_ACCOUNT_RECHECK_KEY: &str = "YOUNG_ROUTER_SERVICE_ACCOUNT_RECHECK_SECONDS";
const DEFAULT_SERVICE_ACCOUNT_RECHECK_SECONDS: f64 = 60.0;
const STATUS_TTL: Duration = Duration::from_secs(20);
const MODELS_TTL: Duration = Duration::from_secs(120);

type ObservationStore = BTreeMap<PathBuf, BTreeMap<String, Value>>;

fn observations() -> &'static Mutex<ObservationStore> {
    static OBSERVATIONS: OnceLock<Mutex<ObservationStore>> = OnceLock::new();
    OBSERVATIONS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn now_epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or_default()
}

fn string_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Bool(value)) => {
            if *value {
                "True".into()
            } else {
                "False".into()
            }
        }
        Some(value) => value.to_string(),
    }
}

fn observation_facts(record: Option<&Value>) -> Option<Value> {
    let record = record?.as_object()?;
    if record.is_empty() {
        return None;
    }
    Some(Value::Object(
        record
            .iter()
            .filter(|(key, _)| key.as_str() != "observed_at")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    ))
}

fn auth_kind(provider: &str) -> Option<&'static str> {
    match provider {
        CN => Some("workbuddy_login"),
        GLOBAL => Some("workbuddy_global_login"),
        _ => None,
    }
}

/// Record one live account answer in process memory.
///
/// Returns whether the facts a provider row draws changed.  Every live read
/// still restamps `observed_at`; only a new fact advances the shared revision.
pub(crate) fn remember_entry(config: &Path, provider: &str, entry: &Value) -> bool {
    let Some(kind) = auth_kind(provider) else {
        return false;
    };
    if !entry.is_object() {
        return false;
    }
    let state = string_value(entry.get("state"));
    if state.is_empty() {
        return false;
    }
    let mut store = observations()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let provider_records = store.entry(config.to_path_buf()).or_default();
    let previous = provider_records.get(provider).cloned();
    let stated_credits = entry.get("credits");
    let credits_are_stated = stated_credits.is_some_and(|credits| {
        credits.as_object().is_some_and(|credits| {
            credits.contains_key("total") || credits.get("unlimited") == Some(&Value::Bool(true))
        })
    });
    let credits = if credits_are_stated {
        stated_credits.cloned().unwrap_or_else(|| json!({}))
    } else {
        previous
            .as_ref()
            .and_then(|record| record.get("credits"))
            .filter(|credits| credits.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}))
    };
    let record = json!({
        "state": state,
        "nickname": string_value(entry.get("nickname")),
        "domain": string_value(entry.get("domain")),
        "signInSource": string_value(entry.get("signInSource")),
        "appProfile": string_value(entry.get("appProfile")),
        "credits": credits,
        "observed_at": now_epoch_seconds(),
    });
    let changed = observation_facts(previous.as_ref()) != observation_facts(Some(&record));
    provider_records.insert(provider.to_owned(), record);
    drop(store);
    let _ = crate::account_credits::observe_credits(
        config,
        provider,
        kind,
        &state,
        stated_credits,
        None,
    );
    changed
}

/// Record every account carried by one live status document.
pub(crate) fn remember_status(config: &Path, document: &Value) -> Vec<String> {
    let Some(providers) = document.get("providers").and_then(Value::as_object) else {
        return Vec::new();
    };
    providers
        .iter()
        .filter(|(provider, entry)| {
            PROVIDERS.contains(&provider.as_str())
                && entry.is_object()
                && remember_entry(config, provider, entry)
        })
        .map(|(provider, _)| provider.clone())
        .collect()
}

/// Record the account statement riding a live catalog answer.
pub(crate) fn remember_models(config: &Path, provider: &str, document: &Value) -> bool {
    document
        .get("status")
        .is_some_and(|status| remember_entry(config, provider, status))
}

pub(crate) fn observed(config: &Path, provider: &str) -> Option<Value> {
    observations()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(config)
        .and_then(|providers| providers.get(provider))
        .cloned()
}

pub(crate) fn observed_age_seconds(config: &Path, provider: &str) -> Option<f64> {
    let observed = observed(config, provider)?;
    let stamped = observed
        .get("observed_at")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())?;
    Some((now_epoch_seconds() - stamped).max(0.0))
}

pub(crate) fn projection_status(config: &Path, provider: &str) -> (&'static str, bool) {
    let observed = observed(config, provider);
    let state = observed
        .as_ref()
        .map(|record| string_value(record.get("state")))
        .unwrap_or_default();
    let normalized = state.trim().replace('-', "_");
    let status = match normalized.as_str() {
        "signed_in" => "signed_in",
        "signed_out" => "signed_out",
        "authorizing" => "authorizing",
        "expired" => "expired",
        "error" => "error",
        "unsupported" => "unsupported",
        _ => "signed_out",
    };
    (status, state == "signed-in")
}

pub(crate) fn recheck_seconds(settings: &crate::runtime::Runtime) -> f64 {
    settings
        .fresh_value(SERVICE_ACCOUNT_RECHECK_KEY)
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(DEFAULT_SERVICE_ACCOUNT_RECHECK_SECONDS)
}

pub(crate) fn recent_status(
    config: &Path,
    provider: &str,
    settings: &crate::runtime::Runtime,
) -> Option<Value> {
    let window = recheck_seconds(settings);
    if window <= 0.0 {
        return None;
    }
    let observed = observed(config, provider)?;
    if string_value(observed.get("state")).is_empty() {
        return None;
    }
    let stamped = observed
        .get("observed_at")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())?;
    if now_epoch_seconds() - stamped >= window {
        return None;
    }
    Some(json!({
        "available": true,
        "providers": {provider: observed},
    }))
}

fn catalog_entry_for_selector<'a>(
    entries: &[&'a serde_json::Map<String, Value>],
    selector: &str,
) -> Option<&'a serde_json::Map<String, Value>> {
    let id =
        |entry: &&serde_json::Map<String, Value>| string_value(entry.get("id")).trim().to_owned();
    let field_matches = |entry: &&serde_json::Map<String, Value>, key: &str, label: &str| {
        string_value(entry.get(key)).trim() == label
    };
    if let Some(entry) = entries.iter().find(|entry| id(entry) == selector) {
        return Some(*entry);
    }
    let name_matches: Vec<_> = entries
        .iter()
        .filter(|entry| field_matches(entry, "name", selector))
        .collect();
    if name_matches.len() == 1 {
        return Some(*name_matches[0]);
    }
    let public_matches: Vec<_> = entries
        .iter()
        .filter(|entry| field_matches(entry, "publicName", selector))
        .collect();
    if public_matches.len() == 1 {
        return Some(*public_matches[0]);
    }
    let label_and_id = selector.strip_suffix(')')?.rsplit_once(" (")?;
    let entry = entries
        .iter()
        .find(|entry| id(entry) == label_and_id.1.trim())?;
    ["name", "publicName"]
        .into_iter()
        .any(|key| field_matches(entry, key, label_and_id.0.trim()))
        .then_some(*entry)
}

fn imported_model_rate(entry: &serde_json::Map<String, Value>) -> f64 {
    entry
        .get("creditMultiplier")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.)
        .unwrap_or(f64::INFINITY)
}

fn imported_model_is_paid(entry: &serde_json::Map<String, Value>) -> bool {
    let rate = imported_model_rate(entry);
    rate.is_finite() && rate > 0.
}

fn cheapest_imported_paid<'a>(
    group: &[&'a serde_json::Map<String, Value>],
) -> Option<&'a serde_json::Map<String, Value>> {
    let mut sorted = group.to_vec();
    sorted.sort_by(|a, b| imported_model_rate(a).total_cmp(&imported_model_rate(b)));
    sorted
        .into_iter()
        .find(|entry| imported_model_is_paid(entry))
}

/// Shape one account's live catalog as the rows a new provider imports.
pub(crate) fn imported_models(
    document: &Value,
    display: &str,
    selected: Option<&[String]>,
) -> Result<Vec<Value>, String> {
    let entries: Vec<_> = document
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|entry| !string_value(entry.get("id")).trim().is_empty())
        .collect();
    let selected_ids = if let Some(selected) = selected {
        let mut wanted = std::collections::HashSet::new();
        for selector in selected {
            let entry = catalog_entry_for_selector(&entries, selector.trim())
                .ok_or_else(|| "The service catalog no longer lists a selected model".to_owned())?;
            wanted.insert(string_value(entry.get("id")).trim().to_owned());
        }
        Some(wanted)
    } else {
        None
    };

    // Variants share one display name. The upstream roster keeps a default
    // import to the cheapest row plus its cheapest paid peer; an explicit
    // selection keeps every selected row in catalog order and still appends
    // the cheapest finite positive peer when the selection names no paid tier.
    let mut groups: Vec<Vec<&serde_json::Map<String, Value>>> = Vec::new();
    let mut indices = BTreeMap::new();
    for entry in &entries {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| entry["id"].as_str().unwrap_or_default());
        let index = *indices.entry(name.to_owned()).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(entry);
    }
    let mut entries = Vec::new();
    for group in &groups {
        if let Some(wanted) = &selected_ids {
            let enabled: Vec<_> = group
                .iter()
                .copied()
                .filter(|entry| wanted.contains(string_value(entry.get("id")).trim()))
                .collect();
            if enabled.is_empty() {
                continue;
            }
            let has_paid = enabled.iter().any(|entry| imported_model_is_paid(entry));
            entries.extend(enabled);
            if !has_paid && let Some(paid) = cheapest_imported_paid(group) {
                entries.push(paid);
            }
        } else {
            let mut sorted = group.to_vec();
            sorted.sort_by(|a, b| imported_model_rate(a).total_cmp(&imported_model_rate(b)));
            let cheapest = sorted[0];
            entries.push(cheapest);
            if imported_model_rate(cheapest) == 0.
                && let Some(paid) = cheapest_imported_paid(group)
            {
                entries.push(paid);
            }
        }
    }
    if entries.is_empty() && selected.is_none() {
        return Err(format!("The {display} account reported no models"));
    }
    // Public route lookup is case-insensitive, so display labels that differ
    // only by case must still receive distinct names. The upstream model ids
    // themselves remain byte-for-byte unchanged in `upstream_model`.
    let mut taken = std::collections::BTreeSet::new();
    let mut models = Vec::new();
    for entry in entries {
        let model_id = string_value(entry.get("id")).trim().to_owned();
        let preferred = ["name", "publicName"]
            .into_iter()
            .map(|key| string_value(entry.get(key)).trim().to_owned())
            .find(|name| !name.is_empty())
            .unwrap_or_default();
        let base = if preferred.is_empty() {
            model_id.clone()
        } else {
            preferred
        };
        let mut name = base.clone();
        let mut suffix = 2usize;
        while !taken.insert(name.to_lowercase()) {
            name = format!("{base} ({suffix})");
            suffix += 1;
        }
        let mut model = json!({
            "name": name,
            "upstream_model": model_id,
            "enabled": true,
            "order": 0,
        });
        if let Some(paid_id) = entry
            .get("paidFallbackId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|paid_id| !paid_id.is_empty() && *paid_id != model_id)
        {
            model["paidFallbackId"] = json!(paid_id);
        }
        models.push(model);
    }
    Ok(models)
}

fn positive_catalog_int(value: &Value) -> Option<u64> {
    match value {
        Value::Array(values) => values.iter().filter_map(positive_catalog_int).max(),
        Value::Bool(_) | Value::Null => None,
        value => crate::providers::positive_int(value),
    }
}

/// The largest context window each catalog entry states.
pub(crate) fn model_windows(models: &Value) -> BTreeMap<String, u64> {
    let mut windows = BTreeMap::new();
    for entry in models.as_array().into_iter().flatten() {
        let id = string_value(entry.get("id")).trim().to_owned();
        if id.is_empty() {
            continue;
        }
        let window = [
            "maxInputTokens",
            "supportedContextWindows",
            "contextWindow",
            "context_window",
            "context_length",
            "defaultContextWindow",
            "max_input_tokens",
        ]
        .into_iter()
        .filter_map(|key| entry.get(key).and_then(positive_catalog_int))
        .max();
        if let Some(window) = window {
            windows.insert(id, window);
        }
    }
    windows
}

fn published_reasoning(entry: &Value) -> Option<Value> {
    let raw = entry.get("reasoning")?.as_object()?;
    let declared_efforts = raw
        .get("supportedEfforts")
        .or_else(|| raw.get("supported_efforts"))
        .or_else(|| raw.get("supportedReasoningLevels"))
        .and_then(Value::as_array);
    // The singular spelling (`effort` alone) names the model's DEFAULT tier.
    // Live probes on both gateways show these models answer every level of the
    // ladder, so the staged library folds a known singular effort into the
    // full vocabulary and treats thinking as disableable.
    const SINGULAR_LADDER: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
    let singular = raw.get("effort").and_then(Value::as_str).map(str::trim);
    let singular_form = singular.is_some()
        && declared_efforts.is_none()
        && !raw.get("defaultEffort").is_some_and(Value::is_string)
        && !raw.get("canDisableThinking").is_some_and(Value::is_boolean);
    let folded: Vec<Value>;
    let efforts: &Vec<Value> = match declared_efforts {
        Some(efforts) => efforts,
        None => {
            let effort = singular?;
            folded = if SINGULAR_LADDER.contains(&effort) {
                SINGULAR_LADDER.iter().map(|level| json!(level)).collect()
            } else {
                vec![json!(effort)]
            };
            &folded
        }
    };
    let mut present = HashSet::new();
    for effort in efforts {
        let Some(effort) = effort.as_str() else {
            continue;
        };
        let mut spelling = effort.trim().to_lowercase();
        if spelling == "off" {
            spelling = "none".into();
        }
        if crate::model_contexts::REASONING_LEVELS.contains(&spelling.as_str()) {
            present.insert(spelling);
        }
    }
    let mut levels: Vec<String> = crate::model_contexts::REASONING_LEVELS
        .iter()
        .filter(|level| present.contains(**level))
        .map(|level| (*level).to_owned())
        .collect();
    let can_disable = raw
        .get("canDisableThinking")
        .or_else(|| raw.get("can_disable_thinking"))
        .and_then(Value::as_bool)
        .or(if singular_form { Some(true) } else { None });
    match can_disable {
        Some(false) => levels.retain(|level| level != "none"),
        Some(true) if !levels.iter().any(|level| level == "none") => {
            levels.insert(0, "none".into());
        }
        _ => {}
    }
    if levels.is_empty() {
        return None;
    }
    let mut fact = serde_json::Map::new();
    fact.insert("reasoning".into(), true.into());
    fact.insert(
        "supported_reasoning_levels".into(),
        Value::Array(levels.iter().cloned().map(Value::String).collect()),
    );
    if let Some(default) = raw
        .get("defaultEffort")
        .or_else(|| raw.get("default_effort"))
        .and_then(Value::as_str)
        .or(singular)
    {
        let mut default = default.trim().to_lowercase();
        if default == "off" {
            default = "none".into();
        }
        if levels.contains(&default) {
            fact.insert("default_reasoning_level".into(), default.into());
        }
    }
    Some(Value::Object(fact))
}

/// Reasoning ladders one live catalog states per upstream model id.
pub(crate) fn model_reasoning(models: &Value) -> BTreeMap<String, Value> {
    let mut readings = BTreeMap::new();
    for entry in models.as_array().into_iter().flatten() {
        let id = string_value(entry.get("id")).trim().to_owned();
        if id.is_empty() {
            continue;
        }
        if let Some(fact) = published_reasoning(entry) {
            readings.insert(id, fact);
        }
    }
    readings
}

/// WorkBuddy publishes the gateway's full effort vocabulary when a catalog
/// entry names one effort.  The singular value is the default, not the only
/// tier the model accepts.
fn expand_workbuddy_reasoning(fact: Value) -> Value {
    let Some(levels) = fact["supported_reasoning_levels"].as_array() else {
        return fact;
    };
    let named = levels
        .iter()
        .filter_map(Value::as_str)
        .filter(|level| *level != "none")
        .count();
    if named != 1 {
        return fact;
    }
    let had_none = levels.iter().any(|level| level == "none");
    let mut levels: Vec<Value> = ["low", "medium", "high", "xhigh", "max"]
        .into_iter()
        .map(|level| Value::String(level.to_owned()))
        .collect();
    if had_none {
        levels.insert(0, Value::String("none".into()));
    }
    let mut fact = fact.as_object().cloned().unwrap_or_default();
    fact.insert("supported_reasoning_levels".into(), Value::Array(levels));
    Value::Object(fact)
}

/// Reasoning ladders WorkBuddy's live catalog states per upstream model id.
pub(crate) fn workbuddy_model_reasoning(models: &Value) -> BTreeMap<String, Value> {
    model_reasoning(models)
        .into_iter()
        .map(|(model, fact)| (model, expand_workbuddy_reasoning(fact)))
        .collect()
}

fn display_name(provider: &str) -> &'static str {
    match provider {
        GLOBAL => "WorkBuddy Global",
        _ => "WorkBuddy",
    }
}

/// Write the desktop sign-in as a plain document for a gateway host: the file
/// the app itself reads, with every sealed field opened and every other key
/// preserved verbatim. The file is 0600; the answer names the source, the
/// login domain, a masked account and the expiry, and nothing secret.
pub async fn export_desktop_credential(out: &Path) -> Result<Value> {
    let (source, text, credential) = auth::export_plain(false).await?;
    let directory = out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // A temporary file beside the target is 0600 and lands atomically.
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    std::io::Write::write_all(&mut temporary, text.as_bytes())?;
    temporary.persist(out)?;
    let expires_at = chrono::DateTime::from_timestamp_millis(credential.expires_at_ms as i64);
    let mut account: String = credential
        .nickname
        .unwrap_or_default()
        .chars()
        .take(2)
        .collect();
    if !account.is_empty() {
        account.push('…');
    }
    Ok(json!({
        "out": out.display().to_string(),
        "source": source.display().to_string(),
        "domain": credential.domain,
        "account": account,
        "expires_at": expires_at.map(|at| at.to_rfc3339()),
        "expired": expires_at.is_some_and(|at| at <= chrono::Utc::now()),
    }))
}

/// Serializes the tests that point the desktop scan at their own files.
#[cfg(test)]
pub(super) static AUTH_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Default)]
struct Cache {
    status_cache: Option<(Instant, Value)>,
    models_cache: HashMap<String, (Instant, Value)>,
}
pub struct Runtime {
    regions: [client::Region; 2],
    client: reqwest::Client,
    cache: Mutex<Cache>,
}
impl Runtime {
    pub fn start(_root: &Path) -> Result<Self> {
        Ok(Self {
            regions: [client::Region::load(CN), client::Region::load(GLOBAL)],
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .build()?,
            cache: Mutex::default(),
        })
    }
    pub fn environment(&self) -> Vec<(String, String)> {
        let mut env = Vec::new();
        for (stem, region) in ["YOUNG_ROUTER_WORKBUDDY", "YOUNG_ROUTER_WORKBUDDY_GLOBAL"]
            .into_iter()
            .zip(&self.regions)
        {
            env.push((format!("{stem}_BASE"), region.base.clone()));
            env.push((format!("{stem}_KEY"), "workbuddy-managed".into()));
        }
        env
    }
    pub async fn credential(&self, provider: &str, base: &str) -> Option<String> {
        let region = self
            .regions
            .iter()
            .find(|r| r.provider == provider && r.base == base.trim_end_matches('/'))?;
        region.auth.state().await.ok().flatten()
    }
    pub fn clear_cache(&self) {
        *self.cache.lock().unwrap() = Cache::default();
    }
    async fn status(&self, region: &client::Region) -> Value {
        match region.read(&self.client, false).await {
            Ok(value) => value,
            Err(_) => region.status("error"),
        }
    }
    pub async fn operation(&self, method: &str, params: &Value) -> Result<Value> {
        let requested = params.get("provider").and_then(Value::as_str);
        let provider = requested
            .map(|provider| provider.trim().to_ascii_lowercase())
            .unwrap_or_else(|| CN.to_owned());
        anyhow::ensure!(
            PROVIDERS.contains(&provider.as_str()),
            "unknown WorkBuddy provider"
        );
        let provider = provider.as_str();
        let refresh = params["refresh"] == true || crate::config::gateway_profile();
        if method == "workbuddy_status" && !refresh {
            let cached = self
                .cache
                .lock()
                .unwrap()
                .status_cache
                .as_ref()
                .filter(|(stamped, _)| stamped.elapsed() < STATUS_TTL)
                .map(|(_, cached)| cached.clone());
            if let Some(mut cached) = cached {
                cached["operation"] = json!(method);
                return Ok(cached);
            }
        }
        if method == "workbuddy_models" && !refresh {
            let cached = self
                .cache
                .lock()
                .unwrap()
                .models_cache
                .get(provider)
                .filter(|(stamped, _)| stamped.elapsed() < MODELS_TTL)
                .map(|(_, cached)| cached.clone());
            if let Some(mut cached) = cached {
                cached["operation"] = json!(method);
                cached["provider"] = json!(provider);
                return Ok(cached);
            }
        }

        if method == "workbuddy_status" {
            let (cn, global) =
                tokio::join!(self.status(&self.regions[0]), self.status(&self.regions[1]));
            let result = json!({"operation":method,"available":true,"detail":"","providers":{(CN):cn,(GLOBAL):global}});
            let mut cache = self.cache.lock().unwrap();
            cache.status_cache = Some((Instant::now(), result.clone()));
            if refresh {
                cache.models_cache.clear();
            }
            return Ok(result);
        }
        if method == "workbuddy_models" {
            let region = &self.regions[usize::from(provider == GLOBAL)];
            let mut status = region.read(&self.client, true).await?;
            if status["state"] == "signed-in" {
                let balance = self.status(region).await;
                // A failed credit read leaves the account signed in with its
                // balance unavailable, the way the worker's refresh does.
                if balance["state"] == "signed-in" && balance["credits"].is_object() {
                    status["credits"] = balance["credits"].clone();
                }
            }
            let models = status
                .as_object_mut()
                .unwrap()
                .remove("models")
                .unwrap_or_else(|| json!([]));
            let signed_in = status["state"] == "signed-in";
            let detail = if signed_in {
                ""
            } else {
                status["reason"].as_str().unwrap_or("signed_out")
            };
            let result = json!({"operation":method,"provider":provider,"display_name":display_name(provider),"available":signed_in,"detail":detail,"source":"live","fetched_at_ms":(now_epoch_seconds()*1000.) as u64,"models":models,"status":status});
            let mut cache = self.cache.lock().unwrap();
            cache.status_cache = None;
            if models.as_array().is_some_and(|a| !a.is_empty()) {
                cache
                    .models_cache
                    .insert(provider.to_owned(), (Instant::now(), result.clone()));
            } else {
                cache.models_cache.remove(provider);
            }
            return Ok(result);
        }
        anyhow::ensure!(method == "workbuddy_login", "Unknown WorkBuddy operation");
        self.clear_cache();
        Ok(auth::open_app(provider).await)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_import_keeps_cheapest_paid_peer_and_explicit_variants() {
        let doc = json!({"models":[
            {"id":"unknown","name":"A"}, {"id":"high","name":"A","creditMultiplier":1},
            {"id":"free","name":"A","creditMultiplier":0}, {"id":"low","name":"A","creditMultiplier":0.03},
            {"id":"tie","name":"A","creditMultiplier":0.03}
        ]});
        let ids = |selected: Option<&[String]>| {
            imported_models(&doc, "CN", selected)
                .unwrap()
                .into_iter()
                .map(|m| m["upstream_model"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(None), ["free", "low"]);
        assert_eq!(ids(Some(&["high".into(), "tie".into()])), ["high", "tie"]);
        let free = ["free".to_string()];
        let unknown = ["unknown".to_string()];
        let unknown_and_free = ["unknown".to_string(), "free".to_string()];
        let free_and_high = ["free".to_string(), "high".to_string()];
        let low = ["low".to_string()];
        assert_eq!(ids(Some(&free)), ["free", "low"]);
        assert_eq!(ids(Some(&unknown)), ["unknown", "low"]);
        assert_eq!(ids(Some(&unknown_and_free)), ["unknown", "free", "low"]);
        assert_eq!(ids(Some(&free_and_high)), ["high", "free"]);
        assert_eq!(ids(Some(&low)), ["low"]);
    }

    #[test]
    fn imported_models_keep_the_official_paid_fallback_id() {
        let doc = json!({"models":[
            {"id":"free","name":"Free","creditMultiplier":0,"paidFallbackId":"paid"},
            {"id":"paid","name":"Free","creditMultiplier":0.2}
        ]});
        let imported = imported_models(&doc, "CN", Some(&["free".into()])).unwrap();
        assert_eq!(imported.len(), 2);
        assert_eq!(imported[0]["upstream_model"], "free");
        assert_eq!(imported[0]["paidFallbackId"], "paid");
        assert!(imported[1].get("paidFallbackId").is_none());
    }

    #[test]
    fn imported_models_preserve_display_case_and_match_name_selectors() {
        let doc = json!({"models":[
            {"id":"DeepSeek-V4.1-Flash","name":"DeepSeek-V4.1-Flash","publicName":"deepseek-v4.1-flash","creditMultiplier":0},
            {"id":"deepseek-v4.1-flash-sg","name":"deepseek-v4.1-flash","publicName":"DeepSeek-V4.1-Flash","creditMultiplier":0.03},
            {"id":"DEEPSEEK-V4.1-FLASH","name":"DEEPSEEK-V4.1-FLASH","creditMultiplier":1.0}
        ]});
        let all = imported_models(&doc, "CN", None).unwrap();
        let rows: Vec<_> = all
            .iter()
            .map(|row| {
                (
                    row["name"].as_str().unwrap().to_owned(),
                    row["upstream_model"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("DeepSeek-V4.1-Flash".into(), "DeepSeek-V4.1-Flash".into()),
                (
                    "deepseek-v4.1-flash (2)".into(),
                    "deepseek-v4.1-flash-sg".into()
                ),
                (
                    "DEEPSEEK-V4.1-FLASH (3)".into(),
                    "DEEPSEEK-V4.1-FLASH".into()
                ),
            ]
        );

        let selected = ["DeepSeek-V4.1-Flash".to_owned()];
        let selected = imported_models(&doc, "CN", Some(&selected)).unwrap();
        let ids: Vec<&str> = selected
            .iter()
            .filter_map(|row| row["upstream_model"].as_str())
            .collect();
        assert_eq!(ids, ["DeepSeek-V4.1-Flash"]);
    }

    #[test]
    fn workbuddy_catalog_reasoning_expands_single_named_effort() {
        let models = json!([
            {"id":"hy4flash","reasoning":{"supportedEfforts":["high"],"defaultEffort":"high","canDisableThinking":true}},
            {"id":"multi","reasoning":{"supported_efforts":["off","high","low"],"can_disable_thinking":false,"default_effort":"low"}},
            {"id":"none-only","reasoning":{"supportedReasoningLevels":["off"]}},
            {"id":"missing","reasoning":{}},
            {"id":"not-object","reasoning":true}
        ]);
        let readings = workbuddy_model_reasoning(&models);
        assert_eq!(readings.len(), 3);
        assert_eq!(
            readings["hy4flash"]["supported_reasoning_levels"],
            json!(["none", "low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(readings["hy4flash"]["default_reasoning_level"], "high");
        assert_eq!(
            readings["multi"]["supported_reasoning_levels"],
            json!(["low", "high"])
        );
        assert_eq!(readings["multi"]["default_reasoning_level"], "low");
        assert_eq!(
            readings["none-only"]["supported_reasoning_levels"],
            json!(["none"])
        );
        assert_eq!(
            model_reasoning(&models)["hy4flash"]["supported_reasoning_levels"],
            json!(["none", "high"])
        );
    }
    #[test]
    fn singular_effort_folds_into_the_full_ladder() {
        let models = json!([
            {"id":"deepseek-v4.1-flash","reasoning":{"effort":"high","summary":"auto"}},
            {"id":"unknown-effort","reasoning":{"effort":"weird"}}
        ]);
        let readings = workbuddy_model_reasoning(&models);
        assert_eq!(
            readings["deepseek-v4.1-flash"]["supported_reasoning_levels"],
            json!(["none", "low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(
            readings["deepseek-v4.1-flash"]["default_reasoning_level"],
            "high"
        );
        assert_eq!(
            readings["unknown-effort"]["supported_reasoning_levels"],
            json!(["none"])
        );
    }
}
