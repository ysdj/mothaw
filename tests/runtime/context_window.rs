use super::Server;
use serde_json::{Value, json};

#[tokio::test]
async fn codex_metadata_compaction_is_not_context_window_elided() {
    use axum::{Json, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send(body).unwrap();
            Json(json!({
                "id":"resp_compact","object":"response","created_at":1,"model":"test",
                "status":"completed","output":[{
                    "type":"message","id":"msg_1","role":"assistant",
                    "content":[{"type":"output_text","text":"summary"}]
                }],"usage":{"input_tokens":12,"output_tokens":2,"total_tokens":14}
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  p:\n    enabled: true\n    api_base: http://{addr}/v1\n    api_keys: [{{name: key, value: fixture}}]\nmodel_list:\n  - model_name: Compact\n    litellm_params: {{model: openai/test, api_base: http://{addr}/v1}}\n    model_info: {{id: a1b2c3d4, provider: p, upstream_url_surface: openai/responses, max_input_tokens: 600}}\n"
    );
    let server = Server::start(&config);
    let input = vec![
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"earlier request"}]}),
        json!({"type":"function_call","call_id":"call_1","name":"shell","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"call_1","output":"x".repeat(8_000)}),
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"summarize exactly"}]}),
    ];
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "Codex Desktop")
        .json(&json!({
            "model":"Compact",
            "client_metadata":{"x-codex-turn-metadata":"{\"request_kind\":\"compaction\"}"},
            "input":input
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let forwarded = rx.try_recv().unwrap();
    assert_eq!(forwarded["input"], json!(input));
    task.abort();
}

#[tokio::test]
async fn opaque_thinking_signature_does_not_evict_useful_tool_history() {
    use axum::{Json, Router, routing::post};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| async move {
            tx.send(body).unwrap();
            Json(json!({
                "id":"msg-ok","type":"message","role":"assistant",
                "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"
            }))
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  p: {{api_base: http://{addr}}}\nmodel_list:\n  - model_name: Trimmed\n    litellm_params: {{model: anthropic/test, api_base: http://{addr}}}\n    model_info: {{id: a1b2c3d4, provider: p, upstream_protocol_mode: fixed, upstream_url_surface: anthropic, max_input_tokens: 10000}}\n"
    );
    let server = Server::start(&config);
    let messages = vec![
        json!({"role":"user","content":"start"}),
        json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"Keep the verified result.","signature":"A".repeat(240_000)},
            {"type":"tool_use","id":"kept","name":"Read","input":{"path":"a"}}
        ]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"kept","content":"verified result ".repeat(100)}]}),
        json!({"role":"assistant","content":[{"type":"tool_use","id":"bulk","name":"Read","input":{"path":"b"}}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"bulk","content":"large old result ".repeat(10_000)}]}),
        json!({"role":"assistant","content":[{"type":"tool_use","id":"now","name":"Read","input":{"path":"c"}}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"now","content":"continue"}]}),
    ];
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Trimmed","messages":messages,"max_tokens":64}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["id"], "msg-ok");
    let forwarded = rx.try_recv().unwrap();
    assert!(rx.try_recv().is_err());
    let items = forwarded["messages"].as_array().unwrap();
    assert_eq!(items.len(), messages.len());
    for index in [0, 1, 2, 3, 5, 6] {
        assert!(items[index] == messages[index], "changed turn {index}");
    }
    assert!(
        items[4]["content"][0]["content"]
            .as_str()
            .unwrap()
            .contains("elided")
    );
    task.abort();
}

