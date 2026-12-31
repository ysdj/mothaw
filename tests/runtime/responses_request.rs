use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse};
use std::{
    fs,
    sync::{Arc, Mutex},
};

pub(super) fn route_trace_records(server: &Server) -> Vec<Value> {
    fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

fn answer() -> axum::response::Response {
    Json(json!({
        "id": "chat-1",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }]
    }))
    .into_response()
}

async fn capture_paths() -> (
    Arc<Mutex<Vec<String>>>,
    std::net::SocketAddr,
    tokio::task::JoinHandle<()>,
) {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri| {
        let captured = captured.clone();
        async move {
            captured.lock().unwrap().push(uri.path().to_owned());
            answer()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (seen, addr, task)
}

fn ordered_routes(addr: std::net::SocketAddr) -> String {
    format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Targets\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/order1, order: 1}}\n",
            "    model_info: {{id: a1111111, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Targets\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/order2, order: 2}}\n",
            "    model_info: {{id: b2222222, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Targets\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/order3, order: 3}}\n",
            "    model_info: {{id: c3333333, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    )
}

async fn send(server: &Server, mut body: Value) -> reqwest::Response {
    body["model"] = json!("Targets");
    body["messages"] = json!([{"role": "user", "content": "hello"}]);
    server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap()
}

fn padded_json(body: Value, size: usize) -> reqwest::Body {
    use axum::body::Bytes;

    static SPACES: [u8; 64 * 1024] = [b' '; 64 * 1024];
    let json = Bytes::from(body.to_string());
    let mut remaining = size - json.len();
    let padding = std::iter::from_fn(move || {
        let len = remaining.min(SPACES.len());
        remaining -= len;
        (len > 0).then(|| Bytes::from_static(&SPACES[..len]))
    });
    let chunks = std::iter::once(json)
        .chain(padding)
        .map(Ok::<_, std::io::Error>);
    reqwest::Body::wrap_stream(futures_util::stream::iter(chunks))
}

#[tokio::test]
async fn http_responses_accept_large_replays_and_bound_compaction() {
    const MIB: usize = 1024 * 1024;
    const IMAGE: &str = "data:image/png;base64,TkVX";
    let calls = Arc::new(Mutex::new(Vec::new()));
    let captured = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: axum::http::Uri, Json(body): Json<Value>| {
        let captured = captured.clone();
        async move {
            captured.lock().unwrap().push((uri.path().to_owned(), body));
            if uri.path() == "/v1/responses/compact" {
                return Json(json!({
                    "object": "response.compaction",
                    "output": [{"type": "compaction", "encrypted_content": "test-compaction"}]
                }))
                .into_response();
            }
            let completed = json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_large",
                    "status": "completed",
                    "output": [{"type": "message", "role": "assistant", "content": [
                        {"type": "output_text", "text": "ok"}
                    ]}]
                }
            });
            (
                [("content-type", "text/event-stream")],
                format!("event: response.completed\ndata: {completed}\n\n"),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: LargeReplay\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, supports_responses_compaction: true}}\n"
    ));
    let send = |path: &str, body, size| {
        server
            .http
            .post(format!("{}{path}", server.base))
            .bearer_auth("client")
            .header("content-type", "application/json")
            .body(padded_json(body, size))
            .send()
    };
    let replay = json!({
        "model": "LargeReplay",
        "stream": true,
        "input": [
            {"type": "function_call", "call_id": "c1", "name": "capture", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": [
                {"type": "input_image", "image_url": IMAGE}
            ]},
            {"type": "reasoning", "encrypted_content": "signed-prefix", "summary": []},
            {"type": "message", "role": "user", "content": "continue"}
        ]
    });
    let response = send("/v1/responses", replay, 65 * MIB).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.unwrap();
    let terminal = stream
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .next_back()
        .unwrap();
    assert_eq!(terminal["type"], "response.completed");
    assert_eq!(terminal["response"]["status"], "completed");
    assert_eq!(
        terminal["response"]["output"][0]["content"][0]["text"],
        "ok"
    );

    let compact = json!({"model": "LargeReplay", "input": "previous conversation"});
    let response = send("/v1/responses/compact", compact.clone(), 128 * MIB)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["object"],
        "response.compaction"
    );

    let response = send("/v1/responses/compact", compact, 128 * MIB + 1)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["code"],
        "request_body_too_large"
    );
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "/v1/responses");
    assert_eq!(calls[0].1["input"][1]["output"][0]["image_url"], IMAGE);
    assert_eq!(calls[1].0, "/v1/responses/compact");
    assert_eq!(calls[1].1["input"], "previous conversation");
    task.abort();
}

