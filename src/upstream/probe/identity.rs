use crate::{
    App,
    config::Route,
    wire::{Wire, endpoint_for},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;

pub async fn run(app: &App, route: &Route) -> Value {
    let (surface, path, mut body) = match route.wire {
        Wire::Messages => (
            "anthropic",
            "messages",
            json!({"messages":[{"role":"user","content":"Reply with exactly: OK"}],"max_tokens":16,"stream":false}),
        ),
        Wire::Responses => (
            "openai/responses",
            "responses",
            json!({"input":"Reply with exactly: OK","max_output_tokens":16,"stream":false}),
        ),
        _ => (
            "openai/chat",
            "chat/completions",
            json!({"messages":[{"role":"user","content":"Reply with exactly: OK"}],"max_tokens":16,"stream":false}),
        ),
    };
    body["model"] = route.probe_model().into();
    let mut req = app
        .client
        .post(endpoint_for(&route.base, path))
        .json(&body)
        .timeout(Duration::from_secs(30));
    if route.wire == Wire::Messages {
        req = req
            .header("x-api-key", &route.key)
            .header("anthropic-version", "2023-06-01");
    } else if !route.key.is_empty() {
        req = req.bearer_auth(&route.key);
    }
    let checked = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let response = match req.send().await {
        Ok(v) => v,
        Err(_) => {
            return result(
                route,
                surface,
                "unreachable",
                json!({"status":"unreachable","detail":"The identity endpoint did not respond","checked_at":checked}),
            );
        }
    };
    let status = response.status().as_u16();
    let value = response.json::<Value>().await.unwrap_or_default();
    if !((200..300).contains(&status)) {
        return result(
            route,
            surface,
            "rejected",
            json!({"status":"rejected","http_status":status,"checked_at":checked}),
        );
    }
    let text = extract(&value, route.wire);
    if text.trim().is_empty() {
        return result(
            route,
            surface,
            "invalid_response",
            json!({"status":"invalid_response","http_status":status,"checked_at":checked}),
        );
    }
    let fingerprint = format!("{:x}", Sha256::digest(text.as_bytes()));
    result(
        route,
        surface,
        "available",
        json!({"status":"available","http_status":status,"model":route.probe_model(),"surface":surface,"fingerprint":fingerprint,"sample":text.chars().take(80).collect::<String>(),"checked_at":checked}),
    )
}
fn extract(v: &Value, wire: Wire) -> String {
    match wire {
        Wire::Messages => v["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        Wire::Responses => v["output_text"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| {
                v["output"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item["content"].as_array())
                    .flatten()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("")
            }),
        _ => v["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    }
}
fn result(route: &Route, surface: &str, status: &str, identity: Value) -> Value {
    let ok = status == "available";
    json!({"ok":ok,"available":ok,"unreachable":status=="unreachable","kind":"identity","model_id":route.id,"provider_id":route.info["provider"],"protocols":if ok{vec![surface]}else{vec![]},"recommended_surface":ok.then_some(surface),"surfaces":[{"surface":surface,"available":ok,"status":status}],"summary":{"statuses":{surface:status},"available_surfaces":if ok{vec![surface]}else{vec![]},"unavailable_surfaces":if ok{vec![]}else{vec![surface]},"unreachable_surfaces":if status=="unreachable"{vec![surface]}else{vec![]}},"identity":identity,"detail":status})
}
#[path = "identity/dubias.rs"]
mod dubias;

#[path = "identity/claude.rs"]
mod claude;
#[path = "identity/modelprint.rs"]
mod modelprint;
pub(super) async fn apply(app: &App, route: &Route, sequence: u64, result: &mut Value) {
    if route
        .probe_model()
        .to_ascii_lowercase()
        .starts_with("claude")
        || route.name.to_ascii_lowercase().starts_with("claude")
    {
        result["degradation"] = claude::run(app, route, sequence).await;
    } else {
        result["degradation"] = modelprint::run(app, route, sequence).await;
    }
}
