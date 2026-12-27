use super::Server;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
struct CapturedRequest {
    uri: String,
    headers: HeaderMap,
    body: Value,
}

type Seen = Arc<Mutex<Vec<CapturedRequest>>>;

#[derive(Clone, Copy, Debug)]
enum Scenario {
    Direct,
    Stream,
    MediaManual,
    MediaFollowup,
    MediaStream,
    Error,
}

#[derive(Clone)]
struct UpstreamState {
    seen: Seen,
    scenario: Scenario,
}

fn direct_response() -> Value {
    json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": "native answer"}]},
            "finishReason": "STOP",
            "citationMetadata": {
                "citationSources": [{"uri": "https://source.test/item"}]
            }
        }],
        "usageMetadata": {
            "promptTokenCount": 2,
            "candidatesTokenCount": 3,
            "totalTokenCount": 5
        }
    })
}

fn media_call_response() -> Value {
    json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [{"functionCall": {"name": "image_generation", "args": {}}}]
            },
            "finishReason": "STOP"
        }],
        "usageMetadata": {
            "promptTokenCount": 4,
            "candidatesTokenCount": 1,
            "totalTokenCount": 5
        }
    })
}

fn client_tool_response() -> Value {
    json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [{"functionCall": {"name": "lookup", "args": {"query": "x"}}}]
            },
            "finishReason": "STOP"
        }],
        "usageMetadata": {
            "promptTokenCount": 7,
            "candidatesTokenCount": 2,
            "totalTokenCount": 9
        }
    })
}

async fn upstream(
    State(state): State<UpstreamState>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let call_number = {
        let mut seen = state.seen.lock().unwrap();
        seen.push(CapturedRequest {
            uri: uri.to_string(),
            headers,
            body: body.clone(),
        });
        seen.len()
    };
    match state.scenario {
        Scenario::Direct => Json(direct_response()).into_response(),
        Scenario::Stream => {
            let first = json!({
                "candidates": [{
                    "content": {"role": "model", "parts": [{"text": "Hello"}]},
                    "finishReason": Value::Null
                }]
            });
            let second = json!({
                "candidates": [{
                    "content": {"role": "model", "parts": [{"text": " world"}]},
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 2,
                    "candidatesTokenCount": 3,
                    "totalTokenCount": 5
                }
            });
            (
                [("content-type", "text/event-stream")],
                format!("data: {first}\n\ndata: {second}\n\n"),
            )
                .into_response()
        }
        Scenario::MediaManual => Json(media_call_response()).into_response(),
        Scenario::MediaFollowup => {
            if call_number == 1 {
                Json(media_call_response()).into_response()
            } else {
                Json(client_tool_response()).into_response()
            }
        }
        Scenario::MediaStream => {
            if call_number == 1 {
                let event = media_call_response();
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {event}\n\n"),
                )
                    .into_response()
            } else {
                Json(client_tool_response()).into_response()
            }
        }
        Scenario::Error => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": {
                    "message": "native quota exhausted",
                    "status": "RESOURCE_EXHAUSTED"
                }
            })),
        )
            .into_response(),
    }
}

async fn start_upstream(
    scenario: Scenario,
) -> (std::net::SocketAddr, Seen, tokio::task::JoinHandle<()>) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = UpstreamState {
        seen: seen.clone(),
        scenario,
    };
    let app = Router::new().fallback(upstream).with_state(state);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, seen, task)
}

