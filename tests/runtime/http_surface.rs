use super::Server;
use reqwest::Method;
use serde_json::{Value, json};

fn minimal_config() -> &'static str {
    r#"
general_settings: {master_key: client}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: gpt-6.3-astra
    litellm_params: {model: openai/gpt-6.3-astra}
    model_info: {provider: relay, api_key_name: primary}
"#
}

async fn body(
    response: reqwest::Response,
) -> (reqwest::StatusCode, reqwest::header::HeaderMap, Vec<u8>) {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.bytes().await.unwrap().to_vec();
    (status, headers, bytes)
}

async fn resource_request(
    server: &Server,
    method: Method,
    path: &str,
    authenticated: bool,
) -> reqwest::Response {
    let mut request = server
        .http
        .request(method.clone(), format!("{}{path}", server.base));
    if authenticated {
        request = request.bearer_auth("client");
    }
    if matches!(
        method,
        Method::POST | Method::DELETE | Method::PATCH | Method::PUT
    ) {
        request = request.json(&json!({}));
    }
    request.send().await.unwrap()
}

#[tokio::test]
async fn static_http_surface_cors_methods_and_auth_match_original() {
    let server = Server::start(minimal_config());

    let (status, headers, bytes) = body(
        server
            .http
            .get(format!("{}/", server.base))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(headers["server"], "uvicorn");
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(headers["vary"], "Origin");
    assert_eq!(headers["x-frame-options"], "DENY");
    assert_eq!(headers["content-security-policy"], "frame-ancestors 'none'");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(bytes.len(), 412);
    assert_eq!(bytes, include_bytes!("../../resources/gateway/root.html"));

    let (status, headers, bytes) = body(
        server
            .http
            .get(format!("{}/openapi.json", server.base))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(
        bytes,
        include_bytes!("../../resources/gateway/openapi.json")
    );
    let openapi: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(openapi["openapi"], "3.1.0");
    for route in [
        "/v1/models",
        "/v1/chat/completions",
        "/v1/responses",
        "/v1/messages",
    ] {
        assert!(openapi["paths"].get(route).is_some(), "{route}");
    }

    for (route, expected) in [
        (
            "/routes",
            include_bytes!("../../resources/gateway/routes.json").as_slice(),
        ),
        (
            "/.well-known/litellm-ui-config",
            include_bytes!("../../resources/gateway/litellm-ui-config.json").as_slice(),
        ),
        (
            "/public/endpoints",
            include_bytes!("../../resources/gateway/public-endpoints.json").as_slice(),
        ),
    ] {
        let (status, headers, bytes) = body(
            server
                .http
                .get(format!("{}{route}", server.base))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200, "{route}");
        assert_eq!(headers["content-type"], "application/json", "{route}");
        assert_eq!(bytes, expected, "{route}");

        let (status, headers, bytes) = body(
            server
                .http
                .head(format!("{}{route}", server.base))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 405, "{route}");
        assert_eq!(headers["allow"], "GET", "{route}");
        assert!(bytes.is_empty(), "{route}");
    }

    let (status, headers, bytes) = body(
        server
            .http
            .get(format!("{}/v1/models", server.base))
            .header("origin", "http://localhost:3000")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(headers["server"], "uvicorn");
    assert_eq!(headers["access-control-allow-origin"], "*");
    assert_eq!(headers["vary"], "Origin");
    assert_eq!(
        headers["access-control-expose-headers"],
        "x-litellm-semantic-filter, x-litellm-semantic-filter-tools, x-litellm-adaptive-router-model, x-litellm-applied-guardrails, x-litellm-guardrail-scan-id, x-litellm-guardrail-scan-metadata, x-litellm-cache-key, x-litellm-cache-scope"
    );
    assert_eq!(headers["x-frame-options"], "DENY");
    assert_eq!(headers["content-security-policy"], "frame-ancestors 'none'");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    let models: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(models["object"], "list");

    let (status, headers, bytes) = body(
        server
            .http
            .head(format!("{}/v1/models", server.base))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/json");
    assert!(bytes.is_empty());

    let (status, headers, bytes) = body(
        server
            .http
            .request(
                reqwest::Method::OPTIONS,
                format!("{}/v1/chat/completions", server.base),
            )
            .header("origin", "http://localhost:3000")
            .header("access-control-request-method", "POST")
            .header(
                "access-control-request-headers",
                "authorization,content-type,x-test",
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"OK");
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(
        headers["access-control-allow-methods"],
        "DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, QUERY"
    );
    assert_eq!(headers["access-control-allow-origin"], "*");
    assert_eq!(headers["access-control-max-age"], "600");
    assert_eq!(
        headers["access-control-allow-headers"],
        "authorization,content-type,x-test"
    );
    assert_eq!(
        headers["vary"],
        "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network"
    );

    let (status, headers, bytes) = body(
        server
            .http
            .get(format!("{}/v1/chat/completions", server.base))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 405);
    assert_eq!(headers["allow"], "POST");
    assert_eq!(bytes, br#"{"detail":"Method Not Allowed"}"#);

    for route in [
        "/health",
        "/health/latest",
        "/model/info",
        "/v1/model/info",
        "/model_group/info",
        "/v1/models/foo",
    ] {
        let (status, headers, bytes) = body(
            server
                .http
                .get(format!("{}{route}", server.base))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 401, "{route}");
        assert_eq!(headers["content-type"], "application/json", "{route}");
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            payload,
            json!({"error":{
                "message":"Authentication Error, No api key passed in.",
                "type":"auth_error",
                "param":null,
                "code":"401"
            }}),
            "{route}"
        );
    }

    for route in ["/v1/images/variations", "/v1/audio/translations"] {
        for method in [reqwest::Method::GET, reqwest::Method::POST] {
            let (status, headers, bytes) = body(
                server
                    .http
                    .request(method.clone(), format!("{}{route}", server.base))
                    .bearer_auth("client")
                    .send()
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, 404, "{method} {route}");
            assert_eq!(headers["content-type"], "application/json; charset=utf-8");
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(payload["error"]["code"], "unknown_route");
            assert_eq!(payload["error"]["type"], "invalid_request_error");
        }
    }

    let (status, headers, bytes) = body(
        server
            .http
            .post(format!("{}/v1/alpha/search", server.base))
            .json(&json!({}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"error":{"message":"Authentication Error","code":401}})
    );

    let (status, headers, bytes) = body(
        server
            .http
            .post(format!("{}/api/event_logging/batch", server.base))
            .body("not-json")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(bytes, br#"{"status":"ok"}"#);

    let (status, headers, bytes) = body(
        server
            .http
            .get(format!("{}/api/event_logging/batch", server.base))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 405);
    assert_eq!(headers["allow"], "POST");
    assert_eq!(bytes, br#"{"detail":"Method Not Allowed"}"#);

    let (status, headers, bytes) = body(
        server
            .http
            .head(format!("{}/health/liveness", server.base))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 405);
    assert_eq!(headers["allow"], "GET");
    assert!(bytes.is_empty());

    let (status, headers, bytes) = body(
        server
            .http
            .request(
                reqwest::Method::OPTIONS,
                format!("{}/health/liveness", server.base),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert!(bytes.is_empty());
    assert_eq!(headers["allow"], "GET, OPTIONS");
    assert_eq!(headers["access-control-allow-methods"], "GET, OPTIONS");
    assert_eq!(headers["access-control-allow-headers"], "*");
}

#[tokio::test]
async fn public_listing_is_limited_to_loopback_host_and_never_upgrades_credentials() {
    let server = Server::start(minimal_config());

    for path in ["/v1/models", "/models", "/codex/models", "/v1/models/"] {
        let local = server
            .http
            .get(format!("{}{path}", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(local.status(), 200, "local listing {path}");

        let foreign_host = server
            .http
            .get(format!("{}{path}", server.base))
            .header(reqwest::header::HOST, "attacker.example")
            .send()
            .await
            .unwrap();
        assert_eq!(foreign_host.status(), 401, "foreign Host {path}");

        let head = server
            .http
            .head(format!("{}{path}", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(head.status(), 200, "local HEAD listing {path}");
        assert!(head.bytes().await.unwrap().is_empty(), "HEAD body {path}");
    }

    let empty_host = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header(reqwest::header::HOST, "")
        .send()
        .await
        .unwrap();
    assert_eq!(empty_host.status(), 401, "an empty Host is never local");

    for (header, value) in [
        (reqwest::header::AUTHORIZATION, "Bearer wrong"),
        (
            reqwest::header::HeaderName::from_static("x-api-key"),
            "wrong",
        ),
    ] {
        let response = server
            .http
            .get(format!("{}/v1/models", server.base))
            .header(header, value)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            401,
            "provided credentials stay authoritative"
        );
    }

    for method in [
        reqwest::Method::POST,
        reqwest::Method::PUT,
        reqwest::Method::DELETE,
    ] {
        let response = server
            .http
            .request(method.clone(), format!("{}/v1/models", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 405, "listing write {method}");
    }
}

#[tokio::test]
async fn malformed_json_is_classified_before_authentication_and_matches_original() {
    let server = Server::start(minimal_config());

    for (route, body_text, expected) in [
        (
            "/v1/chat/completions",
            "not-json",
            json!({"error":{
                "message":"Invalid JSON payload: invalid literal, expected 'null': line 1 column 1 (char 0)",
                "type":"invalid_request_error",
                "param":"request_body",
                "code":"400"
            }}),
        ),
        (
            "/v1/messages",
            "null",
            json!({"type":"error","error":{
                "type":"invalid_request_error",
                "message":"Invalid JSON payload: expected an object"
            }}),
        ),
        (
            "/v1/responses",
            "[",
            json!({"error":{
                "message":"Invalid JSON payload: unexpected end of data: line 1 column 2 (char 1)",
                "type":"invalid_request_error",
                "param":"request_body",
                "code":"400"
            }}),
        ),
    ] {
        let (status, headers, bytes) = body(
            server
                .http
                .post(format!("{}{route}", server.base))
                .header("content-type", "application/json")
                .body(body_text)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 400, "{route} {body_text}");
        assert_eq!(headers["content-type"], "application/json", "{route}");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            expected,
            "{route} {body_text}"
        );
    }

    for body_text in ["{", "null", "not-json"] {
        let (status, _, _) = body(
            server
                .http
                .post(format!("{}/v1/alpha/search", server.base))
                .header("content-type", "application/json")
                .body(body_text)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 401, "alpha/search {body_text}");
    }

    for body_text in ["", "{}"] {
        let (status, _, _) = body(
            server
                .http
                .post(format!("{}/v1/chat/completions", server.base))
                .header("content-type", "application/json")
                .body(body_text)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 401, "chat/completions {body_text:?}");
    }

    for (body_text, message) in [
        (
            "{\"a\":1,}",
            "Invalid JSON payload: trailing comma is not allowed: line 1 column 7 (char 6)",
        ),
        (
            "{\"a\" 1}",
            "Invalid JSON payload: unexpected character, expected ':' after key: line 1 column 6 (char 5)",
        ),
        (
            "{\"a\":\"\\q\"}",
            "Invalid JSON payload: invalid escaped sequence in string: line 1 column 7 (char 6)",
        ),
        (
            "01",
            "Invalid JSON payload: number with leading zero is not allowed: line 1 column 1 (char 0)",
        ),
    ] {
        let (status, _, bytes) = body(
            server
                .http
                .post(format!("{}/v1/chat/completions", server.base))
                .bearer_auth("client")
                .header("content-type", "application/json")
                .body(body_text)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 400, "{body_text}");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["message"],
            message,
            "{body_text}"
        );
    }
}

#[tokio::test]
async fn empty_json_and_optional_media_payloads_match_original() {
    let server = Server::start(minimal_config());
    let zero_length = json!({"error":{
        "message":"Input is a zero-length, empty document: line 1 column 1 (char 0)",
        "type":"internal_server_error",
        "param":Value::Null,
        "code":"500"
    }});
    for route in [
        "/v1/moderations",
        "/v1/images/generations",
        "/v1/audio/speech",
    ] {
        let (status, _, bytes) = body(
            server
                .http
                .post(format!("{}{route}", server.base))
                .bearer_auth("client")
                .header("content-type", "application/json")
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 500, "{route}");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            zero_length
        );
    }

    for route in [
        "/v1/search",
        "/v1/search/tools",
        "/search/tools",
        "/v1/batches",
        "/batches",
    ] {
        let (status, _, bytes) = body(
            server
                .http
                .post(format!("{}{route}", server.base))
                .bearer_auth("client")
                .header("content-type", "application/json")
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 500, "{route}");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"error":{"message":"Internal server error","type":"internal_server_error"}}),
            "{route}"
        );
    }

    for route in ["/v1/images/edits", "/v1/videos", "/videos"] {
        let (status, _, _) = body(
            server
                .http
                .post(format!("{}{route}", server.base))
                .header("content-type", "application/json")
                .body("null")
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 401, "{route}");
    }

    let (status, _, bytes) = body(
        server
            .http
            .post(format!("{}/v1/images/edits", server.base))
            .bearer_auth("client")
            .header("content-type", "application/json")
            .body("null")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["message"],
        "/images/edits: Invalid model name passed in model=None. Call `/v1/models` to view available models for your key."
    );

    let (status, _, bytes) = body(
        server
            .http
            .post(format!("{}/v1/videos", server.base))
            .bearer_auth("client")
            .header("content-type", "application/json")
            .body("null")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"error":{
            "message":"/videos: Missing required parameter: 'prompt'.",
            "type":"invalid_request_error",
            "param":"prompt",
            "code":"400"
        }})
    );

    for (body_text, status) in [
        ("{", 400),
        ("null", 400),
        ("[]", 400),
        ("", 422),
        ("{}", 422),
    ] {
        let (actual, _, _) = body(
            server
                .http
                .post(format!("{}/v1/audio/transcriptions", server.base))
                .bearer_auth("client")
                .header("content-type", "application/json")
                .body(body_text)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(actual, status, "audio/transcriptions {body_text:?}");
    }
}

#[tokio::test]
async fn local_validation_bare_aliases_and_search_routes_match_original() {
    let server = Server::start(minimal_config());

    for (route, field) in [
        ("/v1/chat/completions", "messages"),
        ("/chat/completions", "messages"),
        ("/responses", "input"),
        ("/responses/compact", "input"),
        ("/completions", "prompt"),
        ("/embeddings", "input"),
        ("/moderations", "input"),
        ("/rerank", "query"),
        ("/images/generations", "prompt"),
        ("/videos", "prompt"),
        ("/audio/speech", "input"),
    ] {
        let (status, headers, bytes) = body(
            server
                .http
                .post(format!("{}{route}", server.base))
                .bearer_auth("client")
                .header("content-type", "application/json")
                .body("{}")
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 400, "{route}");
        assert_eq!(headers["server"], "uvicorn", "{route}");
        assert_eq!(headers["content-type"], "application/json", "{route}");
        let route_label = if route == "/images/generations" {
            "/image/generations"
        } else if route == "/chat/completions" {
            "/chat/completions"
        } else {
            route.strip_prefix("/v1").unwrap_or(route)
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"error":{
                "message":format!("{route_label}: Missing required parameter: '{field}'."),
                "type":"invalid_request_error",
                "param":field,
                "code":"400"
            }}),
            "{route}"
        );
    }

    for (route, message) in [
        (
            "/v1/messages",
            "anthropic_messages: Missing required parameter: 'messages'.",
        ),
        ("/v1/messages/count_tokens", "model parameter is required"),
    ] {
        let (status, headers, bytes) = body(
            server
                .http
                .post(format!("{}{route}", server.base))
                .bearer_auth("client")
                .header("content-type", "application/json")
                .body("{}")
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 400, "{route}");
        assert_eq!(headers["content-type"], "application/json", "{route}");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"type":"error","error":{
                "type":"invalid_request_error",
                "message":message
            }}),
            "{route}"
        );
    }

    for (route, expected) in [
        (
            "/v1/chat/completions",
            json!({"error":{
                "message":"Invalid JSON payload: unexpected end of data: line 1 column 2 (char 1)",
                "type":"invalid_request_error",
                "param":"request_body",
                "code":"400"
            }}),
        ),
        (
            "/v1/messages",
            json!({"type":"error","error":{
                "type":"invalid_request_error",
                "message":"Invalid JSON payload: unexpected end of data: line 1 column 2 (char 1)"
            }}),
        ),
        (
            "/responses",
            json!({"error":{
                "message":"Invalid JSON payload: expected an object",
                "type":"invalid_request_error",
                "param":"request_body",
                "code":"400"
            }}),
        ),
    ] {
        let malformed = route == "/v1/chat/completions" || route == "/v1/messages";
        let (status, headers, bytes) = body(
            server
                .http
                .post(format!("{}{route}", server.base))
                .bearer_auth("client")
                .header("content-type", "application/json")
                .body(if malformed { "{" } else { "null" })
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 400, "{route}");
        assert_eq!(headers["content-type"], "application/json", "{route}");
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
    }

    for route in [
        "/v1/search",
        "/search",
        "/v1/search/tools",
        "/search/tools",
        "/chat/completions",
        "/responses",
        "/completions",
        "/embeddings",
        "/images/generations",
        "/audio/speech",
    ] {
        let (status, headers, bytes) = body(
            server
                .http
                .post(format!("{}{route}", server.base))
                .header("content-type", "application/json")
                .body("{}")
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 401, "{route}");
        assert_eq!(headers["content-type"], "application/json", "{route}");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["type"],
            "auth_error",
            "{route}"
        );
    }

    let (status, headers, bytes) = body(
        server
            .http
            .get(format!("{}/search/tools", server.base))
            .bearer_auth("client")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"object":"list","data":[]})
    );

    let (status, _, bytes) = body(
        server
            .http
            .post(format!("{}/v1/search/tools", server.base))
            .bearer_auth("client")
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"error":{
            "message":"/search: Missing required parameter: 'query'.",
            "type":"invalid_request_error",
            "param":"query",
            "code":"400"
        }})
    );

    let unknown_standard = [
        (
            "/chat/completions",
            json!({"model":"no-such","messages":[{"role":"user","content":"hi"}]}),
            "/chat/completions",
        ),
        (
            "/responses",
            json!({"model":"no-such","input":"hi"}),
            "/responses",
        ),
        (
            "/responses/compact",
            json!({"model":"no-such","input":"hi"}),
            "/responses/compact",
        ),
        (
            "/embeddings",
            json!({"model":"no-such","input":"hi"}),
            "/embeddings",
        ),
        (
            "/images/edits",
            json!({"model":"no-such","prompt":"hi"}),
            "/images/edits",
        ),
        (
            "/videos",
            json!({"model":"no-such","prompt":"hi"}),
            "/videos",
        ),
    ];
    for (route, payload, label) in unknown_standard {
        let message = format!(
            "{label}: Invalid model name passed in model=no-such. Call `/v1/models` to view available models for your key."
        );
        let response = body(
            server
                .http
                .post(format!("{}{route}", server.base))
                .bearer_auth("client")
                .json(&payload)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(response.0, 400, "{route}");
        assert_eq!(
            serde_json::from_slice::<Value>(&response.2).unwrap(),
            json!({"error":{
                "message":message,
                "type":"invalid_request_error",
                "param":null,
                "code":"400",
                "provider_specific_fields":{"error":message}
            }}),
            "{route}"
        );
    }

    let response = body(
        server
            .http
            .post(format!("{}/v1/messages", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model":"no-such",
                "messages":[{"role":"user","content":"hi"}],
                "max_tokens":10
            }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(response.0, 400);
    let message = "anthropic_messages: Invalid model name passed in model=no-such. Call `/v1/models` to view available models for your key.";
    assert_eq!(
        serde_json::from_slice::<Value>(&response.2).unwrap(),
        json!({"type":"error","error":{
            "type":"invalid_request_error",
            "message":message,
            "provider_specific_fields":{"error":message}
        }})
    );

    for (route, payload, label) in [
        (
            "/completions",
            json!({"model":"no-such","prompt":"hi"}),
            "/completions",
        ),
        (
            "/rerank",
            json!({"model":"no-such","query":"hi","documents":["a"]}),
            "/rerank",
        ),
        (
            "/images/generations",
            json!({"model":"no-such","prompt":"hi"}),
            "/image/generations",
        ),
    ] {
        let response = body(
            server
                .http
                .post(format!("{}{route}", server.base))
                .bearer_auth("client")
                .json(&payload)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(response.0, 400, "{route}");
        assert_eq!(
            serde_json::from_slice::<Value>(&response.2).unwrap(),
            json!({"error":{
                "message":format!("400: {{'error': '{label}: Invalid model name passed in model=no-such. Call `/v1/models` to view available models for your key.'}}"),
                "type":"invalid_request_error",
                "param":null,
                "code":"400"
            }}),
            "{route}"
        );
    }

    let response = body(
        server
            .http
            .post(format!("{}/audio/speech", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"no-such","input":"hi"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(response.0, 400);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.2).unwrap(),
        json!({"detail":{"error":"/audio/speech: Invalid model name passed in model=no-such. Call `/v1/models` to view available models for your key."}})
    );

    let response = body(
        server
            .http
            .post(format!("{}/v1/messages/count_tokens", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model":"no-such",
                "messages":[{"role":"user","content":"hi"}]
            }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(response.0, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.2).unwrap(),
        json!({"input_tokens":8,"litellm_count_source":"local_estimate"})
    );
}

#[tokio::test]
async fn local_error_telemetry_matches_original() {
    let server = Server::start(minimal_config());
    let post = |path: &str, body: &str| {
        server
            .http
            .post(format!("{}{path}", server.base))
            .bearer_auth("client")
            .header("content-type", "application/json")
            .body(body.to_owned())
    };
    let assert_profile = |headers: &reqwest::header::HeaderMap, profile: &str, route: &str| {
        let call_id = headers
            .get("x-litellm-call-id")
            .unwrap_or_else(|| panic!("{route}: missing call id"))
            .to_str()
            .unwrap();
        assert_eq!(call_id.len(), 36, "{route}");
        let version = headers.get("x-litellm-version");
        let cost = headers.get("x-litellm-response-cost");
        let spend = headers.get("x-litellm-key-spend");
        match profile {
            "call" => {
                assert!(version.is_none(), "{route}");
                assert!(cost.is_none(), "{route}");
                assert!(spend.is_none(), "{route}");
            }
            "chat" => {
                assert!(version.is_none(), "{route}");
                assert_eq!(cost.unwrap(), "0", "{route}");
                assert_eq!(spend.unwrap(), "0.0", "{route}");
            }
            "standard" => {
                assert_eq!(version.unwrap(), "1.115.0", "{route}");
                assert_eq!(cost.unwrap(), "0", "{route}");
                assert_eq!(spend.unwrap(), "0.0", "{route}");
                assert!(
                    headers.get("x-litellm-response-cost-original").is_none(),
                    "{route}"
                );
            }
            _ => panic!("unknown profile"),
        }
    };

    for route in ["/v1/chat/completions", "/chat/completions"] {
        let (status, headers, _) = body(post(route, "{}").send().await.unwrap()).await;
        assert_eq!(status, 400, "{route}");
        assert_profile(&headers, "chat", route);
    }
    for route in [
        "/v1/completions",
        "/completions",
        "/v1/messages",
        "/v1/messages/count_tokens",
        "/v1/moderations",
        "/moderations",
        "/v1/rerank",
        "/rerank",
        "/v1/images/generations",
        "/images/generations",
        "/v1/audio/speech",
        "/audio/speech",
    ] {
        let (status, headers, _) = body(post(route, "{}").send().await.unwrap()).await;
        assert_eq!(status, 400, "{route}");
        assert_profile(&headers, "call", route);
    }
    for route in [
        "/v1/responses",
        "/responses",
        "/v1/responses/compact",
        "/responses/compact",
        "/v1/embeddings",
        "/embeddings",
        "/v1/videos",
        "/videos",
        "/v1/images/edits",
        "/images/edits",
        "/v1/search/tools",
        "/search/tools",
    ] {
        let (status, headers, _) = body(post(route, "{}").send().await.unwrap()).await;
        assert_eq!(status, 400, "{route}");
        assert_profile(&headers, "standard", route);
    }

    for route in [
        "/v1/moderations",
        "/moderations",
        "/v1/images/generations",
        "/images/generations",
        "/v1/audio/speech",
        "/audio/speech",
    ] {
        let (status, headers, _) = body(post(route, "").send().await.unwrap()).await;
        assert_eq!(status, 500, "{route}");
        assert_profile(&headers, "call", route);
    }

    for (route, body_text) in [
        ("/v1/chat/completions", "not-json"),
        ("/v1/chat/completions", "null"),
        ("/v1/responses", "[]"),
        ("/v1/search", "{}"),
        ("/v1/alpha/search", "{}"),
        ("/messages", "{}"),
    ] {
        let (status, headers, _) = body(post(route, body_text).send().await.unwrap()).await;
        assert_eq!(status, 400, "{route} {body_text}");
        assert!(headers.get("x-litellm-call-id").is_none(), "{route}");
    }

    let (status, headers, _) = body(
        server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 401);
    assert!(headers.get("x-litellm-call-id").is_none());

    let (status, headers, _) =
        body(post("/responses/input_tokens", "{}").send().await.unwrap()).await;
    assert_eq!(status, 400);
    assert_profile(&headers, "call", "/responses/input_tokens");
    for (route, body_text) in [
        ("/v1/responses/input_tokens", "not-json"),
        ("/v1/responses/input_tokens", "null"),
        ("/responses/input_tokens", "not-json"),
        ("/responses/input_tokens", "null"),
    ] {
        let (status, headers, _) = body(post(route, body_text).send().await.unwrap()).await;
        assert_eq!(status, 400, "{route} {body_text}");
        assert!(headers.get("x-litellm-call-id").is_none(), "{route}");
    }
}

#[tokio::test]
async fn model_listing_uses_runtime_context_registry_and_cost_map_modes() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: grok-4.7
    litellm_params: {model: openai/grok-4.7}
    model_info: {provider: relay, api_key_name: primary, description: "Prefer the fast deployment"}
  - model_name: grok-4.7
    litellm_params: {model: openai/grok-4.7-high}
    model_info: {provider: relay, api_key_name: primary, description: "Prefer the resilient deployment"}
  - model_name: gemini-nano-banana-3
    litellm_params: {model: openai/gemini-nano-banana-3}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: grok-imagine-video-1.5
    litellm_params: {model: openai/grok-imagine-video-1.5}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: seedance-2.6(1080p)
    litellm_params: {model: openai/C11-seedance2.6-1080p}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: gpt-image-2.6-sunburst
    litellm_params: {model: openai/gpt-image-2.6-sunburst}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: manual-chat
    litellm_params: {model: openai/gpt-image-2.6-sunburst}
    model_info: {provider: relay, api_key_name: primary, mode: chat}
"#;
    let server = Server::start(raw);
    std::fs::write(
        server.dir.path().join("model-contexts.json"),
        json!({
            "records": {
                "xai/grok-4.7": {
                    "context_window": 500000,
                    "max_context_window": 500000,
                    "effective_context_window_percent": 95,
                    "priority": 40,
                    "reasoning": true,
                    "supports_vision": true
                },
                "openrouter/google/gemini-nano-banana-3": {
                    "context_window": 131072,
                    "max_context_window": 131072,
                    "effective_context_window_percent": 95,
                    "priority": 40
                },
                "xai/grok-imagine-video-1.5": {
                    "context_window": 1024,
                    "max_context_window": 1024,
                    "effective_context_window_percent": 95,
                    "priority": 20,
                    "generates_video": true
                }
            },
            "image_generators": {"gpt-image-2.6-sunburst": true},
            "stated_windows": {},
            "stated_reasoning": {}
        })
        .to_string(),
    )
    .unwrap();

    let models: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = models["data"].as_array().unwrap();
    let row = |name: &str| {
        rows.iter()
            .find(|row| row["id"] == name)
            .unwrap_or_else(|| panic!("missing {name}: {models}"))
    };

    let chat = row("grok-4.7");
    assert_eq!(chat["context_window"], 500000);
    assert_eq!(chat["max_context_window"], 500000);
    assert_eq!(chat["effective_context_window_percent"], 95);
    assert!(chat.get("mode").is_none());
    assert_eq!(chat["input_modalities"], json!(["text", "image"]));
    assert_eq!(chat["supports_vision"], true);
    assert_eq!(
        chat["supported_efforts"],
        json!(["off", "minimal", "low", "medium", "high"])
    );
    assert_eq!(chat["default_reasoning_level"], "medium");
    assert_eq!(
        chat["description"],
        "Prefer the fast deployment\nPrefer the resilient deployment"
    );
    let anthropic = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let anthropic_chat = anthropic["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "grok-4.7")
        .unwrap();
    assert!(anthropic_chat.get("description").is_none());
    assert!(anthropic_chat.get("remark").is_none());
    assert!(chat.get("remark").is_none());

    let image = row("gemini-nano-banana-3");
    assert_eq!(image["context_window"], 131072);
    assert_eq!(image["conversation"], false);
    assert_eq!(image["mode"], "image_generation");

    let video = row("grok-imagine-video-1.5");
    assert_eq!(video["context_window"], 1024);
    assert_eq!(video["conversation"], false);
    assert!(video.get("mode").is_none());

    let unknown_video = row("seedance-2.6(1080p)");
    assert_eq!(unknown_video["context_window"], 500000);
    assert_eq!(unknown_video["conversation"], false);
    assert!(unknown_video.get("mode").is_none());

    let generated = row("gpt-image-2.6-sunburst");
    assert_eq!(generated["mode"], "image_generation");
    assert_eq!(generated["conversation"], false);
    assert!(generated.get("context_window").is_none());

    let manual_chat = row("manual-chat");
    assert_eq!(manual_chat["mode"], "chat");
    assert_ne!(manual_chat["conversation"], false);
}

#[tokio::test]
async fn codex_listing_methods_and_resource_fallbacks_match_original() {
    let server = Server::start(
        r#"
general_settings: {master_key: client}
model_list:
  - model_name: First
    litellm_params: {model: openai/demo, api_key: first, api_base: http://127.0.0.1:9/a}
  - model_name: Second
    litellm_params: {model: openai/demo, api_key: second, api_base: http://127.0.0.1:9/b}
"#,
    );

    let response = server
        .http
        .get(format!("{}/codex/models", server.base))
        .bearer_auth("wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(response.headers()["server"], "uvicorn");
    assert_eq!(
        response.headers()["content-type"],
        "application/json; charset=utf-8"
    );
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(response.headers().get("vary").is_none());
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({
            "protocol_version":1,
            "request_id":"invalid",
            "ok":false,
            "error":{
                "code":"unauthorized",
                "message":"Core IPC authentication failed",
                "retryable":false
            }
        })
    );

    let post = server
        .http
        .post(format!("{}/codex/models", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), 404);
    assert_eq!(
        post.headers()["content-type"],
        "application/json; charset=utf-8"
    );
    assert_eq!(post.headers()["cache-control"], "no-store");
    assert_eq!(
        post.json::<Value>().await.unwrap(),
        json!({
            "protocol_version":1,
            "request_id":"invalid",
            "ok":false,
            "error":{
                "code":"not_found",
                "message":"Core IPC route is unavailable",
                "retryable":false
            }
        })
    );

    let head = server
        .http
        .head(format!("{}/codex/models", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["server"], "uvicorn");
    assert_eq!(
        head.headers()["content-type"],
        "application/json; charset=utf-8"
    );
    assert_eq!(head.headers()["cache-control"], "no-store");
    assert!(head.bytes().await.unwrap().is_empty());

    let options = server
        .http
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/codex/models", server.base),
        )
        .header("origin", "https://example.test")
        .header("access-control-request-method", "GET")
        .send()
        .await
        .unwrap();
    assert_eq!(options.status(), 501);
    assert_eq!(options.headers()["content-type"], "text/html;charset=utf-8");
    assert!(
        options
            .text()
            .await
            .unwrap()
            .contains("Message: Unsupported method ('OPTIONS').")
    );

    let files = server
        .http
        .get(format!("{}/v1/files", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(files.status(), 404);
    assert_eq!(files.headers()["server"], "uvicorn");
    assert_eq!(files.headers()["vary"], "Origin");
    assert_eq!(files.headers()["x-frame-options"], "DENY");
    assert_eq!(
        files.json::<Value>().await.unwrap(),
        json!({"error":{"message":"Error code: 404","type":"invalid_request_error","param":Value::Null,"code":"404"}})
    );

    let content = server
        .http
        .get(format!("{}/v1/files/abc/content", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(content.status(), 404);
    assert_eq!(
        content.json::<Value>().await.unwrap(),
        json!({"error":{"message":"Error code: 404","type":"invalid_request_error","param":Value::Null,"code":"404"}})
    );

    let delete = server
        .http
        .delete(format!("{}/v1/files/abc", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 404);
    assert_eq!(
        delete.json::<Value>().await.unwrap(),
        json!({"error":{"message":"Error code: 404 - Files API is not enabled","type":"not_found_error","param":Value::Null,"code":"404"}})
    );

    let delete_content = server
        .http
        .delete(format!("{}/v1/files/abc/content", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(delete_content.status(), 404);
    assert_eq!(
        delete_content.json::<Value>().await.unwrap(),
        json!({"error":{"message":"Error code: 404","type":"invalid_request_error","param":Value::Null,"code":"404"}})
    );

    let upload = server
        .http
        .post(format!("{}/v1/files", server.base))
        .bearer_auth("client")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(upload.status(), 422);
    assert_eq!(
        upload.json::<Value>().await.unwrap(),
        json!({"detail":[{"type":"missing","loc":["body","purpose"],"msg":"Field required"}]})
    );

    let batches = server
        .http
        .get(format!("{}/v1/batches", server.base))
        .bearer_auth("client")
        .header("origin", "https://example.test")
        .send()
        .await
        .unwrap();
    assert_eq!(batches.status(), 500);
    assert_eq!(batches.headers()["server"], "uvicorn");
    assert!(batches.headers().get("vary").is_none());
    assert!(batches.headers().get("x-frame-options").is_none());
    assert_eq!(
        batches.json::<Value>().await.unwrap(),
        json!({"error":{"message":"Internal server error","type":"internal_server_error"}})
    );

    let limit = server
        .http
        .get(format!("{}/v1/files?limit=0", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(limit.status(), 400);
    assert_eq!(
        limit.json::<Value>().await.unwrap(),
        json!({"error":{
            "message":"Invalid 'limit': integer below minimum value. Expected a value >= 1, but got 0 instead.",
            "type":"invalid_request_error",
            "param":"limit",
            "code":"400"
        }})
    );
}

#[tokio::test]
async fn messages_accept_deployment_and_router_max_tokens_defaults() {
    use axum::{Json, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(|Json(_): Json<Value>| async move {
        Json(json!({
            "id":"msg_ok",
            "type":"message",
            "role":"assistant",
            "content":[{"type":"text","text":"ok"}],
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1}
        }))
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    for defaults in [
        format!(
            "- model_name: Demo\n  litellm_params: {{model: anthropic/actual, api_base: http://{address}, api_key: upstream, max_tokens: 64}}\n  model_info: {{upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
        ),
        format!(
            "- model_name: Demo\n  litellm_params: {{model: anthropic/actual, api_base: http://{address}, api_key: upstream}}\n  model_info: {{upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
        ),
    ] {
        let raw = if defaults.contains("max_tokens") {
            format!("general_settings: {{master_key: client}}\nmodel_list:\n{defaults}")
        } else {
            format!(
                "general_settings: {{master_key: client}}\nrouter_settings:\n  default_litellm_params: {{max_tokens: 64}}\nmodel_list:\n{defaults}"
            )
        };
        let server = Server::start(&raw);
        let response = server
            .http
            .post(format!("{}/v1/messages", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model":"Demo",
                "messages":[{"role":"user","content":"hi"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.json::<Value>().await.unwrap()["content"][0]["text"],
            "ok"
        );
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: anthropic/actual, api_base: http://{address}, api_key: upstream}}\n   model_info: {{upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    ));
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Demo","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["message"],
        "anthropic_messages: Missing required parameter: 'max_tokens'."
    );
    task.abort();
}

#[tokio::test]
async fn transcription_requires_file_and_reports_missing_model_like_original() {
    let server = Server::start("general_settings: {master_key: client}\nmodel_list: []\n");
    let empty = server
        .http
        .post(format!("{}/v1/audio/transcriptions", server.base))
        .bearer_auth("client")
        .multipart(reqwest::multipart::Form::new().text("model", "Audio"))
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), 422);
    assert_eq!(
        empty.json::<Value>().await.unwrap(),
        json!({"detail":[{"type":"missing","loc":["body","file"],"msg":"Field required"}]})
    );

    let file = server
        .http
        .post(format!("{}/v1/audio/transcriptions", server.base))
        .bearer_auth("client")
        .multipart(reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(b"RIFF".to_vec()).file_name("a.wav"),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(file.status(), 400);
    assert_eq!(
        file.json::<Value>().await.unwrap(),
        json!({"error":{
            "message":"{'error': '/audio/transcriptions: Invalid model name passed in model=None. Call `/v1/models` to view available models for your key.'}",
            "type":"invalid_request_error",
            "param":Value::Null,
            "code":"400"
        }})
    );
}

#[tokio::test]
async fn companion_fastapi_routes_match_original_defaults() {
    let server = Server::start("general_settings: {master_key: client}\nmodel_list: []\n");
    let get = |path: &str, auth: bool| {
        let request = server.http.get(format!("{}{path}", server.base));
        if auth {
            request.bearer_auth("client")
        } else {
            request
        }
    };
    let post = |path: &str, auth: bool, body: Value| {
        let request = server
            .http
            .post(format!("{}{path}", server.base))
            .json(&body);
        if auth {
            request.bearer_auth("client")
        } else {
            request
        }
    };

    let response = get("/test", false).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"route":"/test"})
    );
    let response = post("/test", false, json!({})).send().await.unwrap();
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers()["allow"], "GET");
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"detail":"Method Not Allowed"})
    );

    let response = get("/health/readiness/details", false)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let response = get("/health/readiness/details", true).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["litellm_version"],
        "1.115.0"
    );
    let response = get("/health/services", true).send().await.unwrap();
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"detail":[{"type":"missing","loc":["query","service"],"msg":"Field required"}]})
    );
    let response = post("/health/services", false, json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers()["allow"], "GET");

    let response = get("/health/shared-status", true).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["shared_health_check_enabled"],
        false
    );
    let response = get("/health/license", true).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["license_type"],
        "community"
    );
    let response = get("/health/history", true).send().await.unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"detail":{"error":"Database not initialized"}})
    );
    let response = get("/health/drain", false).send().await.unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"detail":"Not Found"})
    );

    let response = get("/v1/threads", false).send().await.unwrap();
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers()["allow"], "POST");
    let response = post("/v1/assistants", true, json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["type"],
        "internal_server_error"
    );
    let response = get("/v1/vector_stores", true).send().await.unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["type"],
        "authentication_error"
    );
    let response = post("/v1/containers", true, json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["param"],
        "name"
    );
    let response = get("/v1/skills", true).send().await.unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["type"],
        "internal_server_error"
    );
    let response = post("/v1/evals", true, json!({})).send().await.unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["param"],
        "data_source_config"
    );
    let response = get("/v1/traces", true).send().await.unwrap();
    assert_eq!(response.status(), 501);
    let response = post("/v1/traces", false, json!({})).send().await.unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"message": "Unauthorized"})
    );
    let response = get("/v1/workflows/runs", true).send().await.unwrap();
    assert_eq!(response.status(), 500);
    let response = post("/v1/workflows/runs", true, json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.json::<Value>().await.unwrap()["detail"][0]["loc"],
        json!(["body", "workflow_type"])
    );

    let response = get("/openai/v1/live", true).send().await.unwrap();
    assert_eq!(response.status(), 500);
    let response = get("/v1/live/sessions", false).send().await.unwrap();
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers()["allow"], "POST");
    let response = post("/v1/live/sessions", true, json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"detail":"session.model is required"})
    );

    let response = get("/v1beta/models/gemini:countTokens", false)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers()["allow"], "POST");
    let response = post(
        "/v1beta/models/gemini:countTokens",
        true,
        json!({"contents":[{"parts":[{"text":"hello"}]}]}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({
            "litellm_count_source":"local_estimate",
            "totalTokens":8,
            "promptTokensDetails":[]
        })
    );
    let response = post(
        "/models/gemini:countTokens",
        true,
        json!({"contents":[{"parts":[{"text":"hello"}]}]}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({
            "litellm_count_source":"local_estimate",
            "totalTokens":8,
            "promptTokensDetails":[]
        })
    );
    let response = post(
        "/v1/responses/input_tokens",
        true,
        json!({"model":"gpt-6.3-astra","input":"hello"}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["input_tokens"], 1);

    let response = get("/mcp", false).send().await.unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<Value>().await.unwrap()["detail"]["error"],
        "authentication_required"
    );
    let response = get("/mcp", true).send().await.unwrap();
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers()["allow"], "POST");
    let response = post("/mcp", true, json!({})).send().await.unwrap();
    assert_eq!(response.status(), 406);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["code"],
        -32600
    );

    let response = get("/.well-known/agent-skills/index.json", false)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"detail":"Not Found"})
    );
    let response = get("/v2/model/info", false).send().await.unwrap();
    assert_eq!(response.status(), 401);
    let response = get("/v2/model/info", true).send().await.unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(
        response.json::<Value>().await.unwrap()["detail"],
        "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
    let response = get("/model/deprecations", true).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["warn_within_days"],
        30
    );
    let response = get("/search_tools", false).send().await.unwrap();
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers()["allow"], "POST");
    let response = post("/search_tools", true, json!({})).send().await.unwrap();
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.json::<Value>().await.unwrap()["detail"][0]["loc"],
        json!(["body", "search_tool"])
    );
    let response = post("/v1/a2a/discover", true, json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.json::<Value>().await.unwrap()["detail"][0]["loc"],
        json!(["body", "url"])
    );
    let response = get("/v1/memory", true).send().await.unwrap();
    assert_eq!(response.status(), 500);
    let response = post("/v1/memory", true, json!({})).send().await.unwrap();
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.json::<Value>().await.unwrap()["detail"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let response = get("/v1/decisions", false).send().await.unwrap();
    assert_eq!(response.status(), 405);
    let response = post("/v1/decisions", true, json!({})).send().await.unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["type"],
        "invalid_request_error"
    );
    let response = get("/anthropic/", false).send().await.unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["type"],
        "authentication_error"
    );
    let response = get("/api/plugins", true).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap(), json!([]));
    let response = get("/api/plugins/auth-token", true).send().await.unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(
        response.json::<Value>().await.unwrap()["detail"],
        "LITELLM_SALT_KEY is not configured; plugin iframe auth unavailable."
    );
    let response = get("/responses/resp-nonexistent", false)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let response = get("/responses/resp-nonexistent", true)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["type"],
        "invalid_request_error"
    );
}

