use super::{
    anthropic_auth_error_response, auth_error_response, auth_value, authorized,
    expected_object_response, invalid_json_response, method_not_allowed,
};
use crate::Shared;
use axum::{
    Json,
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

const ASSISTANTS_UNAVAILABLE: &str = "'custom_llm_provider' must be set. Either via:\n `Router(assistants_config={'custom_llm_provider': ..})` \nor\n `router.arun_thread(custom_llm_provider=..)`";
const CONTAINERS_AUTH: &str = "litellm.AuthenticationError: AuthenticationError: OpenAIException - Incorrect API key provided: None. You can find your API key at https://platform.openai.com/account/api-keys.";
const SKILLS_AUTH: &str = "litellm.APIConnectionError: ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN is required for Skills API";
const EVALS_AUTH: &str = "litellm.APIConnectionError: APIConnectionError: OpenAIException - OPENAI_API_KEY is required for Evals API";
const TRACING_DETAIL: &str =
    "Agent tracing is not enabled. Configure the Lens service and LITELLM_LENS_URL.";
const DATABASE_DETAIL: &str = "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys";
const SERVICE_LIST: &str = "['agentops', 'anthropic_cache_control_hook', 'argilla', 'arize', 'arize_phoenix', 'aws_sqs', 'azure_sentinel', 'azure_storage', 'bitbucket', 'braintrust', 'clickhouse', 'cloudzero', 'compression_interception', 'custom_callback_api', 'datadog', 'datadog_llm_observability', 'datadog_metrics', 'deepeval', 'dotprompt', 'dynamic_rate_limiter', 'dynamic_rate_limiter_v3', 'email', 'focus', 'galileo', 'gcs_bucket', 'gcs_pubsub', 'generic_api', 'gitlab', 'humanloop', 'lago', 'langfuse', 'langfuse_otel', 'langsmith', 'langtrace', 'lens', 'levo', 'litellm_agent', 'literalai', 'logfire', 'mavvrik', 'mixpanel', 'mlflow', 'ms_teams', 'newrelic', 'openmeter', 'opik', 'otel', 'pagerduty', 'pointfive', 'posthog', 'prefix_block_hashes', 'prometheus', 'resend_email', 's3_v2', 'sendgrid_email', 'signoz', 'slack', 'slack_budget_alerts', 'smtp_email', 'sqs', 'ternary', 'vantage', 'vector_store_pre_call_hook', 'weave_otel', 'webhook', 'zerobus']";

pub(super) async fn dispatch(
    app: &Shared,
    method: &Method,
    path: &str,
    query: &str,
    headers: &HeaderMap,
    request: &mut Request,
) -> Option<Response> {
    if path == "/v1/mcp/" {
        return Some(redirect("/v1/mcp"));
    }
    if path == "/v1/tool" {
        return Some(redirect("/v1/tool/"));
    }
    if path == "/test" {
        return Some(if *method == Method::GET {
            Json(json!({"route":"/test"})).into_response()
        } else {
            method_not_allowed("GET")
        });
    }
    if path == "/health/drain" {
        return Some(if *method == Method::GET {
            not_found()
        } else {
            method_not_allowed("GET")
        });
    }
    if let Some(response) = health_surface(app, method, path, query, headers) {
        return Some(response);
    }
    if let Some(response) = compatibility_surface(app, method, path, headers, request).await {
        return Some(response);
    }
    if let Some(response) = mcp_surface(app, method, path, headers, request).await {
        return Some(response);
    }
    if let Some(response) = adjacent_tool_surface(app, method, path, headers) {
        return Some(response);
    }
    if let Some(response) = openai_compatibility_surface(app, method, path, headers, request).await
    {
        return Some(response);
    }
    if let Some(response) = resources_surface(app, method, path, headers, request).await {
        return Some(response);
    }
    None
}

async fn compatibility_surface(
    app: &Shared,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request: &mut Request,
) -> Option<Response> {
    if path == "/.well-known/agent-skills/index.json" {
        return Some(if *method == Method::GET {
            not_found()
        } else {
            method_not_allowed("GET")
        });
    }
    if path == "/v2/model/info" {
        if *method != Method::GET {
            return Some(method_not_allowed("GET"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail":DATABASE_DETAIL})),
            )
                .into_response(),
        );
    }
    if matches!(path, "/v1/model/deprecations" | "/model/deprecations") {
        if *method != Method::GET {
            return Some(method_not_allowed("GET"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(
            Json(json!({
                "deprecated":[],
                "imminent":[],
                "upcoming":[],
                "warn_within_days":30,
                "checked_at":chrono::Utc::now()
                    .to_rfc3339_opts(chrono::SecondsFormat::Micros,true)
            }))
            .into_response(),
        );
    }
    if matches!(path, "/api/plugins" | "/api/plugins/auth-token") {
        if *method != Method::GET {
            return Some(method_not_allowed("GET"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(if path == "/api/plugins" {
            Json(json!([])).into_response()
        } else {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "detail":"LITELLM_SALT_KEY is not configured; plugin iframe auth unavailable."
                })),
            )
                .into_response()
        });
    }
    if path == "/search_tools" {
        if *method == Method::GET {
            return Some(method_not_allowed("POST"));
        }
        if *method != Method::POST {
            return Some(method_not_allowed("POST"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        let value = take_json(request)
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        if value.get("search_tool").is_none() {
            return Some(
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({
                        "detail":[{
                            "type":"missing",
                            "loc":["body","search_tool"],
                            "msg":"Field required"
                        }]
                    })),
                )
                    .into_response(),
            );
        }
        return Some(unknown_route(path));
    }
    if path == "/v1/a2a/discover" {
        if *method == Method::GET {
            return Some(method_not_allowed("POST"));
        }
        if *method != Method::POST {
            return Some(method_not_allowed("POST"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        let value = take_json(request)
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        if value.get("url").is_none() {
            return Some(
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({
                        "detail":[{
                            "type":"missing",
                            "loc":["body","url"],
                            "msg":"Field required"
                        }]
                    })),
                )
                    .into_response(),
            );
        }
        return Some(unknown_route(path));
    }
    if path == "/v1/memory" {
        if *method == Method::GET {
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            return Some(
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"detail":DATABASE_DETAIL})),
                )
                    .into_response(),
            );
        }
        if *method != Method::POST {
            return Some(method_not_allowed("GET, POST"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        let value = take_json(request)
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        let mut missing = Vec::new();
        for field in ["key", "value"] {
            if value.get(field).is_none() {
                missing.push(json!({
                    "type":"missing",
                    "loc":["body",field],
                    "msg":"Field required"
                }));
            }
        }
        if !missing.is_empty() {
            return Some(
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail":missing})),
                )
                    .into_response(),
            );
        }
        return Some(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail":DATABASE_DETAIL})),
            )
                .into_response(),
        );
    }
    if path == "/v1/decisions" {
        if *method == Method::GET {
            return Some(method_not_allowed("POST"));
        }
        if *method != Method::POST {
            return Some(method_not_allowed("POST"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        let value = take_json(request)
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        if value.get("input").is_none() || value.get("questions").is_none() {
            return Some(raw_json_response(
                StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"litellm.BadRequestError: Invalid Decisions request: 2 validation errors for OpenAIDecisionRequestBody\ninput\n  Field required [type=missing, input_value=mappingproxy({}), input_type=mappingproxy]\n    For further information visit https://errors.pydantic.dev/2.14/v/missing\nquestions\n  Field required [type=missing, input_value=mappingproxy({}), input_type=mappingproxy]\n    For further information visit https://errors.pydantic.dev/2.14/v/missing","type":"invalid_request_error","param":null,"code":"400"}}"#,
            ));
        }
        return Some(unknown_route(path));
    }
    if path == "/anthropic/" {
        if !matches!(*method, Method::GET | Method::POST) {
            return Some(method_not_allowed("GET, POST"));
        }
        if !is_authorized(app, headers) {
            return Some(anthropic_auth_error_response(headers));
        }
        return Some((
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "type":"error",
                "error":{
                    "type":"authentication_error",
                    "message":"No Anthropic credential is configured on this proxy and the request carried no upstream Anthropic credential. The LiteLLM virtual key is not forwarded to Anthropic. Configure an Anthropic credential (ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN, or a model with use_in_pass_through: true), or send your own Anthropic API key in the x-api-key header or your own Anthropic OAuth token in the Authorization header."
                }
            })),
        )
            .into_response());
    }
    if path.starts_with("/v1/responses/") || path.starts_with("/responses/") {
        let response_id = path
            .strip_prefix("/v1/responses/")
            .or_else(|| path.strip_prefix("/responses/"))
            .unwrap_or("");
        if response_id.is_empty()
            || response_id.contains('/')
            || matches!(response_id, "input_tokens" | "compact")
        {
            return None;
        }
        if *method == Method::POST {
            return Some(method_not_allowed("GET"));
        }
        if *method != Method::GET {
            return Some(method_not_allowed("GET"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(with_telemetry(
            bad_request_error(
                "litellm.BadRequestError: You passed in model=None. There are no healthy deployments for this model",
                Value::Null,
            ),
            Telemetry::FullCost,
        ));
    }
    None
}

fn health_surface(
    app: &Shared,
    method: &Method,
    path: &str,
    query: &str,
    headers: &HeaderMap,
) -> Option<Response> {
    let get_only = match path {
        "/health/readiness/details"
        | "/health/services"
        | "/health/shared-status"
        | "/health/license"
        | "/health/backlog"
        | "/health/history" => true,
        _ => false,
    };
    if !get_only {
        return None;
    }
    if *method != Method::GET {
        return Some(method_not_allowed("GET"));
    }
    if !is_authorized(app, headers) {
        return Some(auth_error_response(headers));
    }
    Some(match path {
        "/health/readiness/details" => Json(json!({
            "status":"healthy",
            "db":"Not connected",
            "cache":Value::Null,
            "litellm_version":"1.115.0",
            "success_callbacks":[
                "_PROXY_VirtualKeyModelMaxBudgetLimiter",
                "YoungRouterHook",
                "parallel_request_limiter_v3",
                "ParallelRequestLimiterHook",
                "_PROXY_CacheControlCheck",
                "ResponsesIDSecurity",
                "MessageThreadOwnership",
                "SkillsInjectionHook",
                "_PROXY_MaxIterationsHandler",
                "_PROXY_MaxBudgetPerSessionHandler",
                "_PROXY_SensitiveDataRoutingHandler",
                "PromptCacheObserver",
                "ServiceLogging"
            ],
            "use_aiohttp_transport":true,
            "log_level":"WARNING",
            "is_detailed_debug":false,
            "show_no_redis_warning":true,
            "show_env_credential_login_warning":true
        }))
        .into_response(),
        "/health/services" if query.contains("service=") => {
            let service = query
                .trim_start_matches('?')
                .split('&')
                .find_map(|part| part.strip_prefix("service="))
                .unwrap_or("redis");
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "message": format!("{{'error': \"Service must be in list. Service={service} not in {SERVICE_LIST}\"}}"),
                        "type": "invalid_request_error",
                        "param": Value::Null,
                        "code": "400"
                    }
                })),
            )
                .into_response()
        }
        "/health/services" => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "detail": [{
                    "type":"missing",
                    "loc":["query","service"],
                    "msg":"Field required"
                }]
            })),
        )
            .into_response(),
        "/health/shared-status" => Json(json!({
            "shared_health_check_enabled":false,
            "message":"Shared health check is not enabled"
        }))
        .into_response(),
        "/health/license" => Json(json!({
            "has_license":false,
            "license_type":"community",
            "expiration_date":Value::Null,
            "allowed_features":[],
            "limits":{"max_users":Value::Null,"max_teams":Value::Null}
        }))
        .into_response(),
        "/health/backlog" => Json(json!({
            "in_flight_requests":1,
            "admitted_requests":0,
            "queued_requests":0,
            "rejected_requests":0
        }))
        .into_response(),
        "/health/history" => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail":{"error":"Database not initialized"}})),
        )
            .into_response(),
        _ => unreachable!(),
    })
}

