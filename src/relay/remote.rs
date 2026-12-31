use super::{BAD, CONFLICT, Failure, IO, list, origin, parse, read, rows, save, text};
use crate::Shared;
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use reqwest::{Client, Method};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::Mutex;
mod http;
pub mod login;
pub mod maintenance;
pub mod mutations;
mod recovery;
pub(crate) use http::{RelayHttp, RelayResponse};
const IMPORT: Failure = (
    "relay_import_failed",
    "Cannot import the selected relay resources",
);
const CATALOG_UNAVAILABLE: Failure = ("domain_error", "Relay API key material is unavailable");
const CREDENTIAL_UNAVAILABLE: Failure = (
    "domain_error",
    "The requested relay credential is unavailable",
);
const RELAY_ACCOUNT_UNAVAILABLE: Failure = ("domain_error", "Relay account is unavailable");
const RELAY_RESOURCE_UNAVAILABLE: Failure = (
    "domain_error",
    "The selected relay API resource is unavailable",
);
const BINDING_UNAVAILABLE: Failure = (
    "relay_binding_failed",
    "A linked relay binding could not be resolved",
);
pub(crate) const RATE_LIMITED: Failure = ("relay_rate_limited", "Relay requests are paused");
async fn detection_probe(
    http: &RelayHttp,
    client: &Client,
    origin: &str,
    path: &str,
) -> Result<(u16, Option<Value>), Failure> {
    let response = match http.probe(client, origin, path).await {
        Ok(response) => response,
        Err(error) if error == RATE_LIMITED => return Err(error),
        Err(_) => return Ok((0, None)),
    };
    let payload = serde_json::from_slice::<Value>(&response.body)
        .ok()
        .filter(Value::is_object);
    Ok((response.status, payload))
}

pub(crate) async fn detect_type(app: &Shared, payload: &Value) -> Result<Value, Failure> {
    let object = payload.as_object().ok_or(BAD)?;
    if object.len() != 1 || !object.contains_key("origin") {
        return Err(BAD);
    }
    let origin = origin(&payload["origin"])?;
    let (status, body) =
        detection_probe(&app.relay_http, &app.client, &origin, "/api/status").await?;
    if (200..300).contains(&status)
        && body
            .as_ref()
            .is_some_and(|body| body.get("success").is_some_and(Value::is_boolean))
    {
        return Ok(json!({"detected_type":"newapi","confidence":"high"}));
    }
    let (status, body) = detection_probe(
        &app.relay_http,
        &app.client,
        &origin,
        "/api/v1/keys?page=1&page_size=1",
    )
    .await?;
    if matches!(status, 200 | 401 | 403)
        && body
            .as_ref()
            .is_some_and(|body| body.get("code").is_some() && body.get("message").is_some())
    {
        return Ok(json!({"detected_type":"sub2api","confidence":"high"}));
    }
    Ok(json!({"detected_type":null,"confidence":"unknown"}))
}

pub(crate) async fn fetch_resource_models(
    app: &Shared,
    payload: &Value,
) -> Result<(u64, Value), Failure> {
    let data = payload.as_object().ok_or(CATALOG_UNAVAILABLE)?;
    if data.len() != 4
        || data.keys().any(|key| {
            !matches!(
                key.as_str(),
                "provider_id" | "station_id" | "account_id" | "resource_id"
            )
        })
    {
        return Err(CATALOG_UNAVAILABLE);
    }
    let provider_id = super::field(&payload["provider_id"])?;
    let station_id = super::field(&payload["station_id"])?;
    let account_id = super::field(&payload["account_id"])?;
    let resource_id = super::field(&payload["resource_id"])?;
    let doc = {
        let core = app.core.lock().map_err(|_| IO)?;
        core.probe_config()?.doc
    };
    let provider = doc["providers"]
        .get(provider_id)
        .filter(|value| value.is_object())
        .ok_or(CATALOG_UNAVAILABLE)?;
    let slot = provider["x-young-router-relay-keys"]["slots"]
        .as_array()
        .and_then(|slots| {
            slots.iter().find(|slot| {
                slot["source"]["kind"] == "relay"
                    && slot["source"]["station_id"] == station_id
                    && slot["source"]["account_id"] == account_id
                    && slot["source"]["resource_id"] == resource_id
            })
        })
        .cloned()
        .ok_or(CATALOG_UNAVAILABLE)?;
    let key_name = slot["api_key_name"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or(CATALOG_UNAVAILABLE)?;
    let provider_base = origin(&provider["api_base"])?;
    let baseline = read(&app.file)?.ok_or(CATALOG_UNAVAILABLE)?;
    let mut relay = parse(Some(&baseline))?;
    let account_index = rows(&relay, "accounts")
        .iter()
        .position(|account| account["id"] == account_id && account["station_id"] == station_id)
        .ok_or(CATALOG_UNAVAILABLE)?;
    let account = &relay["accounts"][account_index];
    let station = rows(&relay, "stations")
        .iter()
        .find(|station| station["id"] == station_id)
        .ok_or(CATALOG_UNAVAILABLE)?;
    if account["type"] != station["type"]
        || origin(&station["origin"])? != provider_base
        || !account["resources"].as_array().is_some_and(|resources| {
            resources
                .iter()
                .any(|resource| resource["id"] == resource_id && resource["enabled"] == true)
        })
    {
        return Err(CATALOG_UNAVAILABLE);
    }
    let account_header = if station["type"] == "newapi"
        && let Some(user_id) = account["user_id"]
            .as_u64()
            .map(|value| value.to_string())
            .or_else(|| {
                account["user_id"]
                    .as_str()
                    .filter(|value| !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()))
                    .map(str::to_owned)
            }) {
        Some(user_id)
    } else {
        None
    };
    let headers: Vec<(&str, &str)> = account_header
        .as_deref()
        .map(|value| vec![("New-Api-User", value)])
        .unwrap_or_default();
    let mut summary =
        crate::probe::provider_catalog(app, &doc, provider_id, Some(key_name), &headers).await?;
    summary["slot_id"] = slot["id"].clone();
    summary["imported"] = false.into();
    summary["reused"] = true.into();
    summary["source"] = json!({
        "kind": "relay",
        "station_id": station_id,
        "account_id": account_id,
        "resource_id": resource_id,
    });
    if summary["available"] != true {
        let mut core = app.core.lock().map_err(|_| IO)?;
        core.record_action_summary("providers_models", summary.clone());
        let revision = core.rev;
        return Ok((revision, summary));
    }
    let mut core = app.core.lock().map_err(|_| IO)?;
    if core.relay.dirty() || read(&app.file)?.as_deref() != Some(&baseline) {
        return Err(CONFLICT);
    }
    let current_doc = core.probe_config()?.doc;
    let current_provider = current_doc["providers"]
        .get(provider_id)
        .ok_or(CATALOG_UNAVAILABLE)?;
    if current_provider["api_base"] != provider["api_base"]
        || current_provider["api_keys"] != provider["api_keys"]
    {
        return Err(CONFLICT);
    }
    let models: Vec<String> = summary["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if !record_catalog_observation(&mut relay, account_index, &resource_id, None, &models) {
        return Err(CATALOG_UNAVAILABLE);
    }
    save(
        &crate::relay::data_path(&app.file, "relay-accounts.json"),
        &serde_json::to_string_pretty(&crate::relay::durable_document(&relay)).map_err(|_| IO)?,
    )
    .map_err(|_| IO)?;
    core.reset_disk_domains(app, &["relay_accounts"]);
    core.rev += 1;
    core.record_action_summary("providers_models", summary.clone());
    app.activity.publish(core.rev, "relay.catalog");
    Ok((core.rev, summary))
}