#[tokio::test]
async fn dynamic_resources_redirects_and_live_headers_match_original() {
    let server = Server::start(minimal_config());

    let (status, headers, bytes) =
        body(resource_request(&server, Method::GET, "/v1/assistants/assistant_123", false).await)
            .await;
    assert_eq!(status, 405);
    assert_eq!(headers["allow"], "DELETE");
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"detail":"Method Not Allowed"})
    );

    let (status, headers, bytes) = body(
        resource_request(
            &server,
            Method::DELETE,
            "/v1/assistants/assistant_123",
            false,
        )
        .await,
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["type"],
        "auth_error"
    );
    assert!(!headers.contains_key("x-litellm-call-id"));

    let (status, headers, bytes) = body(
        resource_request(
            &server,
            Method::DELETE,
            "/v1/assistants/assistant_123",
            true,
        )
        .await,
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
        "500"
    );
    assert!(!headers.contains_key("x-litellm-call-id"));
    let (status, _, _) = body(
        resource_request(
            &server,
            Method::DELETE,
            "/v1/assistants/assistant_123/",
            true,
        )
        .await,
    )
    .await;
    assert_eq!(status, 500);

    for (method, path, expected_status, allow) in [
        (Method::GET, "/v1/threads/thread_123", 500, None),
        (Method::POST, "/v1/threads/thread_123", 405, Some("GET")),
        (
            Method::DELETE,
            "/v1/threads/thread_123/messages",
            405,
            Some("POST"),
        ),
        (Method::POST, "/v1/threads/thread_123/messages", 500, None),
        (
            Method::GET,
            "/v1/threads/thread_123/runs",
            405,
            Some("POST"),
        ),
        (Method::POST, "/v1/threads/thread_123/runs", 500, None),
    ] {
        let (status, headers, _) = body(resource_request(&server, method, path, true).await).await;
        assert_eq!(status, expected_status, "{path}");
        assert_eq!(
            headers.get("allow").and_then(|value| value.to_str().ok()),
            allow
        );
    }

    for method in [Method::GET, Method::POST, Method::DELETE] {
        let (status, headers, bytes) = body(
            resource_request(&server, method.clone(), "/v1/vector_stores/store_123", true).await,
        )
        .await;
        assert_eq!(status, 401, "{method}");
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            payload["error"]["provider_specific_fields"]["code"],
            "invalid_api_key"
        );
        assert!(headers.contains_key("request-id"));
        assert!(headers.contains_key("x-litellm-call-id"));
        assert_eq!(headers["x-litellm-response-cost"], "0");
        assert_eq!(headers["x-litellm-response-cost-original"], "0.0");
        assert_eq!(headers["x-litellm-key-spend"], "0.0");
    }

    for (method, provider_specific) in [(Method::GET, false), (Method::DELETE, true)] {
        let (status, headers, bytes) = body(
            resource_request(
                &server,
                method.clone(),
                "/v1/containers/container_123",
                true,
            )
            .await,
        )
        .await;
        assert_eq!(status, 401, "{method}");
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            payload["error"].get("provider_specific_fields").is_some(),
            provider_specific
        );
        assert_eq!(headers["x-litellm-version"], "1.115.0");
        assert_eq!(headers["x-litellm-response-cost"], "0");
        assert!(!headers.contains_key("x-litellm-response-cost-original"));
    }
    let (status, headers, _) =
        body(resource_request(&server, Method::POST, "/v1/containers/container_123", true).await)
            .await;
    assert_eq!(status, 405);
    assert_eq!(headers["allow"], "GET");

    for path in ["/v1/skills/skill_123", "/v1/evals/eval_123"] {
        for method in [Method::GET, Method::DELETE] {
            let (status, headers, bytes) =
                body(resource_request(&server, method.clone(), path, true).await).await;
            assert_eq!(status, 500, "{method} {path}");
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
                "500"
            );
            assert!(headers.contains_key("x-litellm-call-id"));
            assert_eq!(headers["x-litellm-version"], "1.115.0");
        }
    }
    let (status, _, bytes) =
        body(resource_request(&server, Method::POST, "/v1/evals/eval_123", true).await).await;
    assert_eq!(status, 500);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["type"],
        "internal_server_error"
    );

    let (status, headers, bytes) =
        body(resource_request(&server, Method::GET, "/v1/workflows/runs/run_123", true).await)
            .await;
    assert_eq!(status, 500);
    assert!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["detail"]
            .as_str()
            .unwrap()
            .starts_with("DB not connected.")
    );
    assert!(!headers.contains_key("x-litellm-call-id"));
    let (status, _, _) =
        body(resource_request(&server, Method::PATCH, "/v1/workflows/runs/run_123", true).await)
            .await;
    assert_eq!(status, 500);
    let (status, headers, _) =
        body(resource_request(&server, Method::POST, "/v1/workflows/runs/run_123", true).await)
            .await;
    assert_eq!(status, 405);
    assert_eq!(headers["allow"], "GET");

    for path in [
        "/v1/threads/thread_123/",
        "/v1/threads/thread_123/messages/",
        "/v1/threads/thread_123/runs/",
        "/v1/vector_stores/store_123/",
        "/v1/containers/container_123/",
        "/v1/skills/skill_123/",
        "/v1/evals/eval_123/",
        "/v1/workflows/runs/run_123/",
    ] {
        let response = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
            .get(format!("{}{path}", server.base))
            .bearer_auth("client")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 307, "{path}");
        assert_eq!(
            response.headers()["location"],
            path.trim_end_matches('/'),
            "{path}"
        );
    }

    for path in ["/openai/v1/live", "/openai/v1/realtime"] {
        let (status, headers, _) = body(
            server
                .http
                .get(format!("{}{path}", server.base))
                .header("origin", "https://example.test")
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 401, "{path}");
        assert_eq!(headers["server"], "uvicorn");
        assert_eq!(headers["access-control-allow-origin"], "*");
        assert_eq!(headers["vary"], "Origin");
        assert_eq!(headers["x-frame-options"], "DENY");
        assert_eq!(headers["x-content-type-options"], "nosniff");

        for method in [Method::GET, Method::PATCH] {
            let (status, headers, bytes) = body(
                server
                    .http
                    .request(method.clone(), format!("{}{path}", server.base))
                    .bearer_auth("client")
                    .header("origin", "https://example.test")
                    .json(&json!({}))
                    .send()
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, 500, "{method} {path}");
            assert_eq!(headers["server"], "uvicorn");
            assert!(!headers.contains_key("access-control-allow-origin"));
            assert!(!headers.contains_key("vary"));
            assert!(!headers.contains_key("x-frame-options"));
            assert!(!headers.contains_key("content-security-policy"));
            assert!(!headers.contains_key("x-content-type-options"));
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({"error":{"message":"Internal server error","type":"internal_server_error"}})
            );
        }
    }
    let (status, headers, _) =
        body(resource_request(&server, Method::OPTIONS, "/openai/v1/live", true).await).await;
    assert_eq!(status, 405);
    assert_eq!(headers["allow"], "POST, GET, PATCH, PUT, DELETE");
}