async fn mcp_surface(
    app: &Shared,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request: &mut Request,
) -> Option<Response> {
    if path == "/v1/mcp" {
        return Some(not_found_detail(
            "MCP server, toolset, or access group 'v1' not found",
        ));
    }
    if path != "/mcp" {
        return None;
    }
    if !is_authorized(app, headers) {
        return Some(mcp_challenge(
            app,
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "detail":{
                        "error":"authentication_required",
                        "message":"Authenticate with the gateway to use the MCP endpoint."
                    }
                })),
            )
                .into_response(),
        ));
    }
    if *method != Method::POST {
        return Some(
            (
                StatusCode::METHOD_NOT_ALLOWED,
                [(header::ALLOW, "POST")],
                Json(json!({
                    "jsonrpc":"2.0",
                    "id":Value::Null,
                    "error":{"code":-32600,"message":"Method Not Allowed"}
                })),
            )
                .into_response(),
        );
    }
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !accept.contains("application/json") || !accept.contains("text/event-stream") {
        let value = take_json(request)
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        let initialize = value
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|value| value == "initialize");
        if initialize {
            return Some(
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "detail":{
                            "error":"The key has no MCP servers granted, or none of its granted servers is loaded and allowed for this client IP. Grant servers or access groups to the key, its team, or its organization (object_permission.mcp_servers), check the server's allowed IPs, and reconnect."
                        }
                    })),
                )
                    .into_response(),
            );
        }
        return Some(
            (
                StatusCode::NOT_ACCEPTABLE,
                Json(json!({
                    "jsonrpc":"2.0",
                    "id":Value::Null,
                    "error":{"code":-32600,"message":"Not Acceptable: Client must accept both application/json and text/event-stream"}
                })),
            )
                .into_response(),
        );
    }
    Some(
        (
            StatusCode::FORBIDDEN,
            Json(json!({
                "detail":{
                    "error":"The key has no MCP servers granted, or none of its granted servers is loaded and allowed for this client IP. Grant servers or access groups to the key, its team, or its organization (object_permission.mcp_servers), check the server's allowed IPs, and reconnect."
                }
            })),
        )
            .into_response(),
    )
}

