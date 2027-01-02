use crate::{App, core::Failure, wire::endpoint_for};
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::{collections::BTreeSet, time::Duration};

const BAD: Failure = ("invalid_request", "Invalid probe parameters");
const LIST: &str = "openai-models-v1";
#[path = "probe/catalog.rs"]
mod catalog;
pub(crate) use catalog::assistant_models;
#[path = "probe/context.rs"]
mod context;
#[path = "probe/identity.rs"]
mod identity;
#[path = "probe/matrix.rs"]
mod matrix;
use crate::{config::Route, wire::Wire};

pub(crate) fn endpoint_for_route(base: &str, managed_provider: Option<&str>, wire: Wire) -> String {
    if wire == Wire::Chat
        && managed_provider.is_some_and(|provider| crate::workbuddy::PROVIDERS.contains(&provider))
    {
        return format!("{}/chat/completions", base.trim_end_matches('/'));
    }
    wire.endpoint(base)
}

async fn route_credential(app: &App, route: &Route) -> Option<String> {
    if let Some(provider) = route
        .managed_provider
        .as_deref()
        .filter(|provider| crate::workbuddy::PROVIDERS.contains(provider))
    {
        return app.workbuddy.get()?.credential(provider, &route.base).await;
    }
    if let Some(account) = route.key.strip_prefix(crate::provider_auth::MARKER) {
        if !crate::provider_auth::trusted_endpoint(&route.base) {
            return None;
        }
        return app
            .provider_auth
            .credential(account)
            .await
            .ok()
            .map(|(credential, _)| credential);
    }
    Some(route.key.clone())
}

async fn request(app: &App, route: &Route, wire: Wire, body: &Value) -> reqwest::RequestBuilder {
    let credential = route_credential(app, route).await.unwrap_or_default();
    let mut request = app
        .client
        .post(endpoint_for_route(
            &route.base,
            route.managed_provider.as_deref(),
            wire,
        ))
        .json(body);
    if wire == Wire::Chat
        && route
            .managed_provider
            .as_deref()
            .is_some_and(|provider| crate::workbuddy::PROVIDERS.contains(&provider))
    {
        let global = route.managed_provider.as_deref() == Some(crate::workbuddy::GLOBAL);
        for (name, value) in crate::gateway::workbuddy::chat_headers(
            global,
            crate::gateway::workbuddy::stable_conversation_id(body),
        ) {
            request = request.header(name, value);
        }
    }
    if wire == Wire::Messages {
        request
            .header("x-api-key", credential)
            .header("anthropic-version", "2023-06-01")
    } else if !credential.is_empty() {
        request.bearer_auth(credential)
    } else {
        request
    }
}

fn checked_at() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

const SPEED_PROMPT: &str = "Write a continuous explanation of how a computer boots, in as much detail as you can. Do not stop early and do not ask questions.";

#[path = "probe/precision.rs"]
mod precision;
#[path = "probe/speed.rs"]
mod speed;

