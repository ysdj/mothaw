use super::*;
use axum::{Json, Router, http::Uri, response::IntoResponse};
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn stream_upstream_only_and_return_one_complete_json_object() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let seen = observed.clone();
        async move {
            seen.lock().unwrap().push(body.clone());
            if body["stream"] != true {
                return Json(json!({"id":"whole", "choices":[{"message":{"role":"assistant","content":"whole"},"finish_reason":"stop"}]})).into_response();
            }
            let mut events = match uri.path().rsplit('/').next().unwrap() {
                "messages" => vec![
                    json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","usage":{"input_tokens":12},"content":[]}}),
                    json!({"type":"ping"}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"abc"}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"xyz"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tool_1","name":"act","input":{}}}),
                    json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"n\":"}}),
                    json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"2}"}}),
                    json!({"type":"content_block_stop","index":1}),
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":15}}),
                    json!({"type":"message_stop"}),
                ],
                "responses" => vec![
                    json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
                    json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],"usage":{"output_tokens":2}}}),
                ],
                _ => vec![
                    json!({"id":"chat_1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"ok","tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"act","arguments":"{"}}]}}]}),
                    json!({"id":"chat_1","choices":[{"index":0,"delta":{"content":"!","tool_calls":[{"index":0,"function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}]}),
                    json!({"id":"chat_1","choices":[],"usage":{"completion_tokens":2}}),
                ]
            };
            if body["max_tokens"] == 17 {
                events.pop();
            }
            let mut output = events.iter().map(|e| format!("data: {e}\r\n\r\n")).collect::<String>();
            if uri.path().ends_with("/completions") {
                output.push_str("data: [DONE]\n\n");
            }
            ([("content-type", "text/event-stream")], output).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for enabled in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = "general_settings: {master_key: client}\nmodel_list:\n".to_owned();
        for (idx, (name, protocol, surface)) in [
            ("claude-opus-5-6", "anthropic", "anthropic"),
            ("gpt-test", "openai", "openai/chat"),
            ("gpt-resp", "openai", "openai/responses"),
        ]
        .iter()
        .enumerate()
        {
            cfg += &format!(
                "  - model_name: {name}\n    litellm_params: {{model: {protocol}/{name}, api_key: test, api_base: http://{addr}}}\n    model_info: {{id: a1b2c3d{idx}, upstream_url_surface: {surface}, upstream_protocol_mode: fixed}}\n"
            );
        }
        fs::write(dir.path().join("router.yaml"), cfg).unwrap();
        if !enabled {
            fs::write(
                dir.path().join("runtime-settings.env"),
                "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING=false\n",
            )
            .unwrap();
        }
        let server = Server::launch(dir);
        for (path, model) in [
            ("chat/completions", "gpt-test"),
            ("messages", "claude-opus-5-6"),
            ("responses", "gpt-resp"),
        ] {
            let mut payload = if path == "responses" {
                json!({"input":"test"})
            } else {
                json!({"stream":false,"messages":[{"role":"user","content":"test"}], "max_tokens":100})
            };
            payload["model"] = json!(model);
            let send = |payload: &Value| {
                server
                    .http
                    .post(format!("{}/v1/{path}", server.base))
                    .bearer_auth("client")
                    .json(payload)
                    .send()
            };
            let result = send(&payload).await.unwrap();
            let calls = std::mem::take(&mut *seen.lock().unwrap());
            assert_eq!(calls.len(), 1, "{path}");
            assert_eq!(calls[0]["stream"] == true, enabled, "{path}");
            assert_eq!(result.status(), 200, "{path}");
            assert!(
                result.headers()["content-type"]
                    .to_str()
                    .unwrap()
                    .contains("application/json")
            );
            let body: Value = result.json().await.unwrap();
            let rows = super::logs::request_records(&server);
            let row = rows.last().unwrap();
            assert_eq!(row["status"], "success", "{path}");
            assert_eq!(row["stream"], false, "{path}");
            assert_eq!(row["upstream_stream"], enabled, "{path}");
            assert_eq!(row["upstream_format"], if enabled { "sse" } else { "json" });
            if enabled && path == "messages" {
                assert!(row["time_to_first_token_ms"].is_number());
                assert!(rows.iter().any(|r| r["request_id"] == row["request_id"]
                    && r["status"] == "stream"
                    && r["upstream_format"] == "sse"));
            }
            if !enabled {
                assert_eq!(body["id"], "whole");
                continue;
            }
            match path {
                "messages" => {
                    assert_eq!(body["content"][0]["thinking"], "abc");
                    assert_eq!(body["content"][0]["signature"], "xyz");
                    assert_eq!(body["content"][1]["input"]["n"], 2);
                    assert_eq!(body["usage"]["input_tokens"], 12);
                    assert_eq!(body["usage"]["output_tokens"], 15);
                    assert_eq!(body["stop_reason"], "tool_use");
                    payload["max_tokens"] = json!(17);
                    let failure = send(&payload).await.unwrap();
                    assert_eq!(failure.status(), 502);
                    seen.lock().unwrap().clear();
                }
                "responses" => {
                    assert_eq!(body["status"], "completed");
                    assert_eq!(body["output"][0]["content"][0]["text"], "ok");
                }
                _ => {
                    assert_eq!(calls[0]["stream_options"]["include_usage"], true);
                    assert_eq!(body["choices"][0]["message"]["content"], "ok!");
                    assert_eq!(
                        body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
                        "{}"
                    );
                    assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
                    assert_eq!(body["usage"]["completion_tokens"], 2);
                }
            }
        }
    }
    task.abort();
}