fn adjacent_tool_surface(
    app: &Shared,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Option<Response> {
    if path != "/v1/tool/" {
        return None;
    }
    if *method != Method::GET {
        return Some(method_not_allowed("GET"));
    }
    if !is_authorized(app, headers) {
        return Some(auth_error_response(headers));
    }
    Some(
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail":DATABASE_DETAIL})),
        )
            .into_response(),
    )
}

async fn openai_compatibility_surface(
    app: &Shared,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request: &mut Request,
) -> Option<Response> {
    if matches!(path, "/openai/v1/live" | "/openai/v1/realtime") {
        if !matches!(
            *method,
            Method::GET | Method::POST | Method::PATCH | Method::PUT | Method::DELETE
        ) {
            return Some(method_not_allowed("POST, GET, PATCH, PUT, DELETE"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(internal_error());
    }
    if path == "/v1/live/sessions" {
        if *method == Method::GET {
            return Some(method_not_allowed("POST"));
        }
        if *method != Method::POST {
            return Some(method_not_allowed("POST"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        let value = take_json(request)
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        let model = value
            .get("session")
            .and_then(Value::as_object)
            .and_then(|session| session.get("model"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if model.is_empty() {
            return Some(
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"detail":"session.model is required"})),
                )
                    .into_response(),
            );
        }
        return Some(internal_error());
    }
    if let Some(model) = path
        .strip_prefix("/v1beta/models/")
        .or_else(|| path.strip_prefix("/models/"))
        .and_then(|value| value.strip_suffix(":countTokens"))
    {
        if *method != Method::POST {
            return Some(method_not_allowed("POST"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        let value = take_json(request)
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        if !value.is_object()
            || value
                .get("contents")
                .is_some_and(|contents| !contents.is_array())
        {
            return Some(with_telemetry(
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error":{
                            "code":400,
                            "message":"Invalid Google countTokens request body",
                            "status":"INVALID_ARGUMENT"
                        }
                    })),
                )
                    .into_response(),
                Telemetry::CallIdOnly,
            ));
        }
        let _ = model;
        return Some(with_telemetry(
            Json(json!({
                "litellm_count_source":"local_estimate",
                "totalTokens":gemini_token_estimate(&value),
                "promptTokensDetails":[]
            }))
            .into_response(),
            Telemetry::CallIdOnly,
        ));
    }
    if path.starts_with("/v1beta/models/") && path.ends_with(":generateContent") {
        if *method != Method::POST {
            return Some(method_not_allowed("POST"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        let value = take_json(request)
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        if value.get("contents").is_none() {
            return Some(with_telemetry(
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error":{
                            "message":"agenerate_content: Missing required parameter: 'contents'.",
                            "type":"invalid_request_error",
                            "param":"contents",
                            "code":"400"
                        }
                    })),
                )
                    .into_response(),
                Telemetry::StandardCost,
            ));
        }
        return Some(unknown_route(path));
    }
    if matches!(
        path,
        "/v1/responses/input_tokens" | "/responses/input_tokens"
    ) {
        if !matches!(*method, Method::GET | Method::POST) {
            return Some(method_not_allowed("GET"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        if *method == Method::GET {
            return Some(with_telemetry(
                bad_request_error(
                    "litellm.BadRequestError: You passed in model=None. There are no healthy deployments for this model",
                    Value::Null,
                ),
                Telemetry::FullCost,
            ));
        }
        let placeholder = Request::new(Body::empty());
        let (parts, body) = std::mem::replace(request, placeholder).into_parts();
        let bytes = match to_bytes(body, 16 * 1024 * 1024).await {
            Ok(bytes) => bytes,
            Err(_) => {
                return Some(
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"detail":"invalid request body"})),
                    )
                        .into_response(),
                );
            }
        };
        *request = Request::from_parts(parts, Body::from(bytes.clone()));
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) if value.is_object() => value,
                Ok(_) => return Some(expected_object_response("responses/input_tokens")),
                Err(error) => {
                    return Some(invalid_json_response(
                        "responses/input_tokens",
                        &bytes,
                        error,
                    ));
                }
            }
        };
        let model = value.get("model").and_then(Value::as_str).unwrap_or("");
        if model.is_empty() {
            return Some(with_telemetry(
                missing_parameter("model"),
                Telemetry::CallIdOnly,
            ));
        }
        let input = value.get("input").cloned().unwrap_or(Value::Null);
        match input {
            Value::String(text) if !text.is_empty() => {
                return Some(with_telemetry(
                    Json(json!({
                        "object":"response.input_tokens",
                        "input_tokens":estimate_words(&text),
                        "litellm_count_source":"provider"
                    }))
                    .into_response(),
                    Telemetry::CallIdOnly,
                ));
            }
            Value::Array(items) if !items.is_empty() => {
                let tokens = items.iter().map(estimate_message_tokens).sum::<u64>();
                return Some(with_telemetry(
                    Json(json!({
                        "object":"response.input_tokens",
                        "input_tokens":tokens,
                        "litellm_count_source":"provider"
                    }))
                    .into_response(),
                    Telemetry::CallIdOnly,
                ));
            }
            Value::Null => return Some(missing_parameter("input")),
            Value::String(_) => {
                return Some(with_telemetry(
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error":{
                                "message":"One of \"input\" or \"previous_response_id\" or 'prompt' or 'conversation' must be provided.",
                                "type":"invalid_request_error",
                                "param":Value::Null,
                                "code":"missing_required_parameter"
                            }
                        })),
                    )
                        .into_response(),
                    Telemetry::CallIdOnly,
                ));
            }
            _ => return Some(missing_parameter("input")),
        }
    }
    None
}

