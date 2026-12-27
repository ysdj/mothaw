use super::Server;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct CapturedRequest {
    uri: String,
    headers: HeaderMap,
    body: Value,
}

type Seen = Arc<Mutex<Vec<CapturedRequest>>>;

fn config(addr: std::net::SocketAddr) -> String {
    format!(
        r#"general_settings: {{master_key: client}}
model_list:
 - model_name: PathModel
   litellm_params: {{model: openai/path-upstream, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 11111111, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
 - model_name: BodyModel
   litellm_params: {{model: openai/body-upstream, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 22222222, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
 - model_name: ErrorModel
   litellm_params: {{model: openai/error-upstream, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 33333333, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
 - model_name: MediaModel
   litellm_params: {{model: openai/media-upstream, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 44444444, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
 - model_name: Image
   litellm_params: {{model: openai/gpt-image-1, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 55555555, mode: image_generation}}
"#
    )
}

async fn upstream(
    State(seen): State<Seen>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    seen.lock().unwrap().push(CapturedRequest {
        uri: uri.to_string(),
        headers,
        body: body.clone(),
    });
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if model == "error-upstream" {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": {
                    "message": "upstream rate limited",
                    "type": "rate_limit_error",
                    "param": null,
                    "code": "rate_limit_exceeded"
                }
            })),
        )
            .into_response();
    }

    if model == "media-upstream" {
        return Json(json!({
            "id": "chatcmpl-gemini-media",
            "object": "chat.completion",
            "model": model,
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_image",
                        "type": "function",
                        "function": {"name": "image_generation", "arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .into_response();
    }

    if body.get("stream").and_then(Value::as_bool) == Some(true) {
        let content = json!({
            "id": "chatcmpl-gemini-stream",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Hello"}}]
        });
        let finish = json!({
            "id": "chatcmpl-gemini-stream",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        });
        let usage = json!({
            "id": "chatcmpl-gemini-stream",
            "object": "chat.completion.chunk",
            "choices": [],
            "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}
        });
        return (
            [("content-type", "text/event-stream")],
            format!("data: {content}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n"),
        )
            .into_response();
    }

    Json(json!({
        "id": "chatcmpl-gemini",
        "object": "chat.completion",
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "Hello from upstream"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}
    }))
    .into_response()
}

async fn start_upstream() -> (std::net::SocketAddr, Seen, tokio::task::JoinHandle<()>) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(upstream).with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, seen, task)
}

fn assert_usage(body: &Value) {
    assert_eq!(
        body["usageMetadata"],
        json!({
            "promptTokenCount": 2,
            "candidatesTokenCount": 3,
            "totalTokenCount": 5
        })
    );
}

fn assert_provider_auth(captured: &CapturedRequest) {
    assert_eq!(captured.uri, "/v1/chat/completions");
    assert_eq!(captured.headers[header::AUTHORIZATION], "Bearer k");
    assert!(!captured.headers.contains_key("x-goog-api-key"));
    for value in captured.headers.values() {
        assert!(
            !value.to_str().unwrap_or_default().contains("client"),
            "client credential leaked in upstream header value {value:?}"
        );
    }
}

#[tokio::test]
async fn generate_content_uses_both_prefixes_models_and_google_auth_inputs() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let contents = json!([{"role": "user", "parts": [{"text": "hello"}]}]);

    let google_header = server
        .http
        .post(format!(
            "{}/v1beta/models/PathModel:generateContent",
            server.base
        ))
        .header("x-goog-api-key", "client")
        .json(&json!({
            "contents": contents,
            "generationConfig": {
                "temperature": 0.25,
                "maxOutputTokens": 17,
                "topP": 0.75,
                "stopSequences": ["END"]
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(google_header.status(), 200);
    let google_header: Value = google_header.json().await.unwrap();
    assert_eq!(
        google_header["candidates"][0]["content"]["parts"],
        json!([{"text": "Hello from upstream"}])
    );
    assert_eq!(google_header["candidates"][0]["finishReason"], "STOP");
    assert_usage(&google_header);

    let query_key = server
        .http
        .post(format!(
            "{}/models/PathModel:generateContent?alt=json&key=client",
            server.base
        ))
        .json(&json!({"contents": contents}))
        .send()
        .await
        .unwrap();
    assert_eq!(query_key.status(), 200);
    assert_eq!(
        query_key.json::<Value>().await.unwrap()["candidates"][0]["finishReason"],
        "STOP"
    );

    let body_model = server
        .http
        .post(format!(
            "{}/v1beta/models/PathModel:generateContent",
            server.base
        ))
        .header("x-api-key", "client")
        .json(&json!({"model": "BodyModel", "contents": contents}))
        .send()
        .await
        .unwrap();
    assert_eq!(body_model.status(), 200);
    assert_eq!(
        body_model.json::<Value>().await.unwrap()["candidates"][0]["finishReason"],
        "STOP"
    );

    let bearer = server
        .http
        .post(format!("{}/models/PathModel:generateContent", server.base))
        .bearer_auth("client")
        .json(&json!({"contents": contents}))
        .send()
        .await
        .unwrap();
    assert_eq!(bearer.status(), 200);
    assert_eq!(
        bearer.json::<Value>().await.unwrap()["candidates"][0]["content"]["parts"][0]["text"],
        "Hello from upstream"
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    for captured in seen.iter() {
        assert_provider_auth(captured);
        assert_eq!(
            captured.body["messages"],
            json!([{"role": "user", "content": "hello"}])
        );
    }
    assert_eq!(seen[0].body["model"], "path-upstream");
    assert_eq!(seen[0].body["temperature"], 0.25);
    assert_eq!(seen[0].body["max_tokens"], 17);
    assert_eq!(seen[0].body["top_p"], 0.75);
    assert_eq!(seen[0].body["stop"], json!(["END"]));
    assert_eq!(seen[1].body["model"], "path-upstream");
    assert_eq!(seen[2].body["model"], "path-upstream");
    assert_eq!(seen[3].body["model"], "path-upstream");
    task.abort();
}

#[tokio::test]
async fn stream_generate_content_always_returns_gemini_sse_without_done() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!(
            "{}/models/PathModel:streamGenerateContent",
            server.base
        ))
        .bearer_auth("client")
        .json(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .contains("text/event-stream")
    );
    let text = response.text().await.unwrap();
    assert!(!text.contains("[DONE]"), "{text}");
    let frames: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap_or_else(|error| panic!("{error}: {data}")))
        .collect();
    assert_eq!(frames.len(), 2, "{text}");
    assert_eq!(
        frames[0]["candidates"][0]["content"]["parts"][0]["text"],
        "Hello"
    );
    assert_eq!(frames[1]["candidates"][0]["finishReason"], "STOP");
    assert_usage(&frames[1]);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_provider_auth(&seen[0]);
    assert_eq!(seen[0].body["model"], "path-upstream");
    assert_eq!(seen[0].body["stream"], true);
    assert_eq!(seen[0].body["stream_options"]["include_usage"], true);
    task.abort();
}

#[tokio::test]
async fn generate_content_rejects_missing_contents_and_malformed_generation_config() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));

    let missing = server
        .http
        .post(format!(
            "{}/v1beta/models/PathModel:generateContent",
            server.base
        ))
        .header("x-goog-api-key", "client")
        .json(&json!({"generationConfig": {"temperature": 0.2}}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 400);
    assert_eq!(
        missing.json::<Value>().await.unwrap(),
        json!({"error": {
            "message": "agenerate_content: Missing required parameter: 'contents'.",
            "type": "invalid_request_error",
            "param": "contents",
            "code": "400"
        }})
    );

    let malformed = server
        .http
        .post(format!(
            "{}/models/PathModel:generateContent?key=client",
            server.base
        ))
        .json(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": "not-an-object"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 400);
    assert_eq!(
        malformed.json::<Value>().await.unwrap(),
        json!({"error": {
            "message": "generationConfig must be an object",
            "type": "invalid_request_error",
            "param": "generationConfig",
            "code": "400"
        }})
    );
    assert!(seen.lock().unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn gemini_model_resolution_and_stream_missing_contents_match_litellm_order() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let contents = json!([{"role": "user", "parts": [{"text": "hello"}]}]);

    let unknown = server
        .http
        .post(format!(
            "{}/v1beta/models/UnknownModel:generateContent",
            server.base
        ))
        .bearer_auth("client")
        .json(&json!({"contents": contents, "generationConfig": "bad"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 400);
    let message = "agenerate_content: Invalid model name passed in model=UnknownModel. Call `/v1/models` to view available models for your key.";
    assert_eq!(
        unknown.json::<Value>().await.unwrap(),
        json!({"error": {
            "message": message,
            "type": "invalid_request_error",
            "param": null,
            "code": "400",
            "provider_specific_fields": {"error": message}
        }})
    );

    let stream_unknown = server
        .http
        .post(format!(
            "{}/models/UnknownModel:streamGenerateContent",
            server.base
        ))
        .bearer_auth("client")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(stream_unknown.status(), 400);
    let message = "agenerate_content_stream: Invalid model name passed in model=UnknownModel. Call `/v1/models` to view available models for your key.";
    assert_eq!(
        stream_unknown.json::<Value>().await.unwrap()["error"]["message"],
        message
    );

    let stream_missing = server
        .http
        .post(format!(
            "{}/v1beta/models/PathModel:streamGenerateContent",
            server.base
        ))
        .bearer_auth("client")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(stream_missing.status(), 500);
    assert_eq!(
        stream_missing.json::<Value>().await.unwrap(),
        json!({"error": {
            "message": "agenerate_content_stream() missing 1 required positional argument: 'contents'",
            "type": "internal_server_error",
            "param": null,
            "code": "500"
        }})
    );
    assert!(seen.lock().unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn gemini_body_syntax_is_checked_before_auth_and_semantics_after_auth() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let endpoint = format!("{}/v1beta/models/PathModel:generateContent", server.base);

    let malformed = server
        .http
        .post(&endpoint)
        .header(header::CONTENT_TYPE, "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 400);
    assert_eq!(
        malformed.json::<Value>().await.unwrap()["error"]["message"],
        "Invalid JSON payload: unexpected end of data: line 1 column 2 (char 1)"
    );

    let array = server
        .http
        .post(&endpoint)
        .json(&json!([]))
        .send()
        .await
        .unwrap();
    assert_eq!(array.status(), 400);
    assert_eq!(
        array.json::<Value>().await.unwrap()["error"]["message"],
        "Invalid JSON payload: expected an object"
    );

    for body in [
        json!({}),
        json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": "not-an-object"
        }),
    ] {
        let response = server
            .http
            .post(&endpoint)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["error"]["type"], "auth_error");
        assert_eq!(error["error"]["code"], "401");
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .ends_with("No api key passed in.")
        );
    }
    for (url, header) in [
        (format!("{endpoint}?key=invalid"), (None, None)),
        (endpoint.clone(), (Some("x-goog-api-key"), Some("invalid"))),
    ] {
        let mut request = server.http.post(url).json(&json!({}));
        if let (Some(name), Some(value)) = header {
            request = request.header(name, value);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 401);
        assert!(
            response.json::<Value>().await.unwrap()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Invalid proxy server token passed")
        );
    }

    let invalid_model = server
        .http
        .post(&endpoint)
        .bearer_auth("client")
        .json(&json!({"model": 123, "contents": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_model.status(), 400);
    assert_eq!(
        invalid_model.json::<Value>().await.unwrap(),
        json!({"error": {
            "message": "'model' must be a string.",
            "type": "bad_request_error",
            "param": "model",
            "code": "400"
        }})
    );

    let malformed_bearer = server
        .http
        .post(&endpoint)
        .header(header::AUTHORIZATION, "Bearer")
        .header("x-goog-api-key", "client")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(malformed_bearer.status(), 401);
    assert!(
        malformed_bearer.json::<Value>().await.unwrap()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Malformed API Key passed in")
    );

    let header_precedence = server
        .http
        .post(format!("{endpoint}?key=invalid"))
        .header("x-goog-api-key", "client")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(header_precedence.status(), 400);
    assert!(
        header_precedence.json::<Value>().await.unwrap()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Missing required parameter: 'contents'")
    );
    assert!(seen.lock().unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn generate_content_preserves_upstream_error_status_and_body() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!(
            "{}/v1beta/models/ErrorModel:generateContent",
            server.base
        ))
        .header("x-goog-api-key", "client")
        .json(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": {
            "message": "upstream rate limited",
            "type": "rate_limit_error",
            "param": null,
            "code": "rate_limit_exceeded"
        }})
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_provider_auth(&seen[0]);
    assert_eq!(seen[0].body["model"], "error-upstream");
    task.abort();
}

#[tokio::test]
async fn gemini_media_generation_returns_the_manual_without_leaking_the_owned_call() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!(
            "{}/v1beta/models/MediaModel:generateContent",
            server.base
        ))
        .header("x-goog-api-key", "client")
        .json(&json!({
            "contents": [{"role": "user", "parts": [{"text": "draw a picture"}]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let payload: Value = response.json().await.unwrap();
    let candidate = &payload["candidates"][0];
    assert_eq!(candidate["finishReason"], "STOP");
    let parts = candidate["content"]["parts"].as_array().unwrap();
    assert!(parts.iter().all(|part| part.get("functionCall").is_none()));
    let text = payload.to_string();
    assert!(text.contains("Image model IDs: Image."), "{text}");
    assert!(text.contains("POST /v1/images/generations"), "{text}");
    assert!(!text.contains("image_generation"), "{text}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_provider_auth(&seen[0]);
    assert_eq!(seen[0].body["model"], "media-upstream");
    task.abort();
}