fn config(addr: std::net::SocketAddr, with_image: bool) -> String {
    let image = if with_image {
        format!(
            " - model_name: Image\n   litellm_params: {{model: openai/gpt-image-1, api_key: image-secret, api_base: http://{addr}/v1}}\n   model_info: {{id: 22222222, mode: image_generation}}\n"
        )
    } else {
        String::new()
    };
    format!(
        r#"general_settings: {{master_key: client}}
model_list:
 - model_name: NativeGemini
   litellm_params: {{model: gemini/gemini-2.5-flash, api_key: provider-secret, api_base: http://{addr}/v1beta}}
   model_info: {{id: 11111111}}
 - model_name: NativeStream
   litellm_params: {{model: gemini/models/gemini-4-neon, api_key: provider-secret, api_base: http://{addr}/v1beta}}
   model_info: {{id: 33333333}}
{image}"#
    )
}

fn assert_google_provider_auth(captured: &CapturedRequest) {
    assert_eq!(captured.headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(captured.headers["x-goog-api-key"], "provider-secret");
    assert!(!captured.headers.contains_key(header::AUTHORIZATION));
    assert!(!captured.headers.contains_key("x-api-key"));
    for value in captured.headers.values() {
        let value = value.to_str().unwrap_or_default().to_ascii_lowercase();
        assert!(
            !value.contains("client"),
            "client credential leaked: {value:?}"
        );
    }
}

fn sse_values(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap_or_else(|error| panic!("{error}: {data}")))
        .collect()
}

#[tokio::test]
async fn native_generate_content_sends_native_wire_headers_body_and_returns_direct_gemini() {
    let (addr, seen, task) = start_upstream(Scenario::Direct).await;
    let server = Server::start(&config(addr, false));
    let contents = json!([{"role": "user", "parts": [{"text": "hello"}]}]);
    let response = server
        .http
        .post(format!(
            "{}/v1beta/models/NativeGemini:generateContent",
            server.base
        ))
        .bearer_auth("client")
        .header("x-goog-api-key", "client-google-key")
        .json(&json!({
            "contents": contents.clone(),
            "tools": [{"functionDeclarations": [{"name": "lookup"}]}],
            "generationConfig": {
                "temperature": 0.25,
                "max_output_tokens": 32,
                "top_p": 0.8,
                "response_mime_type": "application/json",
                "response_schema": {"type": "object"},
                "unknown_field": true
            },
            "systemInstruction": {"parts": [{"text": "system"}]},
            "safetySettings": [{"category": "HARM_CATEGORY_DANGER", "threshold": "BLOCK_NONE"}],
            "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
            "labels": {"route": "native"},
            "stream": true,
            "proxy_server_request": {"headers": {"authorization": "Bearer client"}},
            "litellm_metadata": {"secret": "internal"},
            "_young_router_system_prompt_guard": {"marker": "SYSVERIFY"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let payload: Value = response.json().await.unwrap();
    assert_eq!(
        payload["candidates"][0]["content"]["parts"][0]["text"],
        "native answer"
    );
    assert_eq!(
        payload["candidates"][0]["citationMetadata"]["citations"][0]["uri"],
        "https://source.test/item"
    );
    assert!(
        payload["candidates"][0]["citationMetadata"]["citationSources"].is_null(),
        "{payload}"
    );
    assert!(payload.get("choices").is_none(), "{payload}");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let captured = &seen[0];
    assert_eq!(
        captured.uri,
        "/v1beta/models/gemini-2.5-flash:generateContent"
    );
    assert_google_provider_auth(captured);
    assert_eq!(
        captured.body,
        json!({
            "model": "gemini-2.5-flash",
            "contents": contents,
            "tools": [{"functionDeclarations": [{"name": "lookup"}]}],
            "generationConfig": {
                "temperature": 0.25,
                "maxOutputTokens": 32,
                "topP": 0.8,
                "responseMimeType": "application/json",
                "responseJsonSchema": {"type": "object"}
            },
            "systemInstruction": {"parts": [{"text": "system"}]},
            "safetySettings": [{"category": "HARM_CATEGORY_DANGER", "threshold": "BLOCK_NONE"}],
            "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
            "labels": {"route": "native"}
        })
    );
    task.abort();
}

#[tokio::test]
async fn native_stream_passes_gemini_sse_directly_without_client_key_or_done() {
    let (addr, seen, task) = start_upstream(Scenario::Stream).await;
    let server = Server::start(&config(addr, false));
    let response = server
        .http
        .post(format!(
            "{}/models/NativeStream:streamGenerateContent?alt=sse&key=client",
            server.base
        ))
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
    assert!(!text.contains("key=client"), "{text}");
    let frames = sse_values(&text);
    assert_eq!(frames.len(), 2, "{text}");
    assert_eq!(
        frames[0]["candidates"][0]["content"]["parts"][0]["text"],
        "Hello"
    );
    assert_eq!(frames[1]["candidates"][0]["finishReason"], "STOP");
    assert_eq!(frames[1]["usageMetadata"]["totalTokenCount"], 5);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let captured = &seen[0];
    assert_eq!(
        captured.uri,
        "/v1beta/models/models/gemini-4-neon:streamGenerateContent?alt=sse"
    );
    assert_google_provider_auth(captured);
    assert_eq!(captured.body["model"], "models/gemini-4-neon");
    assert!(captured.body.get("stream").is_none(), "{}", captured.body);
    assert_eq!(
        captured.body["generationConfig"],
        json!({}),
        "{}",
        captured.body
    );
    task.abort();
}

#[tokio::test]
async fn native_generation_tools_manual_replaces_owned_call_without_second_upstream_call() {
    let (addr, seen, task) = start_upstream(Scenario::MediaManual).await;
    let server = Server::start(&config(addr, true));
    let response = server
        .http
        .post(format!(
            "{}/v1beta/models/NativeGemini:generateContent",
            server.base
        ))
        .bearer_auth("client")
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
    let serialized = payload.to_string();
    assert!(!serialized.contains("image_generation"), "{serialized}");
    assert!(
        serialized.contains("Image model IDs: Image."),
        "{serialized}"
    );
    assert!(
        serialized.contains("/v1/images/generations"),
        "{serialized}"
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_google_provider_auth(&seen[0]);
    let tools = seen[0].body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(
        tools[0]["function_declarations"][0]["name"],
        "image_generation"
    );
    assert!(
        tools[0]["function_declarations"][0]["parameters"]
            .get("additionalProperties")
            .is_none(),
        "{}",
        tools[0]
    );
    task.abort();
}

#[tokio::test]
async fn native_generation_tools_followup_stays_native_and_returns_client_tool() {
    let (addr, seen, task) = start_upstream(Scenario::MediaFollowup).await;
    let server = Server::start(&config(addr, true));
    let client_tool = json!({
        "functionDeclarations": [{
            "name": "lookup",
            "description": "look up a value",
            "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}
        }]
    });
    let contents = json!([{"role": "user", "parts": [{"text": "find and draw"}]}]);
    let response = server
        .http
        .post(format!(
            "{}/v1beta/models/NativeGemini:generateContent",
            server.base
        ))
        .bearer_auth("client")
        .json(&json!({"contents": contents.clone(), "tools": [client_tool.clone()]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let payload: Value = response.json().await.unwrap();
    let parts = payload["candidates"][0]["content"]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(parts.len(), 1, "{payload}");
    assert_eq!(parts[0]["functionCall"]["name"], "lookup");
    assert!(
        !payload.to_string().contains("image_generation"),
        "{payload}"
    );
    assert!(payload.get("choices").is_none(), "{payload}");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for captured in seen.iter() {
        assert_google_provider_auth(captured);
        assert_eq!(
            captured.uri,
            "/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert!(captured.body.get("stream").is_none(), "{}", captured.body);
    }
    let first_tools = seen[0].body["tools"].as_array().unwrap();
    assert_eq!(first_tools.len(), 2);
    assert_eq!(first_tools[0], client_tool);
    assert_eq!(
        first_tools[1]["function_declarations"][0]["name"],
        "image_generation"
    );

    let followup = &seen[1].body;
    assert_eq!(followup["model"], "gemini-2.5-flash");
    assert_eq!(followup["tools"], json!([client_tool.clone()]));
    let followup_contents = followup["contents"].as_array().unwrap();
    assert_eq!(followup_contents.len(), 3, "{followup}");
    assert_eq!(
        followup_contents[1]["parts"][0]["functionCall"]["name"],
        "image_generation"
    );
    let response_block = &followup_contents[2]["parts"][0]["functionResponse"];
    assert_eq!(response_block["name"], "image_generation");
    let guide = response_block["response"]["result"].as_str().unwrap();
    assert!(guide.contains("Image model IDs: Image."), "{guide}");
    assert!(guide.contains("POST /v1/images/generations"), "{guide}");
    task.abort();
}

#[tokio::test]
async fn native_streaming_generation_tools_followup_preserves_gemini_sse() {
    let (addr, seen, task) = start_upstream(Scenario::MediaStream).await;
    let server = Server::start(&config(addr, true));
    let response = server
        .http
        .post(format!(
            "{}/v1beta/models/NativeGemini:streamGenerateContent?alt=sse",
            server.base
        ))
        .bearer_auth("client")
        .json(&json!({
            "contents": [{"role": "user", "parts": [{"text": "find and draw"}]}],
            "tools": [{
                "function_declarations": [{"name": "lookup", "description": "look up"}]
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("[DONE]"), "{text}");
    assert!(!text.contains("image_generation"), "{text}");
    assert!(text.contains("\"name\":\"lookup\""), "{text}");
    let frames = sse_values(&text);
    assert!(!frames.is_empty(), "{text}");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].uri.ends_with(":streamGenerateContent?alt=sse"));
    assert_eq!(
        seen[1].uri,
        "/v1beta/models/gemini-2.5-flash:generateContent"
    );
    assert_eq!(seen[1].body["contents"].as_array().unwrap().len(), 3);
    assert_eq!(seen[1].body["tools"].as_array().unwrap().len(), 1);
    assert!(seen[1].body.get("stream").is_none(), "{}", seen[1].body);
    for captured in seen.iter() {
        assert_google_provider_auth(captured);
    }
    task.abort();
}

#[tokio::test]
async fn native_upstream_error_status_and_google_error_body_are_preserved() {
    let (addr, seen, task) = start_upstream(Scenario::Error).await;
    let server = Server::start(&config(addr, false));
    let response = server
        .http
        .post(format!(
            "{}/v1beta/models/NativeGemini:generateContent",
            server.base
        ))
        .bearer_auth("client")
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
            "message": "native quota exhausted",
            "status": "RESOURCE_EXHAUSTED"
        }})
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_google_provider_auth(&seen[0]);
    task.abort();
}