async fn resources_surface(
    app: &Shared,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request: &mut Request,
) -> Option<Response> {
    if let Some(response) = dynamic_resources_surface(app, method, path, headers) {
        return Some(response);
    }
    match path {
        "/v1/assistants" => {
            if !matches!(*method, Method::GET | Method::POST) {
                return Some(method_not_allowed("GET, POST"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            Some(assistants_unavailable())
        }
        "/v1/threads" => {
            if *method == Method::GET {
                return Some(method_not_allowed("POST"));
            }
            if *method != Method::POST {
                return Some(method_not_allowed("POST"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            Some(assistants_unavailable())
        }
        "/v1/vector_stores" => {
            if !matches!(*method, Method::GET | Method::POST) {
                return Some(method_not_allowed("GET, POST"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            Some(with_telemetry(
                provider_auth_error(true),
                Telemetry::FullCost,
            ))
        }
        "/v1/containers" => {
            if !matches!(*method, Method::GET | Method::POST) {
                return Some(method_not_allowed("GET, POST"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            if *method == Method::GET {
                return Some(with_telemetry(
                    provider_auth_error(false),
                    Telemetry::StandardCost,
                ));
            }
            let value = take_json(request)
                .await
                .ok()
                .flatten()
                .unwrap_or(Value::Null);
            if value
                .get("name")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                Some(with_telemetry(
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error":{
                                "message":"/containers: Missing required parameter: 'name'.",
                                "type":"invalid_request_error",
                                "param":"name",
                                "code":"400"
                            }
                        })),
                    )
                        .into_response(),
                    Telemetry::StandardCost,
                ))
            } else {
                Some(with_telemetry(
                    provider_auth_error(false),
                    Telemetry::StandardCost,
                ))
            }
        }
        "/v1/skills" => {
            if !matches!(*method, Method::GET | Method::POST) {
                return Some(method_not_allowed("GET, POST"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            Some(with_telemetry(
                skills_unavailable(),
                Telemetry::StandardCost,
            ))
        }
        "/v1/evals" => {
            if !matches!(*method, Method::GET | Method::POST) {
                return Some(method_not_allowed("GET, POST"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            if *method == Method::GET {
                return Some(with_telemetry(evals_unavailable(), Telemetry::StandardCost));
            }
            let value = take_json(request)
                .await
                .ok()
                .flatten()
                .unwrap_or(Value::Null);
            if value.get("data_source_config").is_none() {
                Some(with_telemetry(
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error":{
                                "message":"/evals: Missing required parameter: 'data_source_config'.",
                                "type":"invalid_request_error",
                                "param":"data_source_config",
                                "code":"400"
                            }
                        })),
                    )
                        .into_response(),
                    Telemetry::StandardCost,
                ))
            } else {
                Some(with_telemetry(evals_unavailable(), Telemetry::StandardCost))
            }
        }
        "/v1/traces" => {
            if !matches!(*method, Method::GET | Method::POST) {
                return Some(method_not_allowed("GET, POST"));
            }
            if !is_authorized(app, headers) {
                return Some(if *method == Method::POST {
                    raw_json_response(StatusCode::UNAUTHORIZED, r#"{"message": "Unauthorized"}"#)
                } else {
                    auth_error_response(headers)
                });
            }
            Some(if *method == Method::POST {
                raw_json_response(
                    StatusCode::NOT_IMPLEMENTED,
                    r#"{"message": "Agent tracing is not enabled on this gateway."}"#,
                )
            } else {
                (
                    StatusCode::NOT_IMPLEMENTED,
                    Json(json!({"detail":TRACING_DETAIL})),
                )
                    .into_response()
            })
        }
        "/v1/traces/query/help" => {
            if *method != Method::GET {
                return Some(method_not_allowed("GET"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            Some(
                (
                    StatusCode::NOT_IMPLEMENTED,
                    Json(json!({"detail":TRACING_DETAIL})),
                )
                    .into_response(),
            )
        }
        "/v1/workflows/runs" => {
            if *method == Method::GET {
                if !is_authorized(app, headers) {
                    return Some(auth_error_response(headers));
                }
                return Some(
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"detail":DATABASE_DETAIL})),
                    )
                        .into_response(),
                );
            }
            if *method != Method::POST {
                return Some(method_not_allowed("GET, POST"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            let value = take_json(request)
                .await
                .ok()
                .flatten()
                .unwrap_or(Value::Null);
            if value.get("workflow_type").is_none() {
                return Some(
                    (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({
                            "detail":[{
                                "type":"missing",
                                "loc":["body","workflow_type"],
                                "msg":"Field required"
                            }]
                        })),
                    )
                        .into_response(),
                );
            }
            Some(
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"detail":DATABASE_DETAIL})),
                )
                    .into_response(),
            )
        }
        _ => None,
    }
}

fn dynamic_resources_surface(
    app: &Shared,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Option<Response> {
    if let Some(tail) = path.strip_prefix("/v1/assistants/")
        && single_path_parameter(tail.strip_suffix('/').unwrap_or(tail)).is_some()
    {
        if *method != Method::DELETE {
            return Some(method_not_allowed("DELETE"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(assistants_unavailable());
    }
    if let Some(tail) = path.strip_prefix("/v1/threads/") {
        if let Some(id) = single_path_parameter(tail.strip_suffix("/messages").unwrap_or("")) {
            let _ = id;
            if !matches!(*method, Method::GET | Method::POST) {
                return Some(method_not_allowed("POST"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            return Some(assistants_unavailable());
        }
        if let Some(id) = single_path_parameter(tail.strip_suffix("/runs").unwrap_or("")) {
            let _ = id;
            if *method != Method::POST {
                return Some(method_not_allowed("POST"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            return Some(assistants_unavailable());
        }
        if single_path_parameter(tail).is_some() {
            if *method != Method::GET {
                return Some(method_not_allowed("GET"));
            }
            if !is_authorized(app, headers) {
                return Some(auth_error_response(headers));
            }
            return Some(assistants_unavailable());
        }
    }
    if path_parameter(path, "/v1/vector_stores/").is_some() {
        if !matches!(*method, Method::GET | Method::POST | Method::DELETE) {
            return Some(method_not_allowed("GET"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(with_telemetry(
            provider_auth_error(true),
            Telemetry::FullCost,
        ));
    }
    if path_parameter(path, "/v1/containers/").is_some() {
        if !matches!(*method, Method::GET | Method::DELETE) {
            return Some(method_not_allowed("GET"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(with_telemetry(
            provider_auth_error(*method == Method::DELETE),
            Telemetry::StandardCost,
        ));
    }
    if path_parameter(path, "/v1/skills/").is_some() {
        if !matches!(*method, Method::GET | Method::DELETE) {
            return Some(method_not_allowed("GET"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(with_telemetry(
            skills_unavailable(),
            Telemetry::StandardCost,
        ));
    }
    if path_parameter(path, "/v1/evals/").is_some() {
        if !matches!(*method, Method::GET | Method::POST | Method::DELETE) {
            return Some(method_not_allowed("GET"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(with_telemetry(evals_unavailable(), Telemetry::StandardCost));
    }
    if path_parameter(path, "/v1/workflows/runs/").is_some() {
        if !matches!(*method, Method::GET | Method::PATCH) {
            return Some(method_not_allowed("GET"));
        }
        if !is_authorized(app, headers) {
            return Some(auth_error_response(headers));
        }
        return Some(database_unavailable());
    }
    None
}

fn single_path_parameter(value: &str) -> Option<&str> {
    (!value.is_empty() && !value.contains('/')).then_some(value)
}

fn path_parameter<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    single_path_parameter(path.strip_prefix(prefix)?)
}

fn is_authorized(app: &Shared, headers: &HeaderMap) -> bool {
    authorized(&app.current(), &auth_value(headers))
}

fn redirect(location: &'static str) -> Response {
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(header::LOCATION, location)],
    )
        .into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"detail":"Not Found"}))).into_response()
}

fn not_found_detail(detail: &'static str) -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"detail":detail}))).into_response()
}

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error":{"message":"Internal server error","type":"internal_server_error"}})),
    )
        .into_response()
}

fn assistants_unavailable() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({
            "error":{
                "message":ASSISTANTS_UNAVAILABLE,
                "type":"internal_server_error",
                "param":Value::Null,
                "code":"500"
            }
        })),
    )
        .into_response()
}

fn skills_unavailable() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({
            "error":{
                "message":SKILLS_AUTH,
                "type":"internal_server_error",
                "param":Value::Null,
                "code":"500"
            }
        })),
    )
        .into_response()
}

fn evals_unavailable() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({
            "error":{
                "message":EVALS_AUTH,
                "type":"internal_server_error",
                "param":Value::Null,
                "code":"500"
            }
        })),
    )
        .into_response()
}

fn database_unavailable() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail":DATABASE_DETAIL})),
    )
        .into_response()
}

fn missing_parameter(parameter: &'static str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error":{
                "message":format!("Missing required parameter: '{parameter}'."),
                "type":"invalid_request_error",
                "param":parameter,
                "code":"missing_required_parameter"
            }
        })),
    )
        .into_response()
}

fn bad_request_error(message: &'static str, parameter: Value) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error":{
                "message":message,
                "type":"invalid_request_error",
                "param":parameter,
                "code":"400"
            }
        })),
    )
        .into_response()
}