pub async fn run(app: &App, params: &Value) -> Result<Value, Failure> {
    if params["domain"] == "webdav" {
        return crate::webdav::probe(app, params).await;
    }
    if params.as_object().ok_or(BAD)?.keys().any(|k| {
        !matches!(
            k.as_str(),
            "domain"
                | "provider_id"
                | "model_id"
                | "kind"
                | "probe_kind"
                | "values"
                | "deployment_id"
                | "api_key_name"
        )
    }) || params.get("values").is_some_and(|v| !v.is_object())
        || params
            .get("domain")
            .is_some_and(|x| x != "providers_models")
        || params
            .get("provider_id")
            .is_some_and(|x| x.as_str().is_none_or(str::is_empty))
        || params
            .get("api_key_name")
            .is_some_and(|x| x.as_str().is_none_or(str::is_empty))
    {
        return Err(BAD);
    }
    let kind = [
        &params["kind"],
        &params["probe_kind"],
        &params["values"]["kind"],
        &params["values"]["probe_kind"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|s| !s.is_empty())
    .unwrap_or("identity")
    .to_ascii_lowercase();
    let kind = kind.as_str();
    if !matches!(
        kind,
        "reachability" | "identity" | "speed" | "context" | "full" | "precision"
    ) {
        return Err(("unsupported_probe", "Unsupported probe kind"));
    }
    let selected = params["provider_id"].as_str();
    let requested = params
        .get("model_id")
        .or_else(|| params.get("deployment_id"));
    let (mut config, selection) = {
        let mut core = app
            .core
            .lock()
            .map_err(|_| ("core_error", "Core unavailable"))?;
        let config = core.probe_config()?;
        let selection = if let Some(value) = requested {
            let id = value.as_str().filter(|s| !s.is_empty()).ok_or(BAD)?;
            let Some(index) = config
                .routes
                .iter()
                .position(|r| r.id == id && selected.is_none_or(|p| r.info["provider"] == p))
            else {
                return Ok(
                    json!({"ok":false,"available":false,"protocols":[],"detail":"The selected model is unavailable","model_id":id}),
                );
            };
            Some((index, core.begin_probe(id)))
        } else {
            None
        };
        (config, selection)
    };
    config.set_runtime_config(&app.file);
    if let Some((index, sequence)) = selection {
        let route = &config.routes[index];
        let result = model_probe(app, &config, route, kind, sequence).await?;
        let mut core = app
            .core
            .lock()
            .map_err(|_| ("core_error", "Core unavailable"))?;
        let revision = core.rev;
        if !core.finish_probe(app, &route.id, sequence, &result)? {
            return Ok(
                json!({"ok":false,"protocols":[],"status":"cancelled","detail":"The route changed or a newer press replaced this check"}),
            );
        }
        if core.rev != revision {
            app.activity.publish(core.rev, "probe");
        }
        return Ok(result);
    }
    if let Some(provider) = selected
        && config.doc["providers"].get(provider).is_some()
    {
        return catalog::fetch(app, &config.doc, provider, params["api_key_name"].as_str()).await;
    }
    let mut targets = Vec::new();
    for route in &config.routes {
        let Some(provider) = route.info["provider"].as_str() else {
            continue;
        };
        if selected.is_none_or(|s| s == provider)
            && !targets.iter().any(|(id, _, _)| *id == provider)
        {
            targets.push((provider.to_owned(), route.base.clone(), route.key.clone()));
        }
    }
    let answers = join_all(targets.into_iter().map(|(id, base, key)| async move {
        let mut request = app
            .client
            .get(endpoint_for(&base, "models"))
            .timeout(Duration::from_secs(15));
        if !key.is_empty() {
            request = request.bearer_auth(&key);
        }
        (id, models(request).await)
    }))
    .await;
    let mut unique = BTreeSet::new();
    let mut providers = Vec::new();
    for (id, answer) in answers {
        let available = answer.is_some();
        let names = answer.unwrap_or_default();
        providers.push(json!({"id":id,"available":available,"model_count":names.len()}));
        unique.extend(names);
    }
    let ok = !providers.is_empty() && providers.iter().all(|p| p["available"] == true);
    let detail = if providers.is_empty() {
        "No provider model endpoint is configured"
    } else if ok {
        "Provider model endpoint probe succeeded"
    } else {
        "Provider model endpoint probe failed"
    };
    Ok(
        json!({"ok":ok,"protocols":[LIST],"detail":detail,"providers":providers,"model_count":unique.len(),"models":unique.into_iter().take(2048).collect::<Vec<_>>()}),
    )
}

pub(crate) async fn provider_catalog(
    app: &App,
    doc: &Value,
    provider_id: &str,
    api_key_name: Option<&str>,
    headers: &[(&str, &str)],
) -> Result<Value, Failure> {
    catalog::fetch_with_headers(app, doc, provider_id, api_key_name, headers).await
}

pub(crate) async fn pending_provider_catalog(
    app: &App,
    session: &str,
    pending: &Value,
) -> Result<Value, Failure> {
    catalog::fetch_pending(app, session, pending).await
}

pub(crate) async fn account_catalog(
    app: &App,
    doc: &Value,
    provider_id: &str,
    account_ref: &str,
) -> Result<Value, Failure> {
    catalog::fetch_account(app, doc, provider_id, account_ref).await
}

async fn model_probe(
    app: &App,
    config: &crate::config::Config,
    route: &Route,
    kind: &str,
    sequence: u64,
) -> Result<Value, Failure> {
    if kind == "context" {
        let declared = config
            .routes
            .iter()
            .filter(|r| r.name == route.name)
            .filter_map(|r| r.context)
            .min();
        return Ok(context::run(app, route, declared).await);
    }
    if kind == "identity" {
        let mut result = identity::run(app, route).await;
        identity::apply(app, route, sequence, &mut result).await;
        return Ok(result);
    }
    if kind == "precision" {
        let mut result = matrix::run(app, route, None).await;
        result["kind"] = kind.into();
        precision::apply(app, route, sequence, &mut result).await;
        return Ok(result);
    }
    if matches!(kind, "speed" | "full") {
        let speed = speed::run(app, route).await;
        if !app
            .core
            .lock()
            .is_ok_and(|c| c.probe_current(&route.id, sequence))
        {
            return Ok(json!({"status":"cancelled","detail":"A newer press replaced this check"}));
        }
        let mut reply = if kind == "speed" {
            matrix::speed_only(route, &speed)
        } else {
            matrix::run(app, route, Some(&speed)).await
        };
        reply["kind"] = kind.into();
        reply["speed_test"] = speed;
        if kind == "full" {
            precision::apply(app, route, sequence, &mut reply).await;
            if reply["available"] == true
                && !route.image()
                && !route.video()
                && !route.audio
                && app
                    .core
                    .lock()
                    .is_ok_and(|core| core.probe_current(&route.id, sequence))
            {
                let mut identity = identity::run(app, route).await;
                identity::apply(app, route, sequence, &mut identity).await;
                reply["identity"] = identity["identity"].take();
                if let Some(finding) = identity["degradation"].as_object_mut() {
                    for (key, value) in finding.iter_mut() {
                        if key != "precision" && key != "precision_capture" {
                            reply["degradation"][key] = value.take();
                        }
                    }
                }
            }
        }
        return Ok(reply);
    }
    let mut result = matrix::run(app, route, None).await;
    result["kind"] = kind.into();
    Ok(result)
}

async fn models(builder: reqwest::RequestBuilder) -> Option<Vec<String>> {
    let mut response = builder.send().await.ok()?.error_for_status().ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > 4 * 1024 * 1024 {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    let json: Value = serde_json::from_slice(&body).ok()?;
    if json
        .get("error")
        .is_some_and(|v| !v.is_null() && v != false)
        || json["success"] == false
    {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    Some(
        json["data"]
            .as_array()?
            .iter()
            .filter_map(|x| {
                x.as_str()
                    .or_else(|| x["id"].as_str())
                    .map(str::trim)
                    .filter(|id| {
                        !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
                    })
                    .map(str::to_owned)
            })
            .filter(|id| seen.insert(id.clone()))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workbuddy_chat_probe_uses_the_account_chat_endpoint() {
        assert_eq!(
            endpoint_for_route(
                "https://copilot.tencent.com/v2",
                Some(crate::workbuddy::CN),
                Wire::Chat,
            ),
            "https://copilot.tencent.com/v2/chat/completions"
        );
        assert_eq!(
            endpoint_for_route(
                "https://www.workbuddy.ai/v2",
                Some(crate::workbuddy::GLOBAL),
                Wire::Chat,
            ),
            "https://www.workbuddy.ai/v2/chat/completions"
        );
    }

    #[test]
    fn non_workbuddy_probe_endpoints_keep_the_wire_path_rules() {
        assert_eq!(
            endpoint_for_route("https://api.example.test/v1", None, Wire::Chat),
            "https://api.example.test/v1/chat/completions"
        );
        assert_eq!(
            endpoint_for_route(
                "https://copilot.tencent.com/v2",
                Some(crate::workbuddy::CN),
                Wire::Responses,
            ),
            "https://copilot.tencent.com/v2/v1/responses"
        );
    }
}