fn record_catalog_observation(
    relay: &mut Value,
    account_index: usize,
    resource_id: &str,
    expected_group: Option<&str>,
    models: &[String],
) -> bool {
    let Some(account) = relay["accounts"].get_mut(account_index) else {
        return false;
    };
    let Some(resources) = account["resources"].as_array_mut() else {
        return false;
    };
    let Some(resource) = resources
        .iter_mut()
        .find(|resource| text(&resource["id"]) == resource_id)
    else {
        return false;
    };
    let row_group = text(&resource["group_id"]).trim().to_owned();
    if expected_group.is_some_and(|group| group != row_group) {
        return false;
    }
    resource["models"] = json!(models);
    resource["models_observed_at"] = chrono::Utc::now()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        .into();
    resource["models_group_id"] = row_group.into();
    if account["resource_status"] == "ready" {
        let mut active = account["resources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|resource| resource["enabled"] == true)
            .peekable();
        let empty_active = active.peek().is_some()
            && active.all(|resource| {
                resource["models"] == json!([]) && !text(&resource["models_observed_at"]).is_empty()
            });
        account["resource_error"] = if empty_active {
            "no_models".into()
        } else {
            "none".into()
        };
    }
    true
}

fn catalog_origin(station: &Value) -> Option<String> {
    let mut base = origin(&station["origin"]).ok()?;
    let mut url = reqwest::Url::parse(&base).ok()?;
    if matches!(url.host_str(), Some("eveapis.com" | "www.eveapis.com"))
        && url.set_host(Some("api.eveapis.com")).is_ok()
    {
        base = url.as_str().trim_end_matches('/').to_owned();
    }
    Some(base)
}

fn catalog_confirmed_for_group(resource: &Value) -> bool {
    if text(&resource["models_group_id"]).trim() != text(&resource["group_id"]).trim() {
        return false;
    }
    let Some(observed) =
        chrono::DateTime::parse_from_rfc3339(text(&resource["models_observed_at"]).trim()).ok()
    else {
        return false;
    };
    chrono::Utc::now()
        .signed_duration_since(observed.with_timezone(&chrono::Utc))
        .num_seconds()
        < 30 * 60
}

fn station_resource_group(account: &Value, resource: &Value) -> String {
    let resource_id = text(&resource["id"]);
    account["station_resource_groups"]
        .get(resource_id)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|group| group.len() <= 160 && !group.contains(['\0', '\r', '\n']))
        .map(str::to_owned)
        .unwrap_or_else(|| text(&resource["group_id"]).trim().to_owned())
}

fn usable_resource_key(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= 16_384 && !value.contains(['\0', '\r', '\n']))
        .then(|| value.to_owned())
}

fn stored_resource_key(doc: &Value, account_id: &str, resource_id: &str) -> Option<String> {
    doc["accounts"]
        .as_array()?
        .iter()
        .find(|account| text(&account["id"]) == account_id)?["resource_keys"]
        .get(resource_id)
        .and_then(Value::as_str)
        .and_then(usable_resource_key)
}

fn remember_document_resource_key(doc: &mut Value, account_id: &str, resource_id: &str, key: &str) {
    let Some(account) = doc["accounts"].as_array_mut().and_then(|accounts| {
        accounts
            .iter_mut()
            .find(|account| text(&account["id"]) == account_id)
    }) else {
        return;
    };
    if !account["resource_keys"].is_object() {
        account["resource_keys"] = json!({});
    }
    account["resource_keys"][resource_id] = key.into();
}

async fn resolve_resource_key(
    app: &Shared,
    doc: &Value,
    account_id: &str,
    resource_id: &str,
    resource: &Value,
) -> Result<Option<String>, Failure> {
    let Some(account) = rows(doc, "accounts")
        .iter()
        .find(|account| text(&account["id"]) == account_id)
    else {
        return Ok(None);
    };
    let Ok(station) = Station::new(app, doc, account) else {
        return Ok(None);
    };
    if station.newapi
        && let Some(token_id) = resource_id
            .strip_prefix("newapi-")
            .and_then(|value| value.parse::<u64>().ok())
    {
        let row = json!({"id":token_id});
        return Ok(station
            .resource_key(&row)
            .await
            .as_deref()
            .and_then(usable_resource_key));
    }
    let candidates = match station.keys().await {
        Ok(values) => values,
        Err(error) if error == RATE_LIMITED => return Err(error),
        Err(_) => return Ok(None),
    };
    let selected = candidates.iter().find(|row| {
        let derived = if station.newapi {
            row["id"].as_u64().map(|id| format!("newapi-{id}"))
        } else {
            ident(&row["id"]).map(|id| format!("sub2api-{id}"))
        };
        derived.as_deref() == Some(resource_id)
            || ident(&row["id"]).as_deref()
                == Some(resource_id.strip_prefix("sub2api-").unwrap_or(resource_id))
    });
    let selected = if let Some(selected) = selected {
        Some(selected)
    } else {
        let wanted = text(&resource["name"]).trim();
        let named: Vec<&Value> = candidates
            .iter()
            .filter(|row| {
                let name = ["name", "label", "id"]
                    .into_iter()
                    .map(|field| text(&row[field]))
                    .find(|value| !value.trim().is_empty())
                    .unwrap_or_default();
                name.trim() == wanted
            })
            .collect();
        (named.len() == 1).then_some(named[0])
    };
    let Some(selected) = selected else {
        return Ok(None);
    };
    Ok(station
        .resource_key(selected)
        .await
        .as_deref()
        .and_then(usable_resource_key))
}

async fn gateway_catalog(
    app: &Shared,
    doc: &Value,
    account: &Value,
    key: &str,
) -> Result<Option<Vec<String>>, Failure> {
    let Some(station) = rows(doc, "stations")
        .iter()
        .find(|station| station["id"] == account["station_id"])
    else {
        return Ok(None);
    };
    let Some(base) = catalog_origin(station) else {
        return Ok(None);
    };
    let mut headers = HeaderMap::new();
    let Ok(authorization) = format!("Bearer {key}").parse() else {
        return Ok(None);
    };
    headers.insert("authorization", authorization);
    if station["type"] == "newapi"
        && let Some(user_id) = ident(&account["user_id"])
            .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
        && let Ok(value) = user_id.parse()
    {
        headers.insert("new-api-user", value);
    }
    match request_value(
        &app.relay_http,
        &app.client,
        &base,
        Method::GET,
        "/v1/models",
        headers,
        None,
    )
    .await
    {
        Ok(value) => Ok(Some(crate::relay::resource_models(Some(&value)))),
        Err(error) if error == RATE_LIMITED => Err(error),
        Err(_) => Ok(None),
    }
}

fn bump_projection(app: &Shared) -> Result<u64, Failure> {
    let mut core = app.core.lock().map_err(|_| IO)?;
    let revision = core.advance_projection_revision();
    core.persist_metadata(app)?;
    Ok(revision)
}

pub(crate) async fn selected_key_catalog(
    app: &Shared,
    payload: &Value,
) -> Result<(u64, Value), Failure> {
    let target = match payload {
        Value::Null => None,
        Value::Object(object) => object.get("target"),
        _ => return Err(("invalid_payload", "payload must be an object")),
    };
    let Some(target) = target
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return Err(CREDENTIAL_UNAVAILABLE);
    };
    let Some((account_id, resource_id)) = target.split_once(':') else {
        return Err(CREDENTIAL_UNAVAILABLE);
    };
    let account_id = account_id.trim();
    let resource_id = resource_id.trim();
    if account_id.is_empty()
        || resource_id.is_empty()
        || account_id.len() > 160
        || resource_id.len() > 160
        || [account_id, resource_id]
            .into_iter()
            .any(|value| value.contains(['\0', '\r', '\n']))
    {
        return Err(CREDENTIAL_UNAVAILABLE);
    }

    let _edit = app.relay_edits.lock().await;
    let _session = app.relay_sessions.lock(account_id).await;
    let (baseline, dirty, working, account_index, resource, memory_key) = {
        let core = app.core.lock().map_err(|_| IO)?;
        let baseline = read(&app.file)?;
        let persisted = parse(baseline.as_deref())?;
        let working = core.relay.draft.clone().unwrap_or(persisted);
        let account_index = working["accounts"]
            .as_array()
            .and_then(|accounts| {
                accounts
                    .iter()
                    .position(|account| text(&account["id"]) == account_id)
            })
            .ok_or(RELAY_ACCOUNT_UNAVAILABLE)?;
        let resource = working["accounts"][account_index]["resources"]
            .as_array()
            .and_then(|resources| {
                resources
                    .iter()
                    .find(|resource| text(&resource["id"]) == resource_id)
            })
            .cloned()
            .ok_or(RELAY_RESOURCE_UNAVAILABLE)?;
        let memory_key = core
            .relay
            .resource_keys
            .get(&(account_id.to_owned(), resource_id.to_owned()))
            .and_then(|key| usable_resource_key(key));
        (
            baseline,
            core.relay.dirty(),
            working,
            account_index,
            resource,
            memory_key,
        )
    };

    if resource["enabled"] == false {
        return Ok((bump_projection(app)?, json!({"models":[]})));
    }
    if catalog_confirmed_for_group(&resource) {
        let models = crate::relay::resource_models(Some(&resource["models"]));
        return Ok((bump_projection(app)?, json!({"models":models})));
    }

    let account = &working["accounts"][account_index];
    let group = station_resource_group(account, &resource);
    let stored = memory_key.or_else(|| stored_resource_key(&working, account_id, resource_id));
    let (key, fetched_key) = match stored {
        Some(key) => (Some(key), false),
        None => (
            resolve_resource_key(app, &working, account_id, resource_id, &resource).await?,
            true,
        ),
    };
    let Some(key) = key else {
        let revision = app.core.lock().map_err(|_| IO)?.rev;
        return Ok((revision, json!({"models":null})));
    };
    let fetched = gateway_catalog(app, &working, account, &key).await?;
    let Some(models) = fetched else {
        if fetched_key {
            let mut core = app.core.lock().map_err(|_| IO)?;
            core.relay
                .remember_resource_key(account_id.into(), resource_id.into(), key);
            let revision = core.rev;
            return Ok((revision, json!({"models":null})));
        }
        let revision = app.core.lock().map_err(|_| IO)?.rev;
        return Ok((revision, json!({"models":null})));
    };

    let mut core = app.core.lock().map_err(|_| IO)?;
    if dirty {
        let Some(draft) = core.relay.draft.as_mut() else {
            return Err(CONFLICT);
        };
        if !record_catalog_observation(draft, account_index, resource_id, Some(&group), &models) {
            let revision = core.rev;
            return Ok((revision, json!({"models":null})));
        }
        remember_document_resource_key(draft, account_id, resource_id, &key);
        core.relay
            .remember_resource_key(account_id.into(), resource_id.into(), key);
        let revision = core.advance_projection_revision();
        core.persist_metadata(app)?;
        return Ok((revision, json!({"models":models})));
    }
    if core.relay.dirty() || read(&app.file)? != baseline {
        return Err(CONFLICT);
    }
    let mut document = parse(baseline.as_deref())?;
    let account_index = document["accounts"]
        .as_array()
        .and_then(|accounts| {
            accounts
                .iter()
                .position(|account| text(&account["id"]) == account_id)
        })
        .ok_or(RELAY_ACCOUNT_UNAVAILABLE)?;
    if !record_catalog_observation(
        &mut document,
        account_index,
        resource_id,
        Some(&group),
        &models,
    ) {
        let revision = core.rev;
        return Ok((revision, json!({"models":null})));
    }
    remember_document_resource_key(&mut document, account_id, resource_id, &key);
    save(
        &crate::relay::data_path(&app.file, "relay-accounts.json"),
        &serde_json::to_string_pretty(&crate::relay::durable_document(&document))
            .map_err(|_| IO)?,
    )
    .map_err(|_| IO)?;
    core.relay
        .remember_resource_key(account_id.into(), resource_id.into(), key);
    core.relay.draft = None;
    core.relay.baseline = None;
    core.relay.draft_staged = false;
    core.relay.import_staged = false;
    core.reset_disk_domains(app, &["relay_accounts"]);
    let revision = core.advance_projection_revision();
    core.persist_metadata(app)?;
    Ok((revision, json!({"models":models})))
}