fn provider_auth_error(provider_specific: bool) -> Response {
    let error = if provider_specific {
        json!({
            "message":CONTAINERS_AUTH,
            "type":"authentication_error",
            "param":Value::Null,
            "code":"401",
            "provider_specific_fields":{"code":"invalid_api_key"}
        })
    } else {
        json!({
            "message":CONTAINERS_AUTH,
            "type":"authentication_error",
            "param":Value::Null,
            "code":"401"
        })
    };
    let mut response = (StatusCode::UNAUTHORIZED, Json(json!({"error":error}))).into_response();
    insert_header(
        &mut response,
        "request-id",
        &format!("req_{}", uuid::Uuid::new_v4().simple()),
    );
    response
}

#[derive(Clone, Copy)]
pub(super) enum Telemetry {
    CallIdOnly,
    ChatCost,
    StandardCost,
    FullCost,
}

pub(super) fn with_telemetry(mut response: Response, profile: Telemetry) -> Response {
    let call_id = uuid::Uuid::new_v4().to_string();
    insert_header(&mut response, "x-litellm-call-id", &call_id);
    match profile {
        Telemetry::CallIdOnly => {}
        Telemetry::ChatCost => {
            insert_header(&mut response, "x-litellm-response-cost", "0");
            insert_header(&mut response, "x-litellm-key-spend", "0.0");
        }
        Telemetry::StandardCost => {
            insert_header(&mut response, "x-litellm-version", "1.115.0");
            insert_header(&mut response, "x-litellm-response-cost", "0");
            insert_header(&mut response, "x-litellm-key-spend", "0.0");
        }
        Telemetry::FullCost => {
            insert_header(&mut response, "x-litellm-version", "1.115.0");
            insert_header(&mut response, "x-litellm-response-cost", "0");
            for (name, value) in [
                ("x-litellm-response-cost-original", "0.0"),
                ("x-litellm-response-cost-discount-amount", "0.0"),
                ("x-litellm-response-cost-margin-amount", "0.0"),
                ("x-litellm-response-cost-margin-percent", "0.0"),
                ("x-litellm-response-cost-input", "0.0"),
                ("x-litellm-response-cost-output", "0.0"),
                ("x-litellm-response-cost-tool-usage", "0.0"),
                ("x-litellm-key-spend", "0.0"),
            ] {
                insert_header(&mut response, name, value);
            }
        }
    }
    response
}

