use crate::Shared;
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

const EXPOSE_HEADERS: &str = "x-litellm-semantic-filter, x-litellm-semantic-filter-tools, x-litellm-adaptive-router-model, x-litellm-applied-guardrails, x-litellm-guardrail-scan-id, x-litellm-guardrail-scan-metadata, x-litellm-cache-key, x-litellm-cache-scope";
const CORS_METHODS: &str = "DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, QUERY";
const PREFLIGHT_VARY: &str = "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network";

const ROOT_HTML: &[u8] = include_bytes!("../resources/gateway/root.html");
const UI_CONFIG: &[u8] = include_bytes!("../resources/gateway/litellm-ui-config.json");
const ROUTES: &[u8] = include_bytes!("../resources/gateway/routes.json");
const PUBLIC_ENDPOINTS: &[u8] = include_bytes!("../resources/gateway/public-endpoints.json");
const OPENAPI: &[u8] = include_bytes!("../resources/gateway/openapi.json");

fn bytes_response(body: &'static [u8], content_type: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .expect("static response")
}

pub async fn root() -> Response {
    bytes_response(ROOT_HTML, "text/html; charset=utf-8")
}

pub async fn openapi() -> Response {
    bytes_response(OPENAPI, "application/json")
}

pub async fn routes() -> Response {
    bytes_response(ROUTES, "application/json")
}

pub async fn ui_config() -> Response {
    bytes_response(UI_CONFIG, "application/json")
}

pub async fn public_endpoints() -> Response {
    bytes_response(PUBLIC_ENDPOINTS, "application/json")
}

fn insert_if_absent(headers: &mut HeaderMap, name: HeaderName, value: &'static str) {
    if !headers.contains_key(&name) {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

fn apply_security_headers(headers: &mut HeaderMap) {
    insert_if_absent(headers, header::SERVER, "uvicorn");
    insert_if_absent(headers, header::X_FRAME_OPTIONS, "DENY");
    insert_if_absent(
        headers,
        HeaderName::from_static("content-security-policy"),
        "frame-ancestors 'none'",
    );
    insert_if_absent(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
}

fn apply_simple_cors(headers: &mut HeaderMap, origin_present: bool) {
    if origin_present {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        headers.insert(
            HeaderName::from_static("access-control-expose-headers"),
            HeaderValue::from_static(EXPOSE_HEADERS),
        );
    }
    let vary = headers
        .get(header::VARY)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if vary.is_empty() {
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    } else if !vary
        .split(',')
        .any(|part| part.trim().eq_ignore_ascii_case("origin"))
    {
        if let Ok(mut combined) = HeaderValue::from_str(&format!("{vary}, Origin")) {
            combined.set_sensitive(false);
            headers.insert(header::VARY, combined);
        }
    }
}

fn preflight(origin_present: bool, requested_headers: Option<&str>) -> Response {
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::VARY, PREFLIGHT_VARY)
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, CORS_METHODS)
        .header("access-control-max-age", "600")
        .body(Body::from("OK"))
        .expect("preflight response");
    let headers = response.headers_mut();
    if origin_present {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
    }
    if let Some(requested_headers) = requested_headers {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_str(requested_headers).expect("request headers are valid"),
        );
    }
    apply_security_headers(headers);
    response
}

fn head_not_allowed(origin_present: bool) -> Response {
    let mut response = Response::builder()
        .status(StatusCode::METHOD_NOT_ALLOWED)
        .header(header::ALLOW, "GET")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, "31")
        .body(Body::empty())
        .expect("HEAD response");
    apply_security_headers(response.headers_mut());
    apply_simple_cors(response.headers_mut(), origin_present);
    response
}

fn health_options() -> Response {
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::ALLOW, "GET, OPTIONS")
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, OPTIONS")
        .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "*")
        .body(Body::empty())
        .expect("health options response");
    apply_security_headers(response.headers_mut());
    apply_simple_cors(response.headers_mut(), false);
    response
}

pub async fn compatibility(State(app): State<Shared>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if path == "/ipc" || path.starts_with("/ipc/") || path == "/ui" || path.starts_with("/ui/") {
        return next.run(request).await;
    }
    let origin_present = request.headers().contains_key(header::ORIGIN);
    if !app
        .gateway_running
        .load(std::sync::atomic::Ordering::Acquire)
    {
        let mut response = (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({
                "error": {
                    "message": "The gateway service is stopped",
                    "type": "service_unavailable",
                    "code": "service_stopped"
                }
            })),
        )
            .into_response();
        apply_simple_cors(response.headers_mut(), origin_present);
        apply_security_headers(response.headers_mut());
        return response;
    }
    let path = path.to_owned();
    let requested_headers = request
        .headers()
        .get("access-control-request-headers")
        .and_then(|value| value.to_str().ok());
    if request.method() == Method::OPTIONS
        && path != "/codex/models"
        && origin_present
        && request
            .headers()
            .contains_key("access-control-request-method")
    {
        return preflight(origin_present, requested_headers);
    }
    if request.method() == Method::OPTIONS
        && matches!(
            path.as_str(),
            "/health/liveness" | "/health/liveliness" | "/health/readiness"
        )
    {
        return health_options();
    }
    if request.method() == Method::HEAD
        && (path.starts_with("/health")
            || matches!(
                path.as_str(),
                "/routes" | "/.well-known/litellm-ui-config" | "/public/endpoints"
            ))
    {
        return head_not_allowed(origin_present);
    }
    let mut response = next.run(request).await;
    if path == "/codex/models" {
        insert_if_absent(response.headers_mut(), header::SERVER, "uvicorn");
        return response;
    }
    if matches!(path.as_str(), "/openai/v1/live" | "/openai/v1/realtime")
        && response.status().is_server_error()
    {
        insert_if_absent(response.headers_mut(), header::SERVER, "uvicorn");
        return response;
    }
    if response.status().is_server_error()
        && (path == "/batches"
            || path.starts_with("/batches/")
            || path == "/v1/batches"
            || path.starts_with("/v1/batches/"))
    {
        insert_if_absent(response.headers_mut(), header::SERVER, "uvicorn");
        return response;
    }
    let headers = response.headers_mut();
    apply_simple_cors(headers, origin_present);
    apply_security_headers(headers);
    response
}