pub(crate) async fn prepare_provider_relay_credentials(
    app: &Shared,
    include_existing: bool,
    selection: Option<&Value>,
) -> Result<(), Failure> {
    let (sources, relay_doc, stored) = {
        let core = app.core.lock().map_err(|_| IO)?;
        let sources = if let Some(params) = selection {
            if !core.revision_is_current(&params["revision"]) || core.relay.dirty() {
                return Err(CONFLICT);
            }
            vec![
                core.relay
                    .binding_source(&app.file, &params["action"]["payload"])?,
            ]
        } else {
            core.unmaterialized_relay_sources(include_existing)?
        };
        if sources.is_empty() {
            return Ok(());
        }
        let current = read(&app.file)?;
        let relay_doc = if let Some(draft) = &core.relay.draft {
            draft.clone()
        } else {
            parse(current.as_deref())?
        };
        let stored = core.relay.materialization_credentials(&app.file)?;
        (sources, relay_doc, stored)
    };
    let mut missing: std::collections::BTreeMap<String, Vec<(String, String)>> =
        std::collections::BTreeMap::new();
    for source in sources {
        if selection.is_none() && text(&source["kind"]) != "relay" {
            continue;
        }
        let account_id = text(&source["account_id"]).trim().to_owned();
        let resource_id = text(&source["resource_id"]).trim().to_owned();
        if account_id.is_empty() || resource_id.is_empty() {
            return Err(BINDING_UNAVAILABLE);
        }
        if stored
            .get(&(account_id.clone(), resource_id.clone()))
            .is_some_and(|value| !value.trim().is_empty())
        {
            continue;
        }
        let entries = missing.entry(account_id).or_default();
        if !entries.iter().any(|(_, current)| current == &resource_id) {
            entries.push((resource_id, text(&source["station_id"]).trim().to_owned()));
        }
    }
    let mut resolved = Vec::new();
    for (account_id, resources) in missing {
        if resources
            .iter()
            .any(|(_, station_id)| station_id.is_empty())
        {
            return Err(BINDING_UNAVAILABLE);
        }
        let _guard = app.relay_sessions.lock(&account_id).await;
        let account = rows(&relay_doc, "accounts")
            .iter()
            .find(|account| account["id"] == account_id.as_str())
            .ok_or(BINDING_UNAVAILABLE)?;
        for (_, station_id) in &resources {
            if account["station_id"] != station_id.as_str() {
                return Err(BINDING_UNAVAILABLE);
            }
        }
        let station = Station::new(app, &relay_doc, account).map_err(|_| BINDING_UNAVAILABLE)?;
        for (resource_id, _) in &resources {
            if account["resources"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["id"] == resource_id.as_str()))
                .is_some_and(|resource| resource["enabled"] != true)
            {
                return Err(BINDING_UNAVAILABLE);
            }
        }
        let listed = station.keys().await.map_err(|_| BINDING_UNAVAILABLE)?;
        for (resource_id, _) in resources {
            let row = listed
                .iter()
                .find(|row| {
                    let id = if station.newapi {
                        row["id"].as_u64().map(|id| format!("newapi-{id}"))
                    } else {
                        ident(&row["id"]).map(|id| format!("sub2api-{id}"))
                    };
                    id.as_deref() == Some(resource_id.as_str())
                })
                .ok_or(BINDING_UNAVAILABLE)?;
            let key = station
                .resource_key(row)
                .await
                .filter(|key| {
                    !key.trim().is_empty()
                        && key.len() <= 16384
                        && !key.contains(['\0', '\r', '\n'])
                })
                .ok_or(BINDING_UNAVAILABLE)?;
            resolved.push((account_id.clone(), resource_id, key));
        }
    }
    if !resolved.is_empty() {
        let mut core = app.core.lock().map_err(|_| IO)?;
        if selection.is_some_and(|p| !core.revision_is_current(&p["revision"])) {
            return Err(CONFLICT);
        }
        for (account_id, resource_id, key) in resolved {
            core.relay
                .remember_resource_key(account_id, resource_id, key);
        }
    }
    Ok(())
}