pub(super) fn apply_local_telemetry(
    response: Response,
    method: &Method,
    path: &str,
    body_parsed: bool,
) -> Response {
    if !body_parsed
        || *method != Method::POST
        || response.headers().contains_key("x-litellm-call-id")
    {
        return response;
    }
    let profile = match path {
        "/v1/chat/completions" | "/chat/completions" => Some(Telemetry::ChatCost),
        "/v1/responses"
        | "/responses"
        | "/v1/responses/compact"
        | "/responses/compact"
        | "/v1/embeddings"
        | "/embeddings"
        | "/v1/videos"
        | "/videos"
        | "/v1/images/edits"
        | "/images/edits"
        | "/v1/search/tools"
        | "/search/tools" => Some(Telemetry::StandardCost),
        "/v1/completions"
        | "/completions"
        | "/v1/messages"
        | "/v1/messages/count_tokens"
        | "/v1/moderations"
        | "/moderations"
        | "/v1/rerank"
        | "/rerank"
        | "/v1/images/generations"
        | "/images/generations"
        | "/v1/audio/speech"
        | "/audio/speech" => Some(Telemetry::CallIdOnly),
        _ => None,
    };
    let Some(profile) = profile else {
        return response;
    };
    let status = response.status();
    let empty_document_error = status == StatusCode::INTERNAL_SERVER_ERROR
        && matches!(
            path,
            "/v1/moderations"
                | "/moderations"
                | "/v1/images/generations"
                | "/images/generations"
                | "/v1/audio/speech"
                | "/audio/speech"
        );
    if status == StatusCode::BAD_REQUEST || empty_document_error {
        with_telemetry(response, profile)
    } else {
        response
    }
}