#[tokio::test]
async fn retry_target_constraints_select_target_order_and_exclusions() {
    let (seen, addr, task) = capture_paths().await;
    let server = Server::start(&ordered_routes(addr));

    // Explicit target order selects the matching tier only.
    let response = send(&server, json!({"_target_order": 2})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        "/order2/v1/chat/completions"
    );

    // Numeric strings are coerced like the original _coerce_order.
    let response = send(&server, json!({"_target_order": "3"})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        "/order3/v1/chat/completions"
    );

    // The exclusion written into litellm_metadata survives a router kwargs
    // rebuild; when no top-level list exists it filters the first route.
    let response = send(
        &server,
        json!({"litellm_metadata": {"excluded_deployment_ids": ["a1111111"]}}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        "/order2/v1/chat/completions"
    );

    // An explicit top-level list, even empty, wins over the metadata copy.
    let response = send(
        &server,
        json!({
            "_excluded_deployment_ids": [],
            "litellm_metadata": {"excluded_deployment_ids": ["a1111111"]}
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        "/order1/v1/chat/completions"
    );

    // Blank verified fallback entries impose no constraint.
    let response = send(
        &server,
        json!({"_young_router_verified_fallback_deployment_ids": ["", "  "]}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        "/order1/v1/chat/completions"
    );

    // A verified fallback id restricts candidates to that deployment.
    let response = send(
        &server,
        json!({"_young_router_verified_fallback_deployment_ids": ["c3333333"]}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        "/order3/v1/chat/completions"
    );

    // Conflicting target order and verified ids leave no candidate, so the
    // request fails without reaching any upstream.
    let calls_before = seen.lock().unwrap().len();
    let response = send(
        &server,
        json!({
            "_target_order": 3,
            "_young_router_verified_fallback_deployment_ids": ["b2222222"]
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(seen.lock().unwrap().len(), calls_before);
    task.abort();
}

#[tokio::test]
async fn missing_and_blank_orders_use_the_default_target_order() {
    let (seen, addr, task) = capture_paths().await;
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Targets\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/zero, order: 0}}\n",
            "    model_info: {{id: d1111111, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Targets\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/default}}\n",
            "    model_info: {{id: e1111111, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);

    // The route with no order is the default order 1, not order 0.
    let response = send(&server, json!({"_target_order": 1})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        "/default/v1/chat/completions"
    );

    // A blank target string coerces to the default order 1 as well.
    let response = send(&server, json!({"_target_order": " "})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        "/default/v1/chat/completions"
    );

    // Explicit order 0 still selects only the zero-order route.
    let response = send(&server, json!({"_target_order": 0})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        "/zero/v1/chat/completions"
    );
    task.abort();
}

#[tokio::test]
async fn native_responses_tool_output_images_are_lifted_outside_signed_prefix() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            Json(json!({
                "id": "resp-native-images",
                "object": "response",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "ok"}]
                }]
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: NativeImages\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: f1111111, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "NativeImages",
            "request_id": "native-tool-images-1",
            "metadata": {"session_id": "native-tool-images-session"},
            "input": [
                {
                    "type": "function_call_output",
                    "call_id": "old",
                    "output": [
                        {"type": "input_text", "text": "signed output"},
                        {"type": "input_image", "image_url": "data:image/png;base64,OLD"}
                    ]
                },
                {"type": "reasoning", "encrypted_content": "signed-prefix", "summary": []},
                {"type": "function_call", "call_id": "c1", "name": "capture", "arguments": "{}"},
                {
                    "type": "function_call_output",
                    "call_id": "c1",
                    "output": [
                        {"type": "input_text", "text": "captured"},
                        {"type": "input_image", "image_url": "data:image/png;base64,NEW1", "detail": "high"}
                    ]
                },
                {
                    "type": "function_call_output",
                    "call_id": "c2",
                    "output": [{"type": "input_image", "image_url": "data:image/png;base64,NEW2"}]
                },
                {"type": "message", "role": "user", "content": "continue"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = seen.lock().unwrap().last().cloned().unwrap();
    let input = upstream["input"].as_array().unwrap();
    assert_eq!(input.len(), 8, "{upstream:#}");
    // The signed prefix is byte-for-byte untouched.
    assert_eq!(
        input[0]["output"][1]["image_url"],
        "data:image/png;base64,OLD"
    );
    assert_eq!(input[1]["encrypted_content"], "signed-prefix");
    // Mutable tool outputs keep their identifiers and replace images with
    // references; an adjacent user message carries each image exactly once.
    assert_eq!(input[3]["call_id"], "c1");
    assert_eq!(input[3]["output"][0]["text"], "captured");
    assert_eq!(
        input[3]["output"][1],
        json!({"type": "input_text", "text": "Tool result c1, image 1."})
    );
    assert_eq!(input[4]["call_id"], "c2");
    assert_eq!(
        input[4]["output"][0],
        json!({"type": "input_text", "text": "Tool result c2, image 1."})
    );
    assert_eq!(input[5]["type"], "message");
    assert_eq!(input[5]["role"], "user");
    assert_eq!(input[5]["content"][0], input[3]["output"][1]);
    assert_eq!(
        input[5]["content"][1],
        json!({
            "type": "input_image",
            "image_url": "data:image/png;base64,NEW1",
            "detail": "high"
        })
    );
    assert_eq!(input[6]["content"][0], input[4]["output"][0]);
    assert_eq!(
        input[6]["content"][1]["image_url"],
        "data:image/png;base64,NEW2"
    );
    assert_eq!(input[7]["content"], "continue");
    assert_eq!(
        upstream
            .to_string()
            .matches("data:image/png;base64,OLD")
            .count(),
        1
    );
    assert_eq!(
        upstream
            .to_string()
            .matches("data:image/png;base64,NEW1")
            .count(),
        1
    );
    assert_eq!(
        upstream
            .to_string()
            .matches("data:image/png;base64,NEW2")
            .count(),
        1
    );
    let traces = route_trace_records(&server);
    let lifted = traces
        .iter()
        .find(|record| record["event"] == "responses_native_tool_output_images_lifted")
        .unwrap_or_else(|| panic!("{traces:#?}"));
    assert_eq!(lifted["lifted_tool_output_images"], 2);
    assert_eq!(lifted["request_id"], "native-tool-images-1");
    assert_eq!(lifted["session"]["id"], "native-tool-images-session");
    assert_eq!(lifted["model_group"], "NativeImages");
    task.abort();
}

#[tokio::test]
async fn non_openai_pre_call_bridges_agent_message_handoff_before_dispatch() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            Json(json!({
                "id": "resp-agent-pre-call",
                "object": "response",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "ok"}]
                }]
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: PreCallAgent\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let plaintext = "Run a shell command to compute the digest.";
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "PreCallAgent",
            "request_id": "agent-pre-call-1",
            "metadata": {"session_id": "agent-pre-call-session"},
            "litellm_metadata": {"marker": "kept"},
            "input": [
                {
                    "type": "agent_message",
                    "id": "agent_plaintext",
                    "author": "/root",
                    "recipient": "/root/child",
                    "content": [
                        {
                            "type": "input_text",
                            "text": "Message Type: NEW_TASK\nTask name: /root/child\nSender: /root\nPayload:\n"
                        },
                        {"type": "encrypted_content", "encrypted_content": plaintext}
                    ]
                },
                {
                    "type": "agent_message",
                    "id": "agent_ciphertext",
                    "content": [{"type": "encrypted_content", "encrypted_content": "gAAAAABopaque"}]
                },
                {"type": "message", "role": "user", "content": "hello"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(upstream["input"].as_array().unwrap().len(), 2);
    let converted = &upstream["input"][0];
    assert_eq!(converted["type"], "message");
    assert_eq!(converted["role"], "user");
    assert_eq!(converted["id"], "agent_plaintext");
    assert!(converted.get("author").is_none());
    assert!(
        converted["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Task name: /root/child")
    );
    assert_eq!(
        converted["content"][1],
        json!({"type": "input_text", "text": plaintext})
    );
    assert!(!upstream.to_string().contains("gAAAAABopaque"));
    assert_eq!(
        upstream["input"][1],
        json!({"type": "message", "role": "user", "content": "hello"})
    );
    assert!(upstream.get("litellm_metadata").is_none());
    let traces = route_trace_records(&server);
    let bridged = traces
        .iter()
        .find(|record| record["event"] == "agent_message_items_bridged")
        .unwrap_or_else(|| panic!("{traces:#?}"));
    assert_eq!(bridged["converted"], 1);
    assert_eq!(bridged["dropped_empty"], 1);
    assert_eq!(bridged["dropped_encrypted_parts"], 1);
    assert_eq!(bridged["request_id"], "agent-pre-call-1");
    assert_eq!(bridged["session"]["id"], "agent-pre-call-session");
    assert_eq!(bridged["model_group"], "PreCallAgent");
    task.abort();
}

#[tokio::test]
async fn non_openai_pre_call_records_descendant_final_authors_in_stats() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            Json(json!({
                "id": "resp-agent-final",
                "object": "response",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "ok"}]
                }]
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: PreCallFinal\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b2c3d4e5, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "PreCallFinal",
            "input": [{
                "type": "agent_message",
                "id": "amsg_audit_final",
                "author": "/root/audit",
                "recipient": "/root",
                "content": [{
                    "type": "input_text",
                    "text": "Message Type: FINAL_ANSWER\nTask name: /root\nSender: /root/audit\nPayload:\nAudit complete."
                }]
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(upstream["input"][0]["type"], "message");
    assert!(upstream.get("litellm_metadata").is_none());
    task.abort();
}

#[tokio::test]
async fn dsh_plaintext_messages_content_is_restored_before_dispatch() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            Json(json!({
                "id": "msg_dsh",
                "type": "message",
                "role": "assistant",
                "model": "dsh-test",
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: DshPlaintext\n",
            "    litellm_params: {{model: anthropic/dsh-test, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: d5e6f7a8, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "DshPlaintext",
            "max_tokens": 32,
            "messages": [{
                "role": "user",
                "content": [
                    {
                        "type": "encrypted_content",
                        "encrypted_content": "Perform a web search for the query: OpenAI"
                    },
                    {
                        "type": "encrypted_content",
                        "encrypted_content": "gAAAAABopaque"
                    }
                ]
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        upstream["messages"][0]["content"][0],
        json!({"type": "text", "text": "Perform a web search for the query: OpenAI"})
    );
    assert_eq!(
        upstream["messages"][0]["content"][1]["type"],
        "encrypted_content"
    );
    assert_eq!(
        upstream["messages"][0]["content"][1]["encrypted_content"],
        "gAAAAABopaque"
    );
    task.abort();
}

fn pre_call_response_ok() -> axum::response::Response {
    Json(json!({
        "id": "resp-pre-call",
        "object": "response",
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "ok"}]
        }]
    }))
    .into_response()
}

#[tokio::test]
async fn cached_codex_tool_outputs_survive_signature_replay_and_chat_conversion() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            if uri.path().ends_with("/chat/completions") {
                answer()
            } else {
                pre_call_response_ok()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n\
         - model_name: Native\n  litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n  model_info: {{id: 1a2b3c4d, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n\
         - model_name: Chat\n  litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n  model_info: {{id: 2a2b3c4d, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    ));
    let output =
        json!([{"type":"input_text","text":"first"},{"type":"input_text","text":"second"}]);
    let mut body = json!({
        "model":"Native", "prompt_cache_key":"thread",
        "tools":[{"type":"function","name":"wait"}],
        "input":[
            {"type":"function_call","call_id":"c","name":"wait","arguments":"{}"},
            {"type":"function_call_output","call_id":"c","output":output}
        ]
    });
    let post = |body: &Value| {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("x-codex-turn-metadata", r#"{"request_kind":"turn"}"#)
            .json(body)
            .send()
    };
    assert_eq!(post(&body).await.unwrap().status(), StatusCode::OK);
    let mut bridge = body.clone();
    bridge["model"] = json!("Chat");
    let signed = json!({"type":"reasoning","id":"r","encrypted_content":"opaque"});
    body["input"].as_array_mut().unwrap().push(signed.clone());
    assert_eq!(post(&body).await.unwrap().status(), StatusCode::OK);
    assert_eq!(post(&bridge).await.unwrap().status(), StatusCode::OK);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0]["input"][1]["output"], output);
    let mut replay = seen[0]["input"].clone();
    replay.as_array_mut().unwrap().push(signed);
    assert_eq!(seen[1]["input"], replay);
    let tool = seen[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|msg| msg["role"] == "tool")
        .unwrap();
    assert_eq!(tool["content"], "first\nsecond");
    task.abort();
}

#[tokio::test]
async fn codex_pre_call_repairs_function_arguments_and_flattens_tool_output_text() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            pre_call_response_ok()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: PreCallRepair\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 1a2b3c4d, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model": "PreCallRepair",
        "metadata": {"trace_note": "kept"},
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "input": [
            {"type": "reasoning", "encrypted_content": "signed"},
            {"type": "function_call", "call_id": "c1", "name": "exec", "arguments": "{cmd:'x'}"},
            {"type": "function_call_output", "call_id": "c1", "output": [
                {"type": "input_text", "text": "a"}, {"type": "input_text", "text": "b"}
            ]}
        ]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("x-codex-turn-metadata", "{}")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(upstream["input"][1]["arguments"], "{\"cmd\":\"x\"}");
    assert_eq!(upstream["input"][2]["output"], "a\nb");
    assert!(upstream.get("tool_choice").is_none());
    assert!(upstream.get("parallel_tool_calls").is_none());
    assert!(upstream.get("metadata").is_none());
    assert!(upstream.get("litellm_metadata").is_none());

    // Without Codex client evidence the argument repair does not run; the
    // compact metadata still moves to the internal channel.
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(upstream["input"][1]["arguments"], "{cmd:'x'}");
    assert_eq!(upstream["input"][2]["output"].as_array().unwrap().len(), 2);
    task.abort();
}

#[tokio::test]
async fn codex_pre_call_emits_replayed_reasoning_placeholders_trace() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            pre_call_response_ok()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: PreCallPlaceholder\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 2b3c4d5e, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "PreCallPlaceholder",
            "input": [
                {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "<thinking>draft</thinking>answer"}
                ]},
                {"type": "reasoning", "summary": [
                    {"type": "summary_text", "text": "[reasoning unavailable][reasoning unavailable]\n\nNext"}
                ]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(upstream["input"][0]["content"][0]["text"], "draftanswer");
    assert_eq!(upstream["input"][1]["summary"][0]["text"], "Next");
    let traces = route_trace_records(&server);
    let trace = traces
        .iter()
        .find(|record| record["event"] == "codex_replayed_reasoning_placeholders_removed")
        .unwrap_or_else(|| panic!("{traces:#?}"));
    assert_eq!(trace["changed_items"], 2);
    assert_eq!(trace["changed_parts"], 2);
    task.abort();
}

#[tokio::test]
async fn codex_openrouter_pre_call_injects_native_web_search_and_strips_internal_keys() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            pre_call_response_ok()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: OpenRouterSearch\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 3c4d5e6f, provider: openrouter, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, supports_responses_function_tools: true}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("x-codex-turn-metadata", "{}")
        .json(&json!({
            "model": "OpenRouterSearch",
            "_young_router_test_key": "must-not-reach-upstream",
            "input": [{"role": "user", "content": "current news?"}],
            "tools": [{"type": "web_search"}],
            "web_search_options": {"search_context_size": "high"},
            "tool_choice": {"type": "web_search"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        upstream["tools"],
        json!([{"type": "openrouter:web_search"}])
    );
    assert_eq!(
        upstream["tool_choice"],
        json!({"type": "openrouter:web_search"})
    );
    assert!(upstream.get("web_search_options").is_none());
    assert!(upstream.get("litellm_metadata").is_none());
    assert!(upstream.get("_young_router_test_key").is_none());
    task.abort();
}

#[tokio::test]
async fn streamed_responses_request_negotiates_plaintext_headers() {
    use axum::{extract::State, http::HeaderMap};
    let seen = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
    let captured = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            move |State(seen): State<Arc<Mutex<Vec<HeaderMap>>>>, headers: HeaderMap| async move {
                seen.lock().unwrap().push(headers);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_hdr\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n",
                )
                    .into_response()
            },
        )
        .with_state(captured);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: HeaderParity\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("accept-encoding", "gzip")
        .json(&json!({
            "model": "HeaderParity",
            "input": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();
    let headers = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        headers.get("accept-encoding").and_then(|v| v.to_str().ok()),
        Some("identity")
    );
    assert_eq!(
        headers.get("accept").and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );

    // A buffered client still negotiates SSE when the gateway collects the stream.
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("accept-encoding", "gzip")
        .json(&json!({"model":"HeaderParity","input":"hi","stream":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap()["id"], "resp_hdr");
    let headers = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(headers["accept-encoding"], "identity");
    assert_eq!(headers["accept"], "text/event-stream");

    // A buffered same-wire request keeps the client's negotiation.
    let server = Server::start_with_env(
        &raw,
        &[(
            "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING".into(),
            "false".into(),
        )],
    );
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("accept-encoding", "gzip")
        .json(&json!({
            "model": "HeaderParity",
            "input": [{"role": "user", "content": "hi"}],
            "stream": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let headers = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        headers.get("accept-encoding").and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    task.abort();
}

#[tokio::test]
async fn codex_compaction_responses_headers_come_from_client_metadata() {
    use axum::{extract::State, http::HeaderMap};
    let seen = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
    let captured = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            move |State(seen): State<Arc<Mutex<Vec<HeaderMap>>>>, headers: HeaderMap| async move {
                seen.lock().unwrap().push(headers);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_comp\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n",
                )
                    .into_response()
            },
        )
        .with_state(captured);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: CompactionHeaders\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b2c3d4e5, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "CompactionHeaders",
            "stream": true,
            "client_metadata": {
                "session_id": "thread-hdr-1",
                "thread_id": "thread-hdr-1",
                "x-codex-turn-metadata": "{\"request_kind\":\"compaction\"}",
                "x-codex-window-id": "thread-hdr-1:7"
            },
            "input": [{"role": "user", "content": "Create a compact handoff summary for resuming this Codex session."}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();
    let headers = seen.lock().unwrap().last().cloned().unwrap();
    for (name, value) in [
        ("session-id", "thread-hdr-1"),
        ("thread-id", "thread-hdr-1"),
        ("x-client-request-id", "thread-hdr-1"),
        ("x-codex-window-id", "thread-hdr-1:7"),
        ("x-codex-beta-features", "remote_compaction_v2"),
        ("accept", "text/event-stream"),
        ("accept-encoding", "identity"),
    ] {
        assert_eq!(
            headers.get(name).and_then(|v| v.to_str().ok()),
            Some(value),
            "{name}"
        );
    }
    assert_eq!(
        headers
            .get("x-codex-turn-metadata")
            .and_then(|v| v.to_str().ok()),
        Some("{\"request_kind\":\"compaction\"}")
    );
    task.abort();
}

#[tokio::test]
async fn responses_session_headers_are_aliased_to_the_underscore_spelling() {
    use axum::{extract::State, http::HeaderMap};
    let seen = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
    let captured = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            move |State(seen): State<Arc<Mutex<Vec<HeaderMap>>>>, headers: HeaderMap| async move {
                seen.lock().unwrap().push(headers);
                Json(json!({
                    "id": "resp_session",
                    "object": "response",
                    "status": "completed",
                    "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}]
                }))
            },
        )
        .with_state(captured);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: HeaderAlias\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c3d4e5f6, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("session-id", "sess-A")
        .header("x-client-request-id", "req-B")
        .json(&json!({
            "model": "HeaderAlias",
            "input": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();
    let headers = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        headers.get("session_id").and_then(|v| v.to_str().ok()),
        Some("sess-A")
    );
    assert_eq!(
        headers
            .get("x-client-request-id")
            .and_then(|v| v.to_str().ok()),
        Some("req-B")
    );
    assert!(headers.get("x-codex-beta-features").is_none());
    task.abort();
}

#[tokio::test]
async fn rejected_signed_reasoning_is_not_replayed_to_the_same_deployment() {
    use axum::extract::State;
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            move |State(seen): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                let call = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(body);
                    seen.len()
                };
                if call == 1 {
                    Json(json!({
                        "id": "resp_rej",
                        "object": "response",
                        "status": "completed",
                        "output": [
                            {"type": "reasoning", "id": "rs_new", "encrypted_content": "opaque-new"},
                            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}
                        ],
                        "input_transformations": [
                            {"type": "reasoning", "id": "rs_old", "action": "removed", "reason": "organization_mismatch"}
                        ]
                    }))
                    .into_response()
                } else {
                    Json(json!({
                        "id": "resp_rej2",
                        "object": "response",
                        "status": "completed",
                        "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}]
                    }))
                    .into_response()
                }
            },
        )
        .with_state(captured);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: RejectedReasoning\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: d4e5f6a7, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model": "RejectedReasoning",
        "input": [
            {"type": "reasoning", "id": "rs_old", "encrypted_content": "opaque-old"},
            {"type": "message", "role": "user", "content": "hi"}
        ]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("session-id", "rejected-reasoning-session")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let first = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(first["input"][0]["id"], "rs_old");

    let state = server
        .dir
        .path()
        .join(".litellm-runtime/session-deployment-affinity.json");
    let document = runtime_document(&state);
    assert_eq!(
        document["session=rejected-reasoning-session model=RejectedReasoning"]["rejected_by_deployment"],
        json!({"d4e5f6a7": ["rs_old"]})
    );

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("session-id", "rejected-reasoning-session")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let second = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(second["input"].as_array().unwrap().len(), 1);
    assert_eq!(second["input"][0]["role"], "user");
    let traces = route_trace_records(&server);
    let skipped = traces
        .iter()
        .find(|record| record["event"] == "responses_rejected_reasoning_skipped")
        .unwrap_or_else(|| panic!("{traces:#?}"));
    assert_eq!(skipped["count"], 1);
    assert_eq!(skipped["deployment_id"], "d4e5f6a7");
    task.abort();
}

#[tokio::test]
async fn native_responses_generates_a_stable_cache_key_and_lifts_additional_tools() {
    use axum::extract::State;
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        axum::routing::post(|State(capture): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
            capture.lock().unwrap().push(body);
            Json(json!({
                "id": "resp_native_lift",
                "object": "response",
                "status": "completed",
                "output": [{"type":"message","role":"assistant","id":"m1","content":[{"type":"output_text","text":"done"}]}]
            }))
        }),
    ).with_state(capture);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: NativeLift\n",
            "    litellm_params: {{model: openai/native, api_key: k, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: c1d2e3f4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let first_input = json!([
        {"type":"additional_tools","tools":[{"type":"function","name":"extra_lookup","parameters":{"type":"object"}}]},
        {"role":"user","content":"find it"}
    ]);
    for input in [
        first_input.clone(),
        json!([
            {"type":"additional_tools","tools":[{"type":"function","name":"extra_lookup","parameters":{"type":"object"}}]},
            {"role":"user","content":"find it"},
            {"role":"assistant","content":"done"},
            {"role":"user","content":"find more"}
        ]),
    ] {
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"NativeLift","input":input}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            response.text().await.unwrap()
        );
    }
    for body in [
        json!({
            "model":"NativeLift",
            "prompt_cache_key":"client-owned-key",
            "input":first_input.clone()
        }),
        json!({
            "model":"NativeLift",
            "previous_response_id":"resp_previous",
            "input":[{"role":"user","content":"continue"}]
        }),
    ] {
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            response.text().await.unwrap()
        );
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4, "{seen:?}");
    let body = &seen[0];
    assert_eq!(body["tools"][0]["name"], "extra_lookup", "{body}");
    assert_eq!(body["tools"][0]["type"], "function", "{body}");
    assert!(
        body["prompt_cache_key"]
            .as_str()
            .unwrap()
            .starts_with("yrpc_")
    );
    assert_eq!(body["prompt_cache_key"], seen[1]["prompt_cache_key"]);
    assert_eq!(seen[2]["prompt_cache_key"], "client-owned-key");
    assert!(seen[3].get("prompt_cache_key").is_none(), "{}", seen[3]);
    let input_types: Vec<&str> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["type"].as_str())
        .collect();
    assert!(!input_types.contains(&"additional_tools"), "{body}");
    task.abort();
}