async fn import_selected(app: &Shared, headers: &HeaderMap, p: &Value) -> Result<Value, Failure> {
    let id = super::field(&p["account_id"])?;
    let revision = p["revision"].as_u64().ok_or(IMPORT)?;
    let ids = p["resource_ids"]
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 100)
        .ok_or(IMPORT)?;
    let mode = match p.get("mode") {
        None => "linked",
        Some(v) => v
            .as_str()
            .filter(|s| matches!(*s, "linked" | "independent"))
            .ok_or(IMPORT)?,
    };
    if p.as_object().is_none_or(|o| {
        o.keys().any(|k| {
            !matches!(
                k.as_str(),
                "account_id" | "resource_ids" | "revision" | "mode"
            )
        })
    }) {
        return Err(IMPORT);
    }
    let _lock = app.relay_sessions.lock(id).await;
    let baseline = {
        let core = app.core.lock().map_err(|_| IO)?;
        if core.rev != revision || core.relay.dirty() {
            return Err(CONFLICT);
        }
        read(&app.file)?.ok_or(IMPORT)?
    };
    let doc = parse(Some(&baseline))?;
    let a = rows(&doc, "accounts")
        .iter()
        .find(|a| a["id"] == id)
        .ok_or(IMPORT)?;
    let station = Station::new(app, &doc, a)?;
    let mut selected = Vec::new();
    for (i, rid) in ids.iter().enumerate() {
        if !rid.is_string() || ids[..i].contains(rid) {
            return Err(IMPORT);
        }
        let resource = a["resources"]
            .as_array()
            .and_then(|v| v.iter().find(|r| r["id"] == *rid && r["enabled"] == true))
            .ok_or(IMPORT)?;
        selected.push(resource);
    }
    let keys = station.keys().await?;
    let mut inputs = vec![];
    for r in selected {
        let row = keys
            .iter()
            .find(|row| {
                ident(&row["id"]).is_some_and(|n| format!("{}-{n}", text(&a["type"])) == r["id"])
            })
            .ok_or(IMPORT)?;
        let group = ident(if station.newapi {
            &row["group"]
        } else {
            &row["group_id"]
        })
        .unwrap_or_default();
        let status = text(&row["status"]).to_ascii_lowercase();
        if group != text(&r["group_id"])
            || !(matches!(status.as_str(), "active" | "enabled")
                || station.newapi && (row["status"] == 1 || status == "1"))
        {
            return Err(IMPORT);
        }
        let key = station.resource_key(row).await.ok_or(IMPORT)?;
        if key.starts_with("os.environ/") || key.contains('*') || key.contains(char::is_control) {
            return Err(IMPORT);
        }
        inputs.push((r, key));
    }
    if app.admin.auth(headers).is_none() {
        return Err(IMPORT);
    }
    let mut core = app.core.lock().map_err(|_| IO)?;
    if core.rev != revision || core.relay.dirty() || read(&app.file)?.as_ref() != Some(&baseline) {
        return Err(CONFLICT);
    }
    let count = core.import_relay(
        a,
        &format!("{}/v1", station.base),
        &inputs,
        mode == "independent",
    )?;
    app.activity.publish(core.rev, "relay.import");
    Ok(
        json!({"protocol_version":1,"revision":core.rev,"imported":true,"import_mode":mode,"resource_count":inputs.len(),"model_count":count}),
    )
}
pub async fn import(
    State(app): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if app.admin.auth(&headers).is_none() {
        return crate::admin::ipc_unauthorized();
    }
    let body = match crate::admin::message::decode_object(&body) {
        Ok(body) => body,
        Err(error) => {
            return crate::admin::ipc_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                error.code,
                error.message,
                false,
            );
        }
    };
    match import_selected(&app, &headers, &body).await {
        Ok(value) => Json(value).into_response(),
        Err((code, message)) => {
            crate::admin::ipc_error(StatusCode::BAD_REQUEST, "invalid", code, message, false)
        }
    }
}

#[derive(Default)]
pub struct Sessions {
    refused: std::sync::Mutex<BTreeMap<String, std::time::Instant>>,
    locks: Mutex<BTreeMap<String, Arc<Mutex<Option<Rotation>>>>>,
    passwords: std::sync::Mutex<BTreeMap<String, login::Captured>>,
}
struct Rotation {
    old: Value,
    account: Value,
    base: String,
}
impl Sessions {
    fn waiting(&self, id: &str, settings: &crate::runtime::Runtime) -> bool {
        let wait = recovery::retry_seconds(settings);
        self.refused
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|at| at.elapsed().as_secs_f64() < wait)
    }

    fn clear_refusal(&self, id: &str) {
        self.refused.lock().unwrap().remove(id);
    }

    async fn lock(&self, id: &str) -> tokio::sync::OwnedMutexGuard<Option<Rotation>> {
        let lock = {
            let mut map = self.locks.lock().await;
            map.retain(|_, v| Arc::strong_count(v) > 1 || v.try_lock().is_ok_and(|g| g.is_some()));
            map.entry(id.into()).or_default().clone()
        };
        lock.lock_owned().await
    }
}

const FAILED: Failure = ("relay_resources_failed", "Relay resources unavailable");
const REJECTED: Failure = ("relay_session_rejected", "Relay rejected the saved session");
const INVALID_RESPONSE: Failure = (
    "relay_invalid_response",
    "Relay returned an invalid response",
);
const REQUEST_REJECTED: Failure = ("relay_request_rejected", "Relay request was rejected");
const ACCOUNT_HEADER_REJECTED: Failure = (
    "relay_account_header_rejected",
    "Relay rejected the account header",
);
const VERIFICATION_REQUIRED: Failure = (
    "relay_verification_required",
    "Relay requires additional security verification",
);
const PROFILE_INVALID: Failure = (
    "relay_invalid_session_profile",
    "Relay returned an invalid session profile",
);
pub(crate) fn account_session_limited(account: &Value, settings: &crate::runtime::Runtime) -> bool {
    recovery::session_limited(account, settings)
}
struct Station {
    base: String,
    newapi: bool,
    headers: HeaderMap,
    client: Client,
    http: RelayHttp,
}
fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}
fn ident(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().into()),
        Value::Number(n) if n.is_u64() => Some(n.to_string()),
        _ => None,
    }
}
async fn request_value(
    http: &RelayHttp,
    client: &Client,
    origin: &str,
    method: Method,
    path: &str,
    headers: HeaderMap,
    body: Option<Value>,
) -> Result<Value, Failure> {
    let response = http
        .request(client, origin, method, path, headers, body)
        .await?;
    decode(response)
}
fn decode(response: RelayResponse) -> Result<Value, Failure> {
    let RelayResponse {
        status,
        headers: _,
        body: bytes,
    } = response;
    let successful = (200..300).contains(&status);
    if bytes.is_empty() {
        return Err(if status == 401 {
            REJECTED
        } else if successful {
            INVALID_RESPONSE
        } else {
            REQUEST_REJECTED
        });
    }
    let parsed = serde_json::from_slice::<Value>(&bytes);
    if !successful {
        let Ok(v) = parsed else {
            return Err(REQUEST_REJECTED);
        };
        if !matches!(status, 400 | 401 | 403 | 409 | 429 | 503) {
            return Err(REQUEST_REJECTED);
        }
        if v["code"] == "AUTH_SESSION_LIMIT" || session_limit_refusal(&v) {
            return Err(login::LIMIT);
        }
        if v["code"] == "SECURITY_PROOF_REQUIRED" {
            return Err(VERIFICATION_REQUIRED);
        }
        let message = ["message", "error", "msg"]
            .map(|key| text(&v[key]))
            .join(" ")
            .to_lowercase();
        if message.contains("new-api-user") {
            return Err(ACCOUNT_HEADER_REJECTED);
        }
        if status == 401 || payload_refuses_session(&v) {
            return Err(REJECTED);
        }
        return Err(REQUEST_REJECTED);
    }
    let mut v: Value = parsed.map_err(|_| INVALID_RESPONSE)?;
    if v["code"] == "AUTH_SESSION_LIMIT" || payload_refuses_session(&v) {
        return Err(if v["code"] == "AUTH_SESSION_LIMIT" {
            login::LIMIT
        } else {
            REJECTED
        });
    }
    if v["success"] == false
        || v.get("code")
            .is_some_and(|c| c != 0 && c != 200 && c != "0" && c != "200")
    {
        return Err(INVALID_RESPONSE);
    }
    Ok(if v.get("data").is_some() {
        v["data"].take()
    } else {
        v
    })
}
fn payload_refuses_session(payload: &Value) -> bool {
    let Some(object) = payload.as_object() else {
        return false;
    };
    if ["message", "error", "msg"]
        .into_iter()
        .filter_map(|key| object.get(key)?.as_str())
        .any(|message| message.to_lowercase().contains("new-api-user"))
    {
        return false;
    }
    if payload["success"] != false
        && !matches!(ident(&payload["code"]).as_deref(), Some("401" | "403"))
    {
        return false;
    }
    let message = ["message", "error", "msg"]
        .into_iter()
        .filter_map(|key| object.get(key)?.as_str())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    [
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
    ]
    .iter()
    .any(|marker| message.contains(marker))
}
fn session_limit_refusal(payload: &Value) -> bool {
    payload["code"]
        .as_str()
        .is_some_and(|code| code.trim().eq_ignore_ascii_case("AUTH_SESSION_LIMIT"))
}
pub(super) async fn browser_profile(
    app: &Shared,
    base: &str,
    kind: &str,
    session: &Value,
) -> Result<Value, Failure> {
    let station = Station::from_session(
        app,
        base.to_owned(),
        kind == "newapi",
        session,
        &session["user_id"],
    )?;
    station.profile().await
}

impl Station {
    fn new(app: &Shared, doc: &Value, a: &Value) -> Result<Self, Failure> {
        let st = rows(doc, "stations")
            .iter()
            .find(|s| s["id"] == a["station_id"])
            .ok_or(BAD)?;
        let base = origin(&st["origin"])?;
        if st["type"] != a["type"] || !matches!(text(&st["type"]), "newapi" | "sub2api") {
            return Err(BAD);
        }
        Self::from_session(
            app,
            base,
            st["type"] == "newapi",
            &a["session"],
            &a["user_id"],
        )
    }