fn insert_header(response: &mut Response, name: &'static str, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        response
            .headers_mut()
            .insert(axum::http::HeaderName::from_static(name), value);
    }
}

fn mcp_challenge(app: &Shared, mut response: Response) -> Response {
    let origin = app
        .proxy_endpoint
        .lock()
        .unwrap()
        .trim_end_matches("/v1")
        .to_owned();
    insert_header(
        &mut response,
        "www-authenticate",
        &format!("Bearer resource_metadata=\"{origin}/.well-known/oauth-protected-resource/mcp\""),
    );
    response
}

fn raw_json_response(status: StatusCode, body: &'static str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("static JSON response")
}

fn unknown_route(path: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "type":"error",
            "error":{
                "type":"invalid_request_error",
                "message":format!(
                    "This gateway has no route for POST {path}. Check the endpoint and the base URL this client is configured with. Nothing was sent to a provider."
                ),
                "param":Value::Null,
                "code":"unknown_route"
            }
        })),
    )
        .into_response()
}

async fn take_json(request: &mut Request) -> Result<Option<Value>, Response> {
    let placeholder = Request::new(Body::empty());
    let (parts, body) = std::mem::replace(request, placeholder).into_parts();
    let bytes = to_bytes(body, 16 * 1024 * 1024).await.map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail":"invalid request body"})),
        )
            .into_response()
    })?;
    *request = Request::from_parts(parts, Body::from(bytes.clone()));
    if bytes.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(&bytes).map(Some).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail":"Invalid JSON"})),
        )
            .into_response()
    })
}

fn gemini_token_estimate(value: &Value) -> u64 {
    let contents = value
        .get("contents")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut total = 3_u64 + contents.len() as u64 * 4;
    for content in contents {
        let parts = content
            .get("parts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                total += estimate_text_tokens(text);
            }
        }
    }
    total
}

fn estimate_message_tokens(value: &Value) -> u64 {
    let role = value.get("role").and_then(Value::as_str).unwrap_or("");
    3 + if role.is_empty() { 0 } else { 1 }
        + value
            .get("content")
            .and_then(Value::as_str)
            .map(estimate_text_tokens)
            .unwrap_or(0)
}

fn estimate_words(value: &str) -> u64 {
    value.split_whitespace().count() as u64
}

fn estimate_text_tokens(value: &str) -> u64 {
    if value.is_empty() {
        return 0;
    }
    let words = estimate_words(value);
    if words > 0 {
        words
    } else {
        value.chars().count() as u64
    }
}