#[tokio::test]
async fn anthropic_bridge_declares_provider_web_search_tool_upstream() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push((uri.path().to_string(), body));
            Json(json!({
                "id": "msg_search",
                "type": "message",
                "role": "assistant",
                "model": "claude-demo",
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: AnthropicBridge\n",
            "    litellm_params: {{model: anthropic/claude-demo, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: e6f7a8b9, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "AnthropicBridge",
            "input": "Find the weather today",
            "tools": [{
                "type": "namespace", "name": "web",
                "tools": [{"type": "function", "name": "search", "parameters": {"type": "object"}}]
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let seen = seen.lock().unwrap();
    let (path, body) = seen.last().expect("anthropic upstream call");
    let _ = path;
    assert!(
        body.get("_young_router_upstream_url_surface").is_none(),
        "{body}"
    );
    assert!(body.get("web_search_options").is_none(), "{body}");
    let tools = body["tools"].as_array().expect("upstream tools");
    assert!(
        tools
            .iter()
            .any(|tool| tool["type"] == "web_search_20250305"),
        "expected native web_search_20250305 tool, got {tools:#?}"
    );
    task.abort();
}

#[tokio::test]
async fn anthropic_bridge_does_not_duplicate_a_client_web_search_function() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            Json(json!({
                "id": "msg_search",
                "type": "message",
                "role": "assistant",
                "model": "claude-demo",
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: AnthropicBridge\n",
            "    litellm_params: {{model: anthropic/claude-demo, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: e6f7a8b9, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "AnthropicBridge",
            "input": "Search for the weather",
            "tools": [{
                "type": "function",
                "name": "web_search",
                "description": "Search the web",
                "parameters": {"type": "object", "properties": {}}
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let seen = seen.lock().unwrap();
    let body = seen.last().expect("anthropic upstream call");
    assert!(body.get("web_search_options").is_none(), "{body}");
    let tools = body["tools"].as_array().expect("upstream tools");
    let matching: Vec<_> = tools
        .iter()
        .filter(|tool| tool["name"] == "web_search")
        .collect();
    assert_eq!(matching.len(), 1, "{tools:#?}");
    assert_eq!(matching[0]["input_schema"]["type"], "object", "{tools:#?}");
    task.abort();
}