    fn from_session(
        app: &Shared,
        base: String,
        newapi: bool,
        session: &Value,
        user_id: &Value,
    ) -> Result<Self, Failure> {
        let mut headers = HeaderMap::new();
        let cookie = text(&session["cookie"]);
        let access = text(&session["access_token"]);
        if !cookie.is_empty() {
            headers.insert("cookie", cookie.parse().map_err(|_| BAD)?);
        }
        if !access.is_empty() {
            headers.insert(
                "authorization",
                format!("Bearer {access}").parse().map_err(|_| BAD)?,
            );
        }
        if headers.is_empty() {
            return Err(("relay_login_failed", "Relay login is unavailable"));
        }
        if newapi && let Some(id) = ident(user_id).filter(|s| s.bytes().all(|c| c.is_ascii_digit()))
        {
            headers.insert("new-api-user", id.parse().map_err(|_| BAD)?);
        }
        Ok(Self {
            base,
            newapi,
            headers,
            client: app.client.clone(),
            http: app.relay_http.clone(),
        })
    }
    async fn get_json(&self, path: &str) -> Result<Value, Failure> {
        request_value(
            &self.http,
            &self.client,
            &self.base,
            Method::GET,
            path,
            self.headers.clone(),
            None,
        )
        .await
    }
    async fn renew(&self, session: &Value) -> Result<Value, Failure> {
        let cookie = text(&session["cookie"]);
        let jar = cookie
            .split(';')
            .filter_map(|part| part.trim().split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect::<BTreeMap<_, _>>();
        let path = if self.newapi {
            "/api/user/auth/refresh"
        } else {
            "/api/v1/auth/refresh"
        };
        let mut headers;
        let body;
        if self.newapi {
            if jar.get("new_api_refresh").is_none_or(String::is_empty) {
                return Err(REJECTED);
            }
            headers = self.headers.clone();
            headers.remove("authorization");
            body = None;
        } else if jar.contains_key("sub2_refresh") || jar.contains_key("sub2_csrf") {
            headers = HeaderMap::new();
            headers.insert("cookie", cookie.parse().map_err(|_| BAD)?);
            headers.insert("origin", self.base.parse().map_err(|_| BAD)?);
            headers.insert(
                "referer",
                format!("{}/", self.base).parse().map_err(|_| BAD)?,
            );
            headers.insert(
                "x-csrf-token",
                jar.get("sub2_csrf")
                    .map(String::as_str)
                    .unwrap_or_default()
                    .parse()
                    .map_err(|_| BAD)?,
            );
            headers.insert("x-user-ui-request", "1".parse().unwrap());
            body = Some(json!({}));
        } else {
            let refresh = text(&session["refresh_token"]);
            if refresh.is_empty() {
                return Err(REJECTED);
            }
            headers = HeaderMap::new();
            headers.insert("x-user-ui-request", "1".parse().unwrap());
            body = Some(json!({"refresh_token":refresh}));
        }
        let response = self
            .http
            .request(&self.client, &self.base, Method::POST, path, headers, body)
            .await?;
        let next = cookies(&response.headers, jar);
        let answer = decode(response)?;
        let access = text(&answer["access_token"]);
        if access.is_empty() || answer["success"] == false {
            return Err(FAILED);
        }
        let mut updated = session.clone();
        updated["access_token"] = access.into();
        if !text(&answer["refresh_token"]).is_empty() {
            updated["refresh_token"] = answer["refresh_token"].clone()
        }
        updated["cookie"] = next.into();
        Ok(updated)
    }
    async fn profile(&self) -> Result<Value, Failure> {
        let profile = match self
            .http
            .session_profile(
                &self.client,
                &self.base,
                if self.newapi {
                    "/api/user/self"
                } else {
                    "/api/v1/auth/me"
                },
                self.headers.clone(),
            )
            .await
            .and_then(decode)
        {
            Ok(profile) => profile,
            Err(INVALID_RESPONSE) => return Err(PROFILE_INVALID),
            Err(error) => return Err(error),
        };
        let identity = profile
            .get("user")
            .filter(|v| v.is_object())
            .unwrap_or(&profile);
        let identified = ident(&identity["id"])
            .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
            || ["username", "email", "display_name"]
                .iter()
                .any(|field| !text(&identity[field]).is_empty());
        if !identified
            && number(&profile["quota"]).is_none()
            && number(&profile["balance"]).is_none()
        {
            return Err(PROFILE_INVALID);
        }
        Ok(profile)
    }
    async fn balance(&self) -> Option<f64> {
        if !self.newapi {
            return number(&self.get_json("/api/v1/user/profile").await.ok()?["balance"]);
        }
        let profile = self.get_json("/api/user/self").await.ok()?;
        let amount = number(&profile["quota"])?;
        if let Some(unit) = crate::relay::quota::cached(&self.base) {
            return Some(amount / unit).filter(|x| x.is_finite());
        }
        let public = request_value(
            &self.http,
            &self.client,
            &self.base,
            Method::GET,
            "/api/status",
            HeaderMap::new(),
            None,
        )
        .await
        .ok()?;
        let unit = number(&public["quota_per_unit"]).filter(|x| *x > 0.)?;
        crate::relay::quota::remember(&self.base, unit);
        Some(amount / unit).filter(|x| x.is_finite())
    }
    async fn groups(&self) -> Option<Vec<Value>> {
        let mut result = vec![];
        if self.newapi {
            let v = self.get_json("/api/user/self/groups").await.ok()?;
            for (id, g) in v.as_object()? {
                result.push(json!({"id":id,"name":id,"multiplier":number(&g["ratio"]).or_else(||number(&g["multiplier"]))}));
            }
        } else {
            let (groups, rates) = tokio::join!(
                self.get_json("/api/v1/groups/available"),
                self.get_json("/api/v1/groups/rates")
            );
            let rates = rates.unwrap_or_default();
            for g in groups.ok()?.as_array()? {
                let id = ident(&g["id"])?;
                let name = g["name"].as_str().unwrap_or(&id);
                let rate = number(&rates[&id]).or_else(|| number(&g["rate_multiplier"]));
                result.push(json!({"id":id,"name":name,"multiplier":rate}));
            }
        }
        Some(result)
    }

    async fn resource_key(&self, row: &Value) -> Option<String> {
        let key = if self.newapi {
            let id = row["id"].as_u64()?;
            let answer = request_value(
                &self.http,
                &self.client,
                &self.base,
                Method::POST,
                &format!("/api/token/{id}/key"),
                self.headers.clone(),
                None,
            )
            .await
            .ok()?;
            let value = text(&answer["key"]);
            if value.is_empty() {
                return None;
            }
            if value.starts_with("sk-") {
                value.to_owned()
            } else {
                format!("sk-{value}")
            }
        } else {
            let key = text(&row["key"]);
            if key.is_empty() {
                return None;
            }
            key.to_owned()
        };
        Some(key)
    }
    async fn catalog(&self, key: &str) -> Option<Vec<String>> {
        let mut headers = HeaderMap::new();
        if let Some(user) = self.headers.get("new-api-user") {
            headers.insert("new-api-user", user.clone());
        }
        headers.insert(
            "authorization",
            format!("Bearer {key}").parse().map_err(|_| BAD).ok()?,
        );
        let result = request_value(
            &self.http,
            &self.client,
            &self.base,
            Method::GET,
            "/v1/models",
            headers,
            None,
        )
        .await
        .ok()?;
        let mut names = vec![];
        for m in result.as_array()? {
            let name = m["id"].as_str()?;
            if !name.is_empty() && !names.iter().any(|v| v == name) {
                names.push(name.to_owned())
            }
        }
        Some(names)
    }
    async fn keys(&self) -> Result<Vec<Value>, Failure> {
        const INCOMPLETE: Failure = (
            "relay_resources_incomplete",
            "The station returned an incomplete key list",
        );
        let mut result = Vec::new();
        let mut ids = std::collections::HashSet::new();
        let mut total = None;
        for page in 1..=100 {
            let path = if self.newapi {
                format!("/api/token/?p={page}&size=100")
            } else {
                format!("/api/v1/keys?page={page}&page_size=100")
            };
            let reply = self.get_json(&path).await?;
            let items = reply
                .as_array()
                .or_else(|| reply["items"].as_array())
                .ok_or(FAILED)?;
            let reported = reply["total"].as_u64();
            if page == 1 {
                total = reported;
            } else if reported != total {
                return Err(INCOMPLETE);
            }
            for row in items {
                if !ids.insert(ident(&row["id"]).ok_or(FAILED)?) {
                    return Err(INCOMPLETE);
                }
                result.push(row.clone());
            }
            if total.is_none_or(|n| result.len() as u64 == n) {
                return Ok(result);
            }
            if items.is_empty() || total.is_some_and(|n| n < result.len() as u64) {
                return Err(INCOMPLETE);
            }
        }
        Err(INCOMPLETE)
    }
    async fn fetch(
        &self,
        account: &Value,
        force: bool,
    ) -> Result<(Vec<Value>, serde_json::Map<String, Value>), Failure> {
        let items = self.keys().await?;
        self.resources_from_rows(account, force, &items).await
    }
    async fn resources_from_rows(
        &self,
        account: &Value,
        force: bool,
        items: &[Value],
    ) -> Result<(Vec<Value>, serde_json::Map<String, Value>), Failure> {
        self.resources_from_rows_mode(account, force, items, true)
            .await
    }

    async fn reconciled_resources_from_rows(
        &self,
        account: &Value,
        items: &[Value],
    ) -> Result<(Vec<Value>, serde_json::Map<String, Value>), Failure> {
        self.resources_from_rows_mode(account, false, items, false)
            .await
    }

    async fn resources_from_rows_mode(
        &self,
        account: &Value,
        force: bool,
        items: &[Value],
        hydrate: bool,
    ) -> Result<(Vec<Value>, serde_json::Map<String, Value>), Failure> {
        let mut resources = vec![];
        let mut keys_out = account["resource_keys"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        for row in items {
            let id = if self.newapi {
                format!("newapi-{}", row["id"].as_u64().ok_or(FAILED)?)
            } else {
                format!("sub2api-{}", ident(&row["id"]).ok_or(FAILED)?)
            };
            let name = row["name"].as_str().unwrap_or("API key");
            let status = text(&row["status"]).to_ascii_lowercase();
            let enabled = matches!(status.as_str(), "active" | "enabled")
                || self.newapi && (status == "1" || row["status"] == 1);
            let group = ident(if self.newapi {
                &row["group"]
            } else {
                &row["group_id"]
            })
            .unwrap_or_default();
            let group_name = row["group"]["name"]
                .as_str()
                .or_else(|| {
                    account["groups"]
                        .as_array()?
                        .iter()
                        .find(|g| g["id"] == group)?["name"]
                        .as_str()
                })
                .unwrap_or(&group);
            let mut models = json!([]);
            let mut stamp = String::new();
            let previous = account["resources"]
                .as_array()
                .and_then(|resources| resources.iter().find(|v| v["id"] == id))
                .cloned();
            let mut key = if self.newapi {
                account["resource_keys"]
                    .get(&id)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            } else {
                let listed = text(&row["key"]).to_owned();
                if listed.is_empty() {
                    account["resource_keys"]
                        .get(&id)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_owned()
                } else {
                    listed
                }
            };
            let mut hint = !text(&row["key"]).is_empty()
                || !key.is_empty()
                || previous
                    .as_ref()
                    .is_some_and(|value| value["key_hint"] == "configured");
            if enabled {
                let reusable = previous.as_ref().filter(|v| {
                    v["models_group_id"] == group
                        && v["group_id"] == group
                        && v["enabled"] != false
                        && v["models"].is_array()
                        && chrono::DateTime::parse_from_rfc3339(text(&v["models_observed_at"]))
                            .is_ok_and(|t| {
                                (0..1800).contains(
                                    &chrono::Utc::now().signed_duration_since(t).num_seconds(),
                                )
                            })
                });
                if force || reusable.is_none() {
                    if hydrate
                        && key.is_empty()
                        && self.newapi
                        && let Some(fetched) = self.resource_key(row).await
                    {
                        key = fetched;
                        hint = true;
                    }
                    if hydrate
                        && !key.is_empty()
                        && let Some(names) = self.catalog(&key).await
                    {
                        models = names.into();
                        stamp = chrono::Utc::now().to_rfc3339();
                    } else if hydrate && let Some(old) = reusable {
                        models = old["models"].clone();
                        stamp = text(&old["models_observed_at"]).to_owned();
                    }
                } else if let Some(old) = reusable {
                    models = old["models"].clone();
                    stamp = text(&old["models_observed_at"]).to_owned();
                }
            }
            if !key.is_empty() {
                keys_out.insert(id.clone(), key.into());
            }
            resources.push(json!({"id":id,"name":name,"api_name":name,"enabled":enabled,"api_base":format!("{}/v1",self.base),"key_hint":if hint{"configured"}else{""},"group_id":group,"group_name":group_name,"models":models,"models_observed_at":stamp,"models_group_id":if stamp.is_empty(){""}else{&group}}));
        }
        Ok((resources, keys_out))
    }
}
fn cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || "!#%&'~_`><@,:/$*+-.^|()?}{=".contains(ch))
}
fn cookie_value(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        let mut unquoted = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                if !matches!(ch, '\\' | '"') {
                    return None;
                }
                unquoted.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' || ch == ';' {
                return None;
            } else {
                unquoted.push(ch);
            }
        }
        return (!escaped).then_some(unquoted);
    }
    value
        .chars()
        .all(|ch| ch.is_alphanumeric() || "!#%&'~_`><@,:/$*+-.^|()?}{=[]".contains(ch))
        .then(|| value.to_owned())
}
fn cookie_parts(header: &str) -> Option<Vec<(String, String)>> {
    let mut raw = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in header.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted && ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            quoted = !quoted;
        } else if ch == ';' && !quoted {
            raw.push(&header[start..index]);
            start = index + ch.len_utf8();
        }
    }
    if quoted || escaped {
        return None;
    }
    raw.push(&header[start..]);

    let mut seen = false;
    let mut parsed = Vec::new();
    for part in raw
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let (name, value) = match part.split_once('=') {
            Some((name, value)) => (name.trim(), Some(value.trim())),
            None => (part, None),
        };
        if name.is_empty() || (name.starts_with('$') && !seen) {
            if name.starts_with('$') && !seen {
                continue;
            }
            return None;
        }
        if let Some(attribute) = name.strip_prefix('$') {
            let attribute = attribute.to_ascii_lowercase();
            if !matches!(
                attribute.as_str(),
                "expires"
                    | "path"
                    | "comment"
                    | "domain"
                    | "max-age"
                    | "secure"
                    | "httponly"
                    | "version"
                    | "samesite"
            ) {
                return None;
            }
            if let Some(value) = value
                && attribute != "expires"
            {
                cookie_value(value)?;
            }
            continue;
        }
        if !cookie_name(name) {
            return None;
        }
        let lowercase = name.to_ascii_lowercase();
        if matches!(
            lowercase.as_str(),
            "expires"
                | "path"
                | "comment"
                | "domain"
                | "max-age"
                | "secure"
                | "httponly"
                | "version"
                | "samesite"
        ) {
            if value.is_none() && !matches!(lowercase.as_str(), "secure" | "httponly") {
                return None;
            }
            if let Some(value) = value
                && lowercase != "expires"
            {
                cookie_value(value)?;
            }
            continue;
        }
        let Some(value) = value else {
            return None;
        };
        let value = cookie_value(value)?;
        parsed.push((name.to_owned(), value));
        seen = true;
    }
    Some(parsed)
}
fn cookies(headers: &HeaderMap, mut jar: BTreeMap<String, String>) -> String {
    for value in headers.get_all("set-cookie") {
        let Ok(header) = value.to_str() else {
            continue;
        };
        let Some(parts) = cookie_parts(header) else {
            continue;
        };
        for (name, value) in parts {
            if value.is_empty() {
                jar.remove(&name);
            } else {
                jar.insert(name, value);
            }
        }
    }
    jar.into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}
