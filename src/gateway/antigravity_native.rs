//! First-party Antigravity endpoints on the normal gateway listener.
use super::*;
use axum::http::Method;
use futures_util::StreamExt;
mod catalog;

fn google_base() -> String {
    std::env::var("YOUNG_ROUTER_ANTIGRAVITY_GOOGLE_BASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "https://daily-cloudcode-pa.googleapis.com".into())
        .trim_end_matches('/')
        .to_owned()
}
fn google(client: &reqwest::Client, req: &Request, path: &str) -> reqwest::RequestBuilder {
    let url = format!("{}/{path}", google_base());
    let mut builder = client.request(req.method().clone(), url);
    for name in [
        "accept",
        "authorization",
        "cookie",
        "user-agent",
        "x-goog-api-client",
        "x-goog-api-key",
        "x-goog-user-project",
        "x-cloudaicompanion-trace-id",
    ] {
        if let Some(value) = req.headers().get(name) {
            builder = builder.header(name, value);
        }
    }
    if let Some(content_type) = req.headers().get("content-type") {
        builder = builder.header("content-type", content_type);
    } else {
        builder = builder.header("content-type", "application/json");
    }
    builder
}
fn google_path(request: &Request, path: &str) -> String {
    let mut target = path.to_owned();
    if let Some(query) = request.uri().query() {
        target.push('?');
        target.push_str(query);
    }
    target
}
async fn forward(
    client: &reqwest::Client,
    req: Request,
    path: &str,
    bytes: Option<Bytes>,
) -> Response {
    let target = google_path(&req, path);
    let builder = google(client, &req, &target);
    let bytes = match bytes {
        Some(bytes) => bytes,
        None => match axum::body::to_bytes(req.into_body(), 64 * 1024 * 1024).await {
            Ok(bytes) => bytes,
            Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        },
    };
    let Ok(upstream) = builder.body(bytes).send().await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let mut response = Response::builder()
        .status(upstream.status())
        .header("cache-control", "no-store");
    for name in [
        "content-type",
        "retry-after",
        "request-id",
        "x-goog-request-id",
        "x-request-id",
    ] {
        if let Some(value) = upstream.headers().get(name) {
            response = response.header(name, value);
        }
    }
    response
        .body(Body::from_stream(upstream.bytes_stream()))
        .unwrap()
}

pub(super) async fn handle(
    app: Shared,
    peer: SocketAddr,
    mut request: Request,
    parsed: &mut bool,
) -> Response {
    if !peer.ip().is_loopback() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some((token, path)) = request
        .uri()
        .path()
        .strip_prefix("/antigravity/")
        .and_then(|s| s.split_once('/'))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let dir = app.home.join(".gemini/antigravity");
    let Ok(marker) = tokio::fs::read_to_string(dir.join("native_catalog.on")).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if uuid::Uuid::parse_str(token).is_err()
        || !marker.trim().ends_with(&format!("/antigravity/{token}"))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if path == "health" {
        return StatusCode::OK.into_response();
    }
    let path = path.to_owned();
    if (path.starts_with("v1internal:") || path.starts_with("v1internal/"))
        && !matches!(
            path.as_str(),
            "v1internal:streamGenerateContent"
                | "v1internal:countTokens"
                | "v1internal:fetchAvailableModels"
        )
    {
        return forward(&app.client, request, &path, None).await;
    }
    let current = app.current();
    let identity = match tokio::fs::read(dir.join("custom_model_identities.json")).await {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Invalid Antigravity identity file",
                )
                    .into_response();
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let rows = crate::antigravity_bridge::project(&current.antigravity_native(), "", "");
    let catalog = catalog::build(&rows, &identity);
    if request.method() == Method::GET && path == "v1beta/models" {
        return Json(json!({"models":catalog.models})).into_response();
    }
    if request.method() == Method::POST && path == "v1internal:fetchAvailableModels" {
        let mut local = catalog.value;
        if request.headers().contains_key("authorization")
            || request.headers().contains_key("x-goog-api-key")
        {
            let target = google_path(&request, &path);
            let Ok(bytes) = axum::body::to_bytes(
                std::mem::replace(request.body_mut(), Body::empty()),
                64 * 1024 * 1024,
            )
            .await
            else {
                return StatusCode::PAYLOAD_TOO_LARGE.into_response();
            };
            if let Ok(response) = google(&app.client, &request, &target)
                .timeout(std::time::Duration::from_millis(2500))
                .body(bytes)
                .send()
                .await
                && response.status().is_success()
                && let Ok(remote) = response.json::<Value>().await
            {
                catalog::merge(&mut local, remote.get("response").unwrap_or(&remote));
            }
        }
        return Json(local).into_response();
    }
    if request.method() != Method::POST {
        return method_not_allowed("POST");
    }
    let Ok(bytes) = axum::body::to_bytes(
        std::mem::replace(request.body_mut(), Body::empty()),
        64 * 1024 * 1024,
    )
    .await
    else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let Ok(mut body) = serde_json::from_slice::<Value>(&bytes) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !body.is_object() {
        return expected_object_response("gemini");
    }
    *parsed = true;
    let native_google = path.starts_with("v1internal:")
        || (path.starts_with("v1beta/models/") && !path.contains("antigravity"));
    let count = path == "v1internal:countTokens"
        || (path.starts_with("v1beta/models/") && path.ends_with(":countTokens"));
    let internal = native_google && (count || path == "v1internal:streamGenerateContent");
    let suffix = if count {
        ":countTokens"
    } else {
        ":streamGenerateContent"
    };
    let id = if internal {
        body["model"]
            .as_str()
            .or_else(|| body["request"]["model"].as_str())
    } else {
        path.strip_prefix("v1beta/")
            .and_then(|s| s.strip_suffix(suffix))
    };
    let route = id.and_then(|id| {
        catalog
            .routes
            .get(id)
            .or_else(|| catalog.routes.get(id.strip_prefix("models/")?))
    });
    if native_google && route.is_none() {
        return forward(&app.client, request, &path, Some(bytes)).await;
    }
    let Some(model) = route else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error":{"code":404,"message":"Unknown Antigravity model"}})),
        )
            .into_response();
    };
    if internal && body["request"].is_object() {
        body = body["request"].take();
    }
    if count && body["generateContentRequest"].is_object() {
        body = body["generateContentRequest"].take();
    }
    crate::image_context::rewrite_native_media(&app, &mut body);
    body["model"] = model.clone().into();
    if count {
        let chat = match gemini_adapter::to_chat_request(&body, model, Default::default()) {
            Ok(chat) => chat,
            Err(error) => {
                return (StatusCode::BAD_REQUEST, Json(error.error_body())).into_response();
            }
        };
        return match tokio::task::spawn_blocking(move || {
            context_window::measured_input_tokens(&chat)
        })
        .await
        {
            Ok(Some(total)) => Json(json!({"totalTokens":total})).into_response(),
            Ok(None) => StatusCode::BAD_REQUEST.into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }
    let mut builder = Request::post("/v1beta/models/antigravity:streamGenerateContent")
        .header("content-type", "application/json")
        .header("x-young-router-client", "antigravity");
    if !current.key.is_empty() {
        builder = builder.header("x-goog-api-key", &current.key);
    }
    let Ok(synthetic) = builder.body(Body::from(body.to_string())) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let endpoint = gemini_adapter::GeminiEndpoint {
        model: model.clone(),
        action: gemini_adapter::GeminiAction::StreamGenerateContent,
    };
    let response = Box::pin(serve_gemini_endpoint(
        app, peer, synthetic, endpoint, parsed,
    ))
    .await;
    if !internal || !response.status().is_success() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    let frames = gemini_adapter::recovery_frames(body)
        .into_data_stream()
        .map(|frame| {
            frame.map(|bytes| match chat_payload(&bytes) {
                Some(v) if v.get("error").is_none() => format!(
                    "data: {}\n\n",
                    json!({"response":v,"traceId":"","metadata":{}})
                )
                .into(),
                _ => bytes,
            })
        });
    Response::from_parts(parts, Body::from_stream(frames))
}
