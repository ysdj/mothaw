//! In-process bridge. No station credentials are exposed to the Web host.
use super::*;
use young_router_ui::{RelayHost, RelayRequest};

pub(crate) fn desktop_host(app: Shared, token: String) -> RelayHost {
    let runtime = tokio::runtime::Handle::current();
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {token}").parse().expect("desktop session"),
    );
    Box::new(move |request, complete| {
        let app = app.clone();
        let headers = headers.clone();
        runtime.spawn(async move {
            complete(
                handle_request(&app, &headers, request)
                    .await
                    .map_err(|error| error.to_string()),
            );
        });
    })
}

async fn handle_request(
    app: &Shared,
    headers: &HeaderMap,
    request: RelayRequest,
) -> Result<Value, BrowserError> {
    if app.admin.auth(headers).is_none() {
        return Err(BrowserError::Protocol);
    }
    match request {
        RelayRequest::Login(body) => {
            let login = parse_start(&body, &app.file).map_err(|_| BrowserError::InvalidOrigin)?;
            Ok(
                json!({"url":station_surface_url(&login.origin, Some("login"))?,
                "username":login.username,"password":login.password,
                "label":login.label,"user_agent":crate::gateway::browser_user_agent()}),
            )
        }
        RelayRequest::Dashboard(body) => dashboard(&app.file, &body),
        RelayRequest::Verify {
            request,
            observation,
            cancelled,
        } => {
            let waiting = json!({"status":"waiting"});
            let login =
                parse_start(&request, &app.file).map_err(|_| BrowserError::InvalidOrigin)?;
            let origin =
                reqwest::Url::parse(&login.origin).map_err(|_| BrowserError::InvalidOrigin)?;
            if !same_origin(crate::config::text(&observation["origin"]), &origin) {
                return Err(BrowserError::InvalidOrigin);
            }
            let storage = serde_json::from_value(observation["storage"].clone())
                .map_err(|_| BrowserError::Protocol)?;
            let cookie = cookie_header_for(
                observation["cookies"]
                    .as_array()
                    .ok_or(BrowserError::Protocol)?,
                origin.host_str().ok_or(BrowserError::InvalidOrigin)?,
            );
            let candidate = browser_credentials(&login.kind, &cookie, &storage, "");
            if candidate.is_null() || cancelled.load(Ordering::Acquire) {
                return Ok(waiting);
            }
            let Ok(Some(session)) =
                verify_browser_session(app, &login.origin, &login.kind, candidate).await
            else {
                return Ok(waiting);
            };
            let identity = BrowserIdentity {
                account_id: login.account_id,
                kind: login.kind,
                label: login.label,
                origin: login.origin,
                username: login.username,
                pending_account: login.pending_account,
                station_id: login.station_id,
                station_name: login.station_name,
                station_type: login.station_type,
                station_origin: login.station_origin,
            };
            let _guard = app.relay_edits.lock().await;
            if cancelled.load(Ordering::Acquire) {
                return Ok(json!({"status":"closed"}));
            }
            let password = observation["password"]
                .as_str()
                .filter(|s| s.len() <= 4096)
                .unwrap_or_default();
            Ok(
                finish_browser_login(app, headers, &identity, &session, password)
                    .await
                    .unwrap_or_else(|(code, _)| json!({"status":"rejected","code":code})),
            )
        }
    }
}

fn dashboard(config: &std::path::Path, body: &Value) -> Result<Value, BrowserError> {
    let origin = crate::relay::normalize_relay_origin(&body["origin"])
        .map_err(|_| BrowserError::InvalidOrigin)?;
    let account = crate::relay::browser_account(
        config,
        crate::config::text(&body["account_id"]),
        crate::config::text(&body["type"]),
        &origin,
    )
    .ok_or(BrowserError::InvalidOrigin)?;
    let session = &account["session"];
    if crate::config::text(&session["cookie"]).is_empty()
        && crate::config::text(&session["access_token"]).is_empty()
    {
        return Err(BrowserError::Protocol);
    }
    let url = station_surface_url(&origin, body["dashboard_path"].as_str())?;
    Ok(
        json!({"url":url,"label":body["label"],"user_agent":crate::gateway::browser_user_agent(),
        "session":session,"username":account["username"],"user_id":account["user_id"],"type":account["type"]}),
    )
}