fn save_session_limit(
    app: &Shared,
    baseline: &str,
    doc: &mut Value,
    index: usize,
) -> Result<(), Failure> {
    let mut core = app.core.lock().map_err(|_| IO)?;
    if core.relay.dirty() || read(&app.file)?.as_deref() != Some(baseline) {
        return Err(CONFLICT);
    }
    doc["accounts"][index]["session_limit_at"] = chrono::Utc::now().to_rfc3339().into();
    save(
        &crate::relay::data_path(&app.file, "relay-accounts.json"),
        &serde_json::to_string_pretty(&crate::relay::durable_document(doc)).map_err(|_| IO)?,
    )
    .map_err(|_| IO)?;
    core.reset_disk_domains(app, &["relay_accounts"]);
    core.rev += 1;
    app.activity.publish(core.rev, "relay.session_limit");
    Ok(())
}

#[derive(Clone, Copy)]
enum Caller<'a> {
    Interactive(&'a HeaderMap),
    Maintenance,
}
impl Caller<'_> {
    fn authorized(self, app: &Shared) -> bool {
        match self {
            Self::Interactive(h) => app.admin.auth(h).is_some(),
            Self::Maintenance => true,
        }
    }
}
fn check_failure(caller: Caller<'_>, error: Failure) -> Failure {
    if !matches!(caller, Caller::Maintenance) {
        return error;
    }
    match error {
        ("relay_unreachable", message) => ("relay_check_transport", message),
        ("relay_rate_limited", message) => ("relay_check_rate_limited", message),
        ("relay_resources_failed", message) => ("relay_check_resources_failed", message),
        _ => error,
    }
}
async fn refresh_account(app: &Shared, caller: Caller<'_>, p: &Value) -> Result<Value, Failure> {
    sync_account(app, caller, p, None).await
}