#[tokio::test]
async fn responses_replay_over_window_is_fitted_before_upstream() {
    use axum::{Json, Router, http::Uri, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send((uri.path().to_owned(), body)).unwrap();
            Json(json!({
                "id":"resp_1",
                "object":"response",
                "created_at":1,
                "model":"test",
                "status":"completed",
                "output":[{
                    "type":"message","id":"msg_1","role":"assistant",
                    "content":[{"type":"output_text","text":"ok"}]
                }],
                "usage":{
                    "input_tokens":300000,
                    "input_tokens_details":{"cached_tokens":250000},
                    "output_tokens":2,
                    "total_tokens":300002
                }
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  p:\n    enabled: true\n    api_base: http://{addr}/v1\n    api_keys:\n      - name: key\n        value: fixture\nmodel_list:\n  - model_name: Trimmed\n    litellm_params: {{model: openai/test, api_base: http://{addr}/v1}}\n    model_info: {{id: a1b2c3d4, provider: p, upstream_url_surface: openai/responses, max_input_tokens: 600}}\n"
    );
    let server = Server::start(&config);
    let input = vec![
        json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"be brief"}]}),
        json!({"type":"function_call","call_id":"call_1","name":"shell","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"call_1","output":"x".repeat(4000)}),
        json!({"type":"function_call","call_id":"call_2","name":"shell","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"call_2","output":"y".repeat(8000)}),
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"what changed?"}]}),
    ];
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "Codex Desktop")
        .json(&json!({"model":"Trimmed","input":input}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.unwrap();
    // The upstream reports an impossible input count. The compact, text-only
    // request supplies a Codex-specific upper bound; floor and bound then cap
    // input and cached prefix together so the client cannot compact against a
    // context it did not send.
    let usage = &answer["usage"];
    let bound = usage["input_tokens"].as_u64().unwrap();
    assert!(bound > 32768 && bound < 34000);
    assert_eq!(usage["input_tokens_details"]["cached_tokens"], bound);
    assert_eq!(usage["total_tokens"], bound + 2);
    let (path, forwarded) = rx.try_recv().unwrap();
    assert_eq!(path, "/v1/responses");
    let items = forwarded["input"].as_array().unwrap();
    assert_eq!(items.len(), input.len());
    for (index, item) in items.iter().enumerate() {
        if matches!(index, 2 | 4) {
            assert!(
                item["output"].as_str().unwrap().contains("elided"),
                "{item}"
            );
        }
    }
    assert_eq!(items.last().unwrap(), input.last().unwrap());

    let audit = server
        .ipc(
            &server.login_cookie().await,
            "logs",
            json!({"tab":"route-trace"}),
        )
        .await;
    let records = audit["result"]["log"]["records"].as_array().unwrap();
    assert!(records.iter().any(|row| {
        row["event"] == "codex_context_window_elided"
            && row["before"].as_u64().is_some()
            && row["after"].as_u64().is_some()
            && row["window"] == 600
            && row["image_pass"] == false
            && row["items_before"].as_u64().is_some()
    }));
    task.abort();
}

#[tokio::test]
async fn learned_accepted_size_shrinks_a_later_request_below_the_declared_window() {
    use axum::{Json, Router, http::Uri, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send((uri.path().to_owned(), body)).unwrap();
            Json(json!({
                "id":"resp_1","object":"response","created_at":1,"model":"test",
                "status":"completed","output":[{
                    "type":"message","id":"msg_1","role":"assistant",
                    "content":[{"type":"output_text","text":"ok"}]
                }],"usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  p:\n    enabled: true\n    api_base: http://{addr}/v1\n    api_keys:\n      - name: key\n        value: fixture\nmodel_list:\n  - model_name: Learned\n    litellm_params: {{model: openai/test, api_base: http://{addr}/v1}}\n    model_info: {{id: a1b2c3d4, provider: p, upstream_url_surface: openai/responses, max_input_tokens: 2000}}\n"
    );
    let server = Server::start(&config);
    let input = vec![
        json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"be brief"}]}),
        json!({"type":"function_call","call_id":"call_1","name":"shell","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"call_1","output":"alpha beta gamma delta ".repeat(1200)}),
        json!({"type":"function_call","call_id":"call_2","name":"shell","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"call_2","output":"one two three four ".repeat(1200)}),
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"what changed?"}]}),
    ];
    let first = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Learned","input":input}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let (_, forwarded_first) = rx.try_recv().unwrap();
    assert_ne!(forwarded_first["input"].as_array().unwrap(), &input);

    // The first successful response records the post-shrink size. This payload
    // sits below the declared window but above that learned budget; only the
    // learned cache can require it to be shortened.
    let mut second = forwarded_first.clone();
    second["model"] = json!("Learned");
    second["input"].as_array_mut().unwrap().push(json!({
        "type":"message","role":"user",
        "content":[{"type":"input_text","text":"one more small request"}]
    }));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&second)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let (_, forwarded_second) = rx.try_recv().unwrap();
    assert_ne!(forwarded_second["input"], second["input"]);
    task.abort();
}

#[tokio::test]
async fn streaming_response_usage_uses_the_measured_input_floor() {
    use axum::{
        Json, Router,
        http::Uri,
        response::{IntoResponse, Response},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| async move {
        assert_eq!(uri.path(), "/v1/responses");
        assert_eq!(body["stream"], true, "{body}");
        let created = json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress","output":[]}});
        let completed = json!({
            "type":"response.completed",
            "response":{
                "id":"resp_1",
                "status":"completed",
                "output":[{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],
                "usage":{
                    "input_tokens":1,
                    "input_tokens_details":{"cached_tokens":0},
                    "output_tokens":2,
                    "total_tokens":3
                }
            }
        });
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(format!(
                "event: response.created\ndata: {created}\n\nevent: response.completed\ndata: {completed}\n\n"
            ))
            .unwrap()
            .into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  p:\n    enabled: true\n    api_base: http://{addr}/v1\n    api_keys:\n      - name: key\n        value: fixture\nmodel_list:\n  - model_name: StreamTrimmed\n    litellm_params: {{model: openai/test, api_base: http://{addr}/v1}}\n    model_info: {{id: c1d2e3f4, provider: p, upstream_url_surface: openai/responses, max_input_tokens: 600}}\n"
    );
    let server = Server::start(&config);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"StreamTrimmed",
            "stream":true,
            "input":[
                {"type":"function_call","call_id":"call_1","name":"shell","arguments":"{}"},
                {"type":"function_call_output","call_id":"call_1","output":"alpha beta gamma delta ".repeat(2400)},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let terminal = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find(|value| value["type"] == "response.completed")
        .expect("completed event");
    let usage = &terminal["response"]["usage"];
    let input = usage["input_tokens"].as_u64().unwrap();
    assert!(input > 1, "usage floor was not applied: {usage}");
    assert_eq!(usage["total_tokens"], input + 2);
    assert!(
        usage["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap()
            <= input
    );
    task.abort();
}