pub(crate) async fn save_account_key(
    app: &Shared,
    headers: &HeaderMap,
    params: &Value,
) -> Result<Value, Failure> {
    let action = &params["action"];
    let query =
        json!({"account_id": action["payload"]["account_id"], "revision":params["revision"]});
    let result = sync_account(app, Caller::Interactive(headers), &query, Some(action)).await?;
    Ok(json!({"revision": result["revision"], "action_summary":{"applied":true}}))
}

async fn sync_account(
    app: &Shared,
    caller: Caller<'_>,
    p: &Value,
    key_edit: Option<&Value>,
) -> Result<Value, Failure> {
    let id = p["account_id"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or(BAD)?;
    let revision = p["revision"].as_u64().ok_or(BAD)?;
    let force = match p.get("force") {
        None => false,
        Some(value) => value.as_bool().ok_or(BAD)?,
    };
    if p.as_object().is_none_or(|o| {
        o.keys()
            .any(|key| !matches!(key.as_str(), "account_id" | "revision" | "force"))
    }) {
        return Err(BAD);
    }
    let mut pending = app.relay_sessions.lock(id).await;
    let mut baseline = {
        let core = app.core.lock().map_err(|_| IO)?;
        let baseline = read(&app.file)?.ok_or(BAD)?;
        let persisted = parse(Some(&baseline))?;
        if core.rev != revision
            || core.relay.dirty()
                && (key_edit.is_some() || !core.relay.has_operations_only_over(&persisted))
        {
            return Err(CONFLICT);
        }
        baseline
    };
    let mut doc = parse(Some(&baseline))?;
    let persisted = doc.clone();
    let idx = rows(&doc, "accounts")
        .iter()
        .position(|a| a["id"] == id)
        .ok_or(BAD)?;
    let account = &doc["accounts"][idx];
    let mut station = Station::new(app, &doc, account)?;
    if pending
        .as_ref()
        .is_some_and(|r| r.old != account["session"] || r.base != station.base)
    {
        *pending = None;
    }
    let mut resources = if let Some(action) = key_edit {
        if pending.is_some() || doc["version"] != 3 {
            return Err(CONFLICT);
        }
        if !caller.authorized(app) {
            return Err(("unauthorized", "Authentication required"));
        }
        let keys = mutations::save_key(&station, account, action).await?;
        Ok(station.resources_from_rows(account, false, &keys).await?)
    } else if pending.is_some() {
        Err(REJECTED)
    } else {
        station
            .fetch(account, force)
            .await
            .map_err(|error| check_failure(caller, error))
    };
    if matches!(resources, Err(REJECTED)) && account["remember_session"] != false {
        let mut publication = None;
        if pending.is_none() {
            match station.profile().await {
                Err(REJECTED) => (),
                Ok(_) => return Err(FAILED),
                Err(error) => return Err(check_failure(caller, error)),
            }
            {
                let core = app.core.lock().map_err(|_| IO)?;
                if core.rev != revision
                    || core.relay.dirty()
                    || read(&app.file)?.as_ref() != Some(&baseline)
                {
                    return Err(CONFLICT);
                }
            }
            if !caller.authorized(app) {
                return Err(("unauthorized", "Authentication required"));
            }
            let shared = recovery::SharedLogin::new(
                app,
                &station.base,
                text(&account["type"]),
                text(&account["username"]),
            )?;
            let mut recovered = account.clone();
            let mut reused = false;
            if let Some(shared) = shared {
                if let Some(peer) = shared.peer(account, recovery::issued(account)).await? {
                    recovery::copy_session(&mut recovered, &peer);
                    let candidate = Station::new(app, &doc, &recovered)?;
                    match candidate.profile().await {
                        Ok(_) => reused = true,
                        Err(REJECTED) => station = candidate,
                        Err(error) => return Err(error),
                    }
                }
                if !reused {
                    let lease = shared.acquire().await?;
                    if let Some(peer) = shared.peer(account, recovery::issued(&recovered)).await? {
                        recovery::copy_session(&mut recovered, &peer);
                        let candidate = Station::new(app, &doc, &recovered)?;
                        match candidate.profile().await {
                            Ok(_) => reused = true,
                            Err(REJECTED) => station = candidate,
                            Err(error) => return Err(error),
                        }
                    }
                    if !reused {
                        publication = Some((shared, lease));
                    }
                }
            }
            if !reused {
                {
                    let core = app.core.lock().map_err(|_| IO)?;
                    if core.rev != revision
                        || core.relay.dirty()
                        || read(&app.file)?.as_ref() != Some(&baseline)
                    {
                        return Err(CONFLICT);
                    }
                }
                if !caller.authorized(app) {
                    return Err(("unauthorized", "Authentication required"));
                }
                if recovery::session_limited(&recovered, &app.settings) {
                    if let Some((_, lease)) = publication {
                        lease.release().await;
                    }
                    return Err(login::LIMIT);
                }
                if app.relay_sessions.waiting(id, &app.settings) {
                    if let Some((_, lease)) = publication {
                        lease.release().await;
                    }
                    return Err(recovery::RETRY);
                }
                let attempt = if let Some((_, lease)) = &publication {
                    match recovery::begin(lease, &recovered).await {
                        Ok(at) => Some(at),
                        Err(error) => {
                            if let Some((_, held)) = publication {
                                held.release().await;
                            }
                            return Err(error);
                        }
                    }
                } else {
                    None
                };
                let mut next = station.renew(&recovered["session"]).await;
                if matches!(next, Err(REJECTED))
                    && recovered["remember_password"] == true
                    && recovered["auto_login_unconfirmed"] != true
                    && !text(&recovered["password"]).is_empty()
                    && !text(&recovered["username"]).is_empty()
                {
                    if let Some((_, lease)) = &publication {
                        recovery::continue_attempt(lease, attempt.ok_or(IO)?).await?;
                    }
                    next = login::automatic_login(
                        app,
                        id,
                        &station.base,
                        text(&recovered["type"]),
                        text(&recovered["username"]),
                        text(&recovered["password"]),
                    )
                    .await
                    .and_then(|mut login| {
                        if ident(&login["user_id"])
                            .zip(ident(&recovered["user_id"]))
                            .is_some_and(|(a, b)| a != b)
                        {
                            return Err(FAILED);
                        }
                        if let Some(id) = ident(&login["user_id"]) {
                            recovered["user_id"] = id.into();
                        }
                        recovered["auto_login_unconfirmed"] = true.into();
                        let object = login.as_object_mut().ok_or(FAILED)?;
                        object.retain(|k, v| {
                            matches!(k.as_str(), "cookie" | "access_token" | "refresh_token")
                                && !text(v).is_empty()
                        });
                        Ok(login)
                    });
                }
                match next {
                    Ok(new) => {
                        recovered["session"] = new;
                        recovered["session_issued_at"] = chrono::Utc::now().to_rfc3339().into();
                        recovered["login_status"] = "signed_in".into();
                    }
                    Err(error) => {
                        if let (Some((_, lease)), Some(at)) = (&publication, attempt)
                            && (matches!(error, REJECTED | login::LIMIT)
                                || error.0 == "relay_login_rejected")
                        {
                            recovery::rejected(lease, at, error, &app.settings).await;
                        }
                        if let Some((_, lease)) = publication {
                            lease.release().await;
                        }
                        if error == login::LIMIT {
                            save_session_limit(app, &baseline, &mut doc, idx)?;
                        }
                        return Err(error);
                    }
                }
            }
            *pending = Some(Rotation {
                old: account["session"].clone(),
                account: recovered,
                base: station.base.clone(),
            });
        }
        // A rotated refresh credential cannot be exchanged again if this write fails.
        let rotated = pending.as_ref().ok_or(IO)?;
        recovery::copy_session(&mut doc["accounts"][idx], &rotated.account);
        {
            let mut core = app.core.lock().map_err(|_| IO)?;
            if core.relay.dirty() || read(&app.file)?.as_ref() != Some(&baseline) {
                return Err(CONFLICT);
            }
            baseline = serde_json::to_string_pretty(&crate::relay::durable_document(&doc))
                .map_err(|_| IO)?;
            save(
                &crate::relay::data_path(&app.file, "relay-accounts.json"),
                &baseline,
            )
            .map_err(|_| IO)?;
            core.reset_disk_domains(app, &["relay_accounts"]);
            *pending = None;
            if core.rev != revision {
                return Err(CONFLICT);
            }
        }
        let updated = &doc["accounts"][idx];
        if let Some((shared, lease)) = publication {
            let station_row = rows(&doc, "stations")
                .iter()
                .find(|s| s["id"] == updated["station_id"])
                .ok_or(BAD)?;
            let published = shared.publish(app, updated, station_row).await;
            lease.release().await;
            if published.is_ok() {
                shared.discard_login_lease().await;
            }
            published.map_err(|_| {
                (
                    "relay_login_save_coordination_failed",
                    "WebDAV did not finish saving the login record",
                )
            })?;
        }
        station = Station::new(app, &doc, updated)?;
        resources = station.fetch(updated, force).await;
    }
    let (mut resources, resource_keys) = resources?;
    let (balance, groups) = tokio::join!(station.balance(), station.groups());
    if let Some(groups) = &groups {
        for resource in &mut resources {
            if let Some(name) = groups
                .iter()
                .find(|g| g["id"] == resource["group_id"])
                .and_then(|g| g["name"].as_str())
                .filter(|s| !s.is_empty())
            {
                resource["group_name"] = name.into();
            }
        }
    }
    let resources = crate::relay::safe_resources(Some(&Value::Array(resources)))?;
    let groups = groups
        .map(|groups| crate::relay::safe_groups(Some(&Value::Array(groups))))
        .transpose()?;
    let count = resources.len();
    let station_resource_names = crate::relay::private_string_map(
        Some(&Value::Object(
            resources
                .iter()
                .filter_map(|resource| {
                    Some((text(&resource["id"]).to_owned(), resource["name"].clone()))
                })
                .collect(),
        )),
        160,
    );
    let station_resource_groups = crate::relay::private_group_map(Some(&Value::Object(
        resources
            .iter()
            .filter_map(|resource| {
                Some((
                    text(&resource["id"]).to_owned(),
                    resource["group_id"].clone(),
                ))
            })
            .collect(),
    )));
    let resource_keys = crate::relay::private_string_map(Some(&Value::Object(resource_keys)), 4096);
    let a = &mut list(&mut doc, "accounts")[idx];
    let now = chrono::Utc::now().to_rfc3339();
    if let Some(v) = balance {
        a["balance"] = v.into();
        a["balance_observed_at"] = now.clone().into()
    } else {
        a["balance_observed_at"] = "".into()
    }
    let groups_available = groups.is_some();
    a["groups_available"] = groups_available.into();
    if let Some(groups) = groups {
        a["groups"] = Value::Array(groups)
    }
    let mut active = resources.iter().filter(|r| r["enabled"] == true).peekable();
    let empty = active.peek().is_some()
        && active.all(|r| r["models"] == json!([]) && r["models_observed_at"] != "");
    a["resource_error"] = if count == 0 {
        "no_api_keys"
    } else if empty {
        "no_models"
    } else {
        "none"
    }
    .into();
    a["resources"] = Value::Array(resources);
    a["resource_keys"] = resource_keys.clone();
    a["station_resource_names"] = station_resource_names;
    a["station_resource_groups"] = station_resource_groups;
    app.relay_sessions.clear_refusal(id);
    a["resource_status"] = "ready".into();
    a["login_status"] = "signed_in".into();
    a["auto_login_unconfirmed"] = false.into();
    a["session_limit_at"] = "".into();
    a["login_observed_at"] = now.clone().into();
    a["last_updated_at"] = now.into();
    if !caller.authorized(app) {
        return Err(("unauthorized", "Authentication required"));
    }
    let mut core = app.core.lock().map_err(|_| IO)?;
    let operations_only = core.relay.has_operations_only_over(&persisted);
    if core.rev != revision
        || core.relay.dirty() && !operations_only
        || read(&app.file)?.as_ref() != Some(&baseline)
    {
        return Err(CONFLICT);
    }
    save(
        &crate::relay::data_path(&app.file, "relay-accounts.json"),
        &serde_json::to_string_pretty(&crate::relay::durable_document(&doc)).map_err(|_| IO)?,
    )
    .map_err(|_| IO)?;
    core.reset_disk_domains(app, &["relay_accounts"]);
    for (resource_id, key) in resource_keys.as_object().into_iter().flatten() {
        if let Some(key) = key.as_str().filter(|key| !key.trim().is_empty()) {
            core.relay
                .resource_keys
                .insert((id.to_owned(), resource_id.clone()), key.trim().to_owned());
        }
    }
    core.rev += 1;
    if operations_only {
        let revision = core.rev;
        core.relay
            .absorb_remote_observation(&persisted, doc.clone(), revision)?;
    }
    app.activity.publish(core.rev, "relay.resources");
    if matches!(caller, Caller::Interactive(_)) && doc["accounts"][idx]["auto_grouping"] == true {
        app.maintenance.group(id);
    }
    let mut result = json!({
        "protocol_version":1,
        "account_id":id,
        "revision":core.rev,
        "resource_count":count,
        "resource_status":"ready"
    });
    if matches!(caller, Caller::Maintenance) {
        result["groups_available"] = groups_available.into();
    }
    Ok(result)
}

pub(crate) async fn dispatch_refresh(
    app: &Shared,
    headers: &HeaderMap,
    body: &Value,
) -> Result<Value, Failure> {
    refresh_account(app, Caller::Interactive(headers), body).await
}

pub(crate) async fn dispatch_import(
    app: &Shared,
    headers: &HeaderMap,
    body: &Value,
) -> Result<Value, Failure> {
    import_selected(app, headers, body).await
}

pub async fn resources(
    State(app): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if app.admin.auth(&headers).is_none() {
        return crate::admin::ipc_unauthorized();
    }
    let body = match crate::admin::message::decode_object(&body) {
        Ok(body) => body,
        Err(error) => {
            return crate::admin::ipc_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                error.code,
                error.message,
                false,
            );
        }
    };
    let result = refresh_account(&app, Caller::Interactive(&headers), &body).await;
    if !matches!(result, Err(CONFLICT | BAD))
        && let Some(id) = body["account_id"].as_str()
    {
        app.maintenance.observed(id, result.as_ref().err().copied());
    }
    match result {
        Ok(v) => Json(v).into_response(),
        Err((code, message)) => {
            crate::admin::ipc_error(StatusCode::BAD_REQUEST, "invalid", code, message, false)
        }
    }
}

#[cfg(test)]
mod quota_tests {
    use super::*;
    use axum::{Json, Router, routing::get};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn station_balance_shares_the_usage_quota_unit_cache() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let app = Router::new()
            .route(
                "/api/user/self",
                get(|| async { Json(json!({"success": true, "data": {"quota": 2500}})) }),
            )
            .route(
                "/api/status",
                get(move || {
                    let observed = observed.clone();
                    async move {
                        observed.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"data": {"quota_per_unit": 1000}}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let station = Station {
            base: origin.clone(),
            newapi: true,
            headers: HeaderMap::new(),
            client: Client::new(),
            http: http::test_http(&dir.path().join("journal.json"), (0.0, 0.0)),
        };
        crate::relay::quota::forget(&origin);
        assert_eq!(station.balance().await, Some(2.5));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(station.balance().await, Some(2.5));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        task.abort();
        crate::relay::quota::forget(&origin);
    }

    #[test]
    fn relay_http_rejections_keep_the_original_error_category() {
        let response = |status: u16, body: &str| RelayResponse {
            status,
            headers: HeaderMap::new(),
            body: body.as_bytes().to_vec(),
        };
        assert_eq!(
            decode(response(
                403,
                r#"{"success":false,"message":"new-api-user invalid"}"#
            ))
            .unwrap_err(),
            ACCOUNT_HEADER_REJECTED
        );
        assert_eq!(
            decode(response(503, r#"{"code":"SECURITY_PROOF_REQUIRED"}"#)).unwrap_err(),
            VERIFICATION_REQUIRED
        );
        assert_eq!(
            decode(response(403, r#"{"success":false,"message":"forbidden"}"#)).unwrap_err(),
            REQUEST_REJECTED
        );
        assert_eq!(
            decode(response(500, r#"{"code":"SECURITY_PROOF_REQUIRED"}"#)).unwrap_err(),
            REQUEST_REJECTED
        );
        assert_eq!(
            decode(response(200, "not-json")).unwrap_err(),
            INVALID_RESPONSE
        );
        assert_eq!(
            decode(response(200, r#"{"success":false,"code":500}"#)).unwrap_err(),
            INVALID_RESPONSE
        );
        assert_eq!(decode(response(401, "")).unwrap_err(), REJECTED);
    }
}
