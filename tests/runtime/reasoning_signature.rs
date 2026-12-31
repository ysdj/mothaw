use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

pub(super) fn retry_state_server(doc: Value, extra: &[(String, String)]) -> Server {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), doc.to_string()).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY=0\n",
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
            "YOUNG_ROUTER_SAME_DEPLOYMENT_RETRIES=0\n",
            "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING=0\n",
        ),
    )
    .unwrap();
    Server::launch_with(dir, "300", extra)
}

pub(super) fn retry_state_reply(
    responses: bool,
    stream: bool,
    text: &str,
) -> axum::response::Response {
    if !stream {
        return if responses {
            response_ok(text)
        } else {
            Json(
                json!({"id":"chat_retry_state","object":"chat.completion","choices":[
                    {"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}
                ]}),
            )
            .into_response()
        };
    }
    let events = if responses {
        let response = json!({"id":"resp_retry_state","object":"response","status":"completed",
            "output":[{"id":"msg_retry_state","type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":text,"annotations":[]}]}]});
        [
            json!({"type":"response.created","response":{"id":"resp_retry_state","object":"response","status":"in_progress","output":[]}}),
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"msg_retry_state","delta":text}),
            json!({"type":"response.completed","response":response}),
        ].iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect::<String>()
    } else {
        let opening = json!({"id":"chat_retry_state","object":"chat.completion.chunk","choices":[
            {"index":0,"delta":{"role":"assistant","content":text},"finish_reason":null}]});
        let terminal = json!({"id":"chat_retry_state","object":"chat.completion.chunk","choices":[
            {"index":0,"delta":{},"finish_reason":"stop"}]});
        format!("data: {opening}\n\ndata: {terminal}\n\ndata: [DONE]\n\n")
    };
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        events,
    )
        .into_response()
}

pub(super) async fn retry_state_assert_reply(
    response: reqwest::Response,
    stream: bool,
    winner: &str,
) {
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "synthetic reply status");
    if !stream {
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["status"], "completed");
        assert_eq!(reply["output"][0]["content"][0]["text"], winner);
        return;
    }
    let events: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|line| *line != "[DONE]")
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let terminals: Vec<_> = events
        .iter()
        .filter(|event| {
            matches!(
                event["type"].as_str(),
                Some("response.completed" | "response.failed")
            )
        })
        .collect();
    assert_eq!(terminals.len(), 1, "exactly one protocol terminal event");
    assert_eq!(terminals[0]["type"], "response.completed");
    assert_eq!(terminals[0]["response"]["status"], "completed");
    assert_eq!(
        terminals[0]["response"]["output"][0]["content"][0]["text"],
        winner
    );
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    assert!(!events.iter().any(|event| event["type"] == "error"));
    let visible: String = events
        .iter()
        .filter(|event| event["type"] == "response.output_text.delta")
        .filter_map(|event| event["delta"].as_str())
        .collect();
    assert_eq!(visible, winner);
}

pub(super) async fn retry_state_assert_attempts(
    server: &Server,
    expected: &[(&str, &str)],
    expected_sends: usize,
    winner: &str,
    winner_wire: &str,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let rows = super::logs::request_records(server);
        let pending: Vec<_> = rows
            .iter()
            .filter(|row| row["status"] == "pending")
            .collect();
        let terminal: Vec<_> = rows
            .iter()
            .filter(|row| {
                matches!(
                    row["status"].as_str(),
                    Some("success" | "failure" | "aborted")
                )
            })
            .collect();
        if terminal.len() == expected.len() {
            assert_eq!(
                pending.len(),
                expected_sends,
                "one pending log per upstream send"
            );
            let actual: Vec<_> = terminal
                .iter()
                .map(|row| {
                    (
                        row["deployment_id"].as_str().unwrap(),
                        row["status"].as_str().unwrap(),
                    )
                })
                .collect();
            assert_eq!(actual, expected, "final attempt ownership");
            assert_eq!(terminal.last().unwrap()["deployment_id"], winner);
            assert_eq!(terminal.last().unwrap()["upstream_surface"], winner_wire);
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "terminal attempt count: {} expected {}",
            terminal.len(),
            expected.len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

fn retry_state_error(status: StatusCode, message: &str) -> axum::response::Response {
    (
        status,
        Json(json!({"error":{"type":"invalid_request_error","message":message}})),
    )
        .into_response()
}

fn retry_state_history() -> Value {
    json!({"model":"RetryState","request_id":"retry-state-first",
    "tools":[{"type":"function","name":"first","parameters":{"type":"object","properties":{}}},
        {"type":"function","name":"second","parameters":{"type":"object","properties":{}}}],
    "input":[
        {"type":"message","role":"user","content":"synthetic start"},
        {"type":"reasoning","id":"rs_synthetic","summary":[],"encrypted_content":"synthetic-cipher"},
        {"type":"message","role":"assistant","content":"synthetic plan"},
        {"type":"function_call","call_id":"call_synthetic","name":"first","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_synthetic","output":"synthetic result"},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"synthetic continue"},
            {"type":"encrypted_content","encrypted_content":"synthetic-part"}]}
    ]})
}

fn retry_state_assert_shape(body: &Value, responses: bool, model: &str) {
    assert_eq!(body["model"], model);
    assert_eq!(body.get("input").is_some(), responses);
    assert_eq!(body.get("messages").is_some(), !responses);
    let names: Vec<_> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            if responses {
                assert!(tool.get("function").is_none());
                tool["name"].as_str().unwrap()
            } else {
                assert!(tool.get("name").is_none());
                tool["function"]["name"].as_str().unwrap()
            }
        })
        .collect();
    assert_eq!(names, ["first", "second"]);
    let history = if responses {
        &body["input"]
    } else {
        &body["messages"]
    };
    let order: Vec<_> = history
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] != "reasoning")
        .map(|item| {
            if responses && item["type"] == "function_call" {
                "call"
            } else if responses && item["type"] == "function_call_output" {
                "tool"
            } else if !responses && item["tool_calls"].is_array() {
                "call"
            } else {
                item["role"].as_str().unwrap()
            }
        })
        .collect();
    assert_eq!(order, ["user", "assistant", "call", "tool", "user"]);
}

#[tokio::test]
async fn retry_state_cached_reasoning_repair_survives_peer_handoff() {
    fn has_replay(body: &Value) -> bool {
        if let Some(items) = body["input"].as_array() {
            items.iter().any(|item| {
                item["type"] == "reasoning"
                    && item["content"][0]["type"] == "reasoning_text"
                    && item["content"][0]["text"]
                        .as_str()
                        .is_some_and(|text| !text.is_empty())
            })
        } else {
            body["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["tool_calls"].is_array() && message["reasoning_content"].is_string()
                })
            })
        }
    }

    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: axum::http::Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let primary = path.starts_with("/a/");
            let repaired = has_replay(&body);
            let stream = body["stream"] == true;
            let send = {
                let mut calls = capture.lock().unwrap();
                calls.push((path, body));
                calls.len()
            };
            if !repaired {
                return retry_state_error(
                    if primary {
                        StatusCode::BAD_REQUEST
                    } else {
                        StatusCode::UNPROCESSABLE_ENTITY
                    },
                    "The reasoning_text in the thinking mode must be passed back to the API.",
                );
            }
            if primary && send > 2 {
                return retry_state_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "synthetic upstream unavailable",
                );
            }
            retry_state_reply(
                primary,
                stream,
                if primary {
                    "primary warm-up"
                } else {
                    "peer winner"
                },
            )
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = retry_state_server(
        json!({"general_settings":{"master_key":"client"},"model_list":[
            {"model_name":"RetryState","litellm_params":{"model":"openai/actual-a","api_key":"synthetic-a",
                "api_base":format!("http://{addr}/a/v1"),"order":0},
                "model_info":{"id":"a1111111","upstream_url_surface":"openai/responses","upstream_protocol_mode":"fixed"}},
            {"model_name":"RetryState","litellm_params":{"model":"openai/actual-b","api_key":"synthetic-b",
                "api_base":format!("http://{addr}/b/v1"),"order":1},
                "model_info":{"id":"b2222222","upstream_url_surface":"openai/chat","upstream_protocol_mode":"fixed"}}
        ]}),
        &[],
    );
    // Learn A's repair through its actual retry; no seeded state or opaque history.
    let mut body = retry_state_history();
    body["input"].as_array_mut().unwrap().remove(1);
    body["input"][4]["content"] = json!("synthetic continue");
    let post = |body: &Value| {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(body)
            .send()
    };
    retry_state_assert_reply(post(&body).await.unwrap(), false, "primary warm-up").await;
    let state_path = server
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    let cache = runtime_document(&state_path)["reasoning_text_replay"].clone();
    assert_eq!(cache["id:a1111111:responses"]["status"], "required");

    body["request_id"] = json!("retry-state-cached-handoff");
    body["stream"] = json!(true);
    let response = post(&body).await.unwrap();
    let calls = seen.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/a/v1/responses",
            "/a/v1/responses",
            "/a/v1/responses",
            "/b/v1/chat/completions"
        ]
    );
    for (_, sent) in &calls[..3] {
        retry_state_assert_shape(sent, true, "actual-a");
    }
    retry_state_assert_shape(&calls[3].1, false, "actual-b");
    assert!(!has_replay(&calls[0].1));
    assert!(has_replay(&calls[1].1), "the warm-up retry must repair A");
    assert!(
        has_replay(&calls[2].1),
        "the next request must hit A's cache"
    );
    assert!(
        has_replay(&calls[3].1),
        "B's first Chat request must inherit the repair"
    );
    retry_state_assert_reply(response, true, "peer winner").await;
    retry_state_assert_attempts(
        &server,
        &[
            ("a1111111", "success"),
            ("a1111111", "failure"),
            ("b2222222", "success"),
        ],
        4,
        "b2222222",
        "chat",
    )
    .await;
    assert_eq!(
        runtime_document(&state_path)["reasoning_text_replay"],
        cache,
        "a portable repair must not teach B or refresh A's requirement"
    );
    task.abort();
}

#[tokio::test]
async fn retry_state_encrypted_503_handoff_keeps_portable_history() {
    retry_state_encrypted_handoff(true, false).await;
}

#[tokio::test]
async fn retry_state_encrypted_503_handoff_retranslates_chat() {
    retry_state_encrypted_handoff(false, false).await;
}

#[tokio::test]
async fn retry_state_encrypted_503_handoff_streams_one_terminal() {
    retry_state_encrypted_handoff(true, true).await;
}

async fn retry_state_encrypted_handoff(peer_responses: bool, stream: bool) {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: axum::http::Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            capture.lock().unwrap().push((path.clone(), body.clone()));
            if body.to_string().contains("encrypted_content") {
                return retry_state_error(
                    StatusCode::BAD_REQUEST,
                    "Encrypted content is tied to the organization that created it.",
                );
            }
            if path.starts_with("/a/") {
                return retry_state_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "synthetic repaired route unavailable",
                );
            }
            retry_state_reply(
                peer_responses,
                body["stream"] == true,
                "peer encrypted winner",
            )
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = retry_state_server(
        json!({"general_settings":{"master_key":"client"},"model_list":[
            {"model_name":"RetryState","litellm_params":{"model":"openai/actual-a","api_key":"synthetic-a",
                "api_base":format!("http://{addr}/a/v1"),"order":0},
                "model_info":{"id":"a1111111","upstream_url_surface":"openai/responses","upstream_protocol_mode":"fixed"}},
            {"model_name":"RetryState","litellm_params":{"model":"openai/actual-b","api_key":"synthetic-b",
                "api_base":format!("http://{addr}/b/v1"),"order":1},
                "model_info":{"id":"b2222222","upstream_url_surface":if peer_responses {"openai/responses"} else {"openai/chat"},"upstream_protocol_mode":"fixed"}}
        ]}),
        &[],
    );
    let mut body = retry_state_history();
    body["stream"] = json!(stream);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    // Inspect the actual recipient even when the final response failed.
    let calls = seen.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/a/v1/responses",
            "/a/v1/responses",
            if peer_responses {
                "/b/v1/responses"
            } else {
                "/b/v1/chat/completions"
            }
        ]
    );
    for (index, (_, sent)) in calls.iter().enumerate() {
        retry_state_assert_shape(
            sent,
            index < 2 || peer_responses,
            if index < 2 { "actual-a" } else { "actual-b" },
        );
        assert_eq!(
            sent.to_string().contains("encrypted_content"),
            index == 0,
            "ciphertext must stay stripped after an ordinary handoff"
        );
    }
    retry_state_assert_reply(response, stream, "peer encrypted winner").await;
    retry_state_assert_attempts(
        &server,
        &[("a1111111", "failure"), ("b2222222", "success")],
        3,
        "b2222222",
        if peer_responses { "responses" } else { "chat" },
    )
    .await;
    let traces = super::responses_request::route_trace_records(&server);
    assert_eq!(
        traces
            .iter()
            .filter(|row| row["event"] == "responses_encrypted_replay_stripped")
            .count(),
        1
    );
    if peer_responses {
        let mut second = body.clone();
        second["_target_order"] = json!(1);
        second["request_id"] = json!("retry-state-encrypted-second");
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&second)
            .send()
            .await
            .unwrap();
        retry_state_assert_reply(response, stream, "peer encrypted winner").await;
        let calls = seen.lock().unwrap().clone();
        assert_eq!(
            calls.len(),
            5,
            "repair intent must not mutate the next request"
        );
        assert!(calls[3].1.to_string().contains("encrypted_content"));
        assert!(!calls[4].1.to_string().contains("encrypted_content"));
        retry_state_assert_shape(&calls[3].1, true, "actual-b");
        retry_state_assert_shape(&calls[4].1, true, "actual-b");
    }
    task.abort();
}

#[tokio::test]
async fn retry_state_reasoning_contract_handoff_reapplies_to_chat_messages() {
    retry_state_reasoning_handoff(false, false).await;
}

#[tokio::test]
async fn retry_state_reasoning_503_handoff_reapplies_to_chat_messages() {
    retry_state_reasoning_handoff(true, false).await;
}

#[tokio::test]
async fn retry_state_reasoning_contract_handoff_streams_one_terminal() {
    retry_state_reasoning_handoff(false, true).await;
}

async fn retry_state_reasoning_handoff(ordinary_failure: bool, stream: bool) {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: axum::http::Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let peer_attempt = {
                let mut calls = capture.lock().unwrap();
                calls.push((path.clone(), body.clone()));
                calls.iter().filter(|(path, _)| path.starts_with("/b/")).count()
            };
            let repaired = body["messages"].as_array().is_some_and(|messages| messages.iter()
                .filter(|message| message["role"] == "assistant")
                .all(|message| message["reasoning_content"].is_string()));
            if path.starts_with("/a/") && repaired && ordinary_failure {
                return retry_state_error(StatusCode::SERVICE_UNAVAILABLE, "synthetic repaired route unavailable");
            }
            if path.starts_with("/a/") || !repaired {
                return retry_state_error(StatusCode::BAD_REQUEST, if path.starts_with("/b/") && peer_attempt == 1 {
                    "portable reasoning repair missing at peer"
                } else {
                    "The reasoning_text in the thinking mode must be passed back as reasoning_content."
                });
            }
            retry_state_reply(false, body["stream"] == true, "peer reasoning winner")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = retry_state_server(
        json!({"general_settings":{"master_key":"client"},"model_list":[
            {"model_name":"RetryState","litellm_params":{"model":"openai/deepseek-a","api_key":"synthetic-a",
                "api_base":format!("http://{addr}/a/v1"),"order":0},
                "model_info":{"id":"a1111111","upstream_url_surface":"openai/chat","upstream_protocol_mode":"fixed"}},
            {"model_name":"RetryState","litellm_params":{"model":"openai/deepseek-b","api_key":"synthetic-b",
                "api_base":format!("http://{addr}/b/v1"),"order":1},
                "model_info":{"id":"b2222222","upstream_url_surface":"openai/chat","upstream_protocol_mode":"fixed"}}
        ]}),
        &[],
    );
    let mut body = retry_state_history();
    // This case is about reasoning replay, not encrypted replay.
    body["input"].as_array_mut().unwrap().remove(1);
    body["input"][4]["content"] = json!("synthetic continue");
    body["stream"] = json!(stream);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    let calls = seen.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/a/v1/chat/completions",
            "/a/v1/chat/completions",
            "/b/v1/chat/completions"
        ]
    );
    for (index, (_, sent)) in calls.iter().enumerate() {
        retry_state_assert_shape(
            sent,
            false,
            if index < 2 {
                "deepseek-a"
            } else {
                "deepseek-b"
            },
        );
        for message in sent["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "assistant")
        {
            assert_eq!(
                message.get("reasoning_content").is_some(),
                index != 0,
                "repair the selected Chat messages, not discarded Responses reasoning items"
            );
        }
    }
    retry_state_assert_reply(response, stream, "peer reasoning winner").await;
    retry_state_assert_attempts(
        &server,
        &[("a1111111", "failure"), ("b2222222", "success")],
        3,
        "b2222222",
        "chat",
    )
    .await;
    let cooldown = server
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    assert!(
        runtime_document(&cooldown)["reasoning_text_replay"]
            .as_object()
            .is_none_or(|entries| entries.is_empty()),
        "portable repairs alone are not evidence that a destination requires them"
    );
    assert!(
        !super::responses_request::route_trace_records(&server)
            .iter()
            .any(|row| row["event"] == "responses_reasoning_text_replay_recorded")
    );
    let mut second = body.clone();
    second["_target_order"] = json!(1);
    second["request_id"] = json!("retry-state-reasoning-second");
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&second)
        .send()
        .await
        .unwrap();
    retry_state_assert_reply(response, stream, "peer reasoning winner").await;
    {
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 5);
        assert!(
            calls[3].1["messages"][1].get("reasoning_content").is_none(),
            "new request starts unchanged"
        );
        assert_eq!(calls[4].1["messages"][1]["reasoning_content"], "");
    }
    let doc = runtime_document(&cooldown);
    let entries = doc["reasoning_text_replay"].as_object().unwrap();
    assert_eq!(
        entries.keys().map(String::as_str).collect::<Vec<_>>(),
        ["id:b2222222:chat"]
    );
    second["request_id"] = json!("retry-state-reasoning-cached");
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&second)
        .send()
        .await
        .unwrap();
    retry_state_assert_reply(response, stream, "peer reasoning winner").await;
    {
        let calls = seen.lock().unwrap();
        assert_eq!(
            calls.len(),
            6,
            "only the peer's own successful repair teaches its cache"
        );
        retry_state_assert_shape(&calls[5].1, false, "deepseek-b");
        assert_eq!(calls[5].1["messages"][1]["reasoning_content"], "");
    }
    let traces = super::responses_request::route_trace_records(&server);
    assert_eq!(
        traces
            .iter()
            .filter(
                |row| row["event"] == "responses_reasoning_text_replay_start"
                    && row["deployment_id"] == "a1111111"
            )
            .count(),
        1
    );
    assert_eq!(
        traces
            .iter()
            .filter(
                |row| row["event"] == "responses_reasoning_text_replay_start"
                    && row["deployment_id"] == "b2222222"
            )
            .count(),
        1
    );
    assert!(traces.iter().filter(|row| row["event"] == "responses_reasoning_text_replay_recorded")
        .all(|row| row["deployment_id"] == "b2222222" && row["cache_key"] == "id:b2222222:chat"));
    task.abort();
}

#[tokio::test]
async fn retry_state_reasoning_wire_change_does_not_learn_an_unrelated_wire() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: axum::http::Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let count = {
                let mut calls = capture.lock().unwrap();
                calls.push((path.clone(), body.clone()));
                calls.len()
            };
            if path.ends_with("/responses") {
                return if body["input"].as_array().unwrap().iter().any(|item| item["type"] == "reasoning") {
                    retry_state_error(StatusCode::NOT_FOUND, "Not Found")
                } else {
                    retry_state_error(StatusCode::BAD_REQUEST,
                        "The reasoning_text in the thinking mode must be passed back as reasoning_content.")
                };
            }
            let repaired = body["messages"].as_array().unwrap().iter()
                .filter(|message| message["role"] == "assistant")
                .all(|message| message["reasoning_content"].is_string());
            if !repaired {
                return retry_state_error(StatusCode::BAD_REQUEST, if count == 3 {
                    "portable reasoning repair missing after wire change"
                } else {
                    "The reasoning_text in the thinking mode must be passed back as reasoning_content."
                });
            }
            retry_state_reply(false, false, "wire reasoning winner")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = retry_state_server(
        json!({"general_settings":{"master_key":"client"}, "model_list":[
            {"model_name":"RetryState", "litellm_params":{"model":"openai/deepseek-a","api_key":"synthetic-a",
                "api_base":format!("http://{addr}/a/v1")}, "model_info":{"id":"a1111111",
                    "upstream_url_surface":"openai/chat", "upstream_protocol_mode":"fallback"}}
        ]}),
        &[],
    );
    let mut body = retry_state_history();
    body["input"].as_array_mut().unwrap().remove(1);
    body["input"][4]["content"] = json!("synthetic continue");
    let post = || {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&body)
            .send()
    };
    let response = post().await.unwrap();
    {
        let calls = seen.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            [
                "/a/v1/responses",
                "/a/v1/responses",
                "/a/v1/chat/completions"
            ]
        );
        retry_state_assert_shape(&calls[0].1, true, "deepseek-a");
        retry_state_assert_shape(&calls[1].1, true, "deepseek-a");
        retry_state_assert_shape(&calls[2].1, false, "deepseek-a");
        assert!(
            calls[0].1["input"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["type"] != "reasoning")
        );
        assert!(
            calls[1].1["input"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["type"] == "reasoning")
        );
        assert_eq!(
            calls[2].1["messages"][1]["reasoning_content"], "",
            "wire changes must replay the operation after target translation"
        );
    }
    retry_state_assert_reply(response, false, "wire reasoning winner").await;
    retry_state_assert_attempts(
        &server,
        &[("a1111111", "failure"), ("a1111111", "success")],
        3,
        "a1111111",
        "chat",
    )
    .await;
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    assert!(
        runtime_document(&path)["reasoning_text_replay"]
            .as_object()
            .is_none_or(|entries| entries.is_empty()),
        "a Responses retry cannot teach the succeeding Chat wire"
    );
    retry_state_assert_reply(post().await.unwrap(), false, "wire reasoning winner").await;
    let doc = runtime_document(&path);
    assert_eq!(
        doc["reasoning_text_replay"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["id:a1111111:chat"]
    );
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 5);
    assert!(calls[3].1["messages"][1].get("reasoning_content").is_none());
    assert_eq!(calls[4].1["messages"][1]["reasoning_content"], "");
    task.abort();
}

#[tokio::test]
async fn retry_state_signature_503_handoff_keeps_repair_without_learning_peer() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: axum::http::Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            capture.lock().unwrap().push((path.clone(), body.clone()));
            if body["messages"][1]["content"][0]["signature"] != "" {
                return retry_state_error(
                    StatusCode::BAD_REQUEST,
                    "synthetic invalid thinking signature",
                );
            }
            if path.starts_with("/a/") {
                return retry_state_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "synthetic repaired route unavailable",
                );
            }
            message_ok()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = retry_state_server(
        json!({"general_settings":{"master_key":"client"},"model_list":[
            {"model_name":"RetryState","litellm_params":{"model":"anthropic/synthetic-a","api_key":"synthetic-a","api_base":format!("http://{addr}/a/v1"),"order":0},
                "model_info":{"id":"a1111111","upstream_url_surface":"anthropic","upstream_protocol_mode":"fixed"}},
            {"model_name":"RetryState","litellm_params":{"model":"anthropic/synthetic-b","api_key":"synthetic-b","api_base":format!("http://{addr}/b/v1"),"order":1},
                "model_info":{"id":"b2222222","upstream_url_surface":"anthropic","upstream_protocol_mode":"fixed"}}
        ]}),
        &[],
    );
    let body = json!({"model":"RetryState","max_tokens":64,"metadata":{"session_id":"synthetic-signature-handoff"},
        "messages":[{"role":"user","content":"synthetic start"},{"role":"assistant","content":[
            {"type":"thinking","thinking":"synthetic reasoning","signature":"synthetic-signature"},
            {"type":"tool_use","id":"call_synthetic","name":"first","input":{}}]}]});
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    let calls = seen.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        ["/a/v1/messages", "/a/v1/messages", "/b/v1/messages"]
    );
    assert_eq!(
        calls
            .iter()
            .map(|(_, body)| body["messages"][1]["content"][0]["signature"]
                .as_str()
                .unwrap())
            .collect::<Vec<_>>(),
        ["synthetic-signature", "", ""],
        "signature repair must survive an ordinary handoff"
    );
    for (index, (_, sent)) in calls.iter().enumerate() {
        assert_eq!(
            sent["model"],
            if index < 2 {
                "synthetic-a"
            } else {
                "synthetic-b"
            }
        );
        assert!(sent.get("input").is_none());
        assert_eq!(sent["messages"][1]["content"][1]["name"], "first");
        assert_eq!(
            sent["messages"][1]["content"][0]["thinking"],
            "synthetic reasoning"
        );
    }
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["content"][0]["text"],
        "ok"
    );
    retry_state_assert_attempts(
        &server,
        &[("a1111111", "failure"), ("b2222222", "success")],
        3,
        "b2222222",
        "messages",
    )
    .await;
    let doc = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert!(
        doc["thinking_signature_replay"]
            .as_object()
            .is_none_or(|entries| entries.keys().all(|key| !key.contains("b2222222"))),
        "do not teach an unrelated peer to blank signatures"
    );
    assert!(
        !super::responses_request::route_trace_records(&server)
            .iter()
            .any(|row| row["event"] == "thinking_signature_replay_recorded"
                && row["deployment_id"] == "b2222222")
    );
    task.abort();
}

#[tokio::test]
async fn retry_state_agent_503_handoff_keeps_portable_items() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: axum::http::Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            capture.lock().unwrap().push((path.clone(), body.clone()));
            if body["input"][1]["type"] == "agent_message" {
                return retry_state_error(
                    StatusCode::BAD_REQUEST,
                    "request field input must be a string",
                );
            }
            if path.starts_with("/a/") {
                return retry_state_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "synthetic repaired route unavailable",
                );
            }
            response_ok("peer agent winner")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    // The existing local proxy fixture preserves the OpenAI-host item until refusal.
    // Every upstream connection goes to this ephemeral localhost listener.
    let server = retry_state_server(
        json!({"general_settings":{"master_key":"client"},"model_list":[
            {"model_name":"RetryState","litellm_params":{"model":"openai/actual-a","api_key":"synthetic-a","api_base":"http://api.openai.com/a/v1","order":0},
                "model_info":{"id":"a1111111","upstream_url_surface":"openai/responses","upstream_protocol_mode":"fixed"}},
            {"model_name":"RetryState","litellm_params":{"model":"openai/actual-b","api_key":"synthetic-b","api_base":"http://api.openai.com/b/v1","order":1},
                "model_info":{"id":"b2222222","upstream_url_surface":"openai/responses","upstream_protocol_mode":"fixed"}}
        ]}),
        &[
            ("LITELLM_USE_SYSTEM_PROXIES".into(), "1".into()),
            ("HTTP_PROXY".into(), format!("http://{addr}")),
            ("http_proxy".into(), format!("http://{addr}")),
            ("NO_PROXY".into(), "127.0.0.1,localhost".into()),
            ("no_proxy".into(), "127.0.0.1,localhost".into()),
        ],
    );
    let body = json!({"model":"RetryState","input":[{"role":"user","content":"synthetic start"},
        {"type":"agent_message","id":"synthetic_agent","content":[{"type":"input_text","text":"synthetic agent result"}]},
        {"role":"user","content":"synthetic continue"}]});
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    let calls = seen.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        ["/a/v1/responses", "/a/v1/responses", "/b/v1/responses"]
    );
    assert_eq!(
        calls
            .iter()
            .map(|(_, body)| body["input"][1]["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["agent_message", "message", "message"],
        "agent repair must survive an ordinary handoff"
    );
    for (index, (_, sent)) in calls.iter().enumerate() {
        assert_eq!(
            sent["model"],
            if index < 2 { "actual-a" } else { "actual-b" }
        );
        assert!(sent.get("messages").is_none());
        assert_eq!(sent["input"].as_array().unwrap().len(), 3);
        assert_eq!(
            sent["input"][1]["content"][0]["text"],
            "synthetic agent result"
        );
    }
    retry_state_assert_reply(response, false, "peer agent winner").await;
    retry_state_assert_attempts(
        &server,
        &[("a1111111", "failure"), ("b2222222", "success")],
        3,
        "b2222222",
        "responses",
    )
    .await;
    task.abort();
}

fn response_ok(text: &str) -> axum::response::Response {
    Json(json!({
        "id":"resp_ok",
        "object":"response",
        "status":"completed",
        "output":[{
            "id":"msg_ok",
            "type":"message",
            "role":"assistant",
            "content":[{"type":"output_text","text":text}]
        }]
    }))
    .into_response()
}

#[tokio::test]
async fn reasoning_text_replay_retries_same_route_then_remembers_route_and_wire() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upstream_seen = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = upstream_seen.clone();
        async move {
            seen.lock().unwrap().push(body.clone());
            let repaired = body["input"][1]["content"]
                .as_array()
                .is_some_and(|parts| {
                    parts.iter().any(|part| {
                        part.get("type").and_then(Value::as_str) == Some("reasoning_text")
                            && part
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|text| !text.trim().is_empty())
                    })
                });
            if repaired {
                response_ok("ok")
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error":{
                            "type":"invalid_request_error",
                            "message":"The reasoning_text in the thinking mode must be passed back to the API."
                        }
                    })),
                )
                    .into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Replay\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model":"Replay",
        "request_id":"req-reasoning",
        "metadata":{"session_id":"session-reasoning"},
        "input":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"ls"}]},
            {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"},
            {"type":"function_call","call_id":"call_1","name":"ls","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_1","output":"a.txt"}
        ]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let traces: Vec<Value> = std::fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect();
    let start = traces
        .iter()
        .find(|row| row["event"] == "responses_reasoning_text_replay_start")
        .unwrap();
    assert_eq!(start["request_id"], "req-reasoning");
    assert_eq!(start["session"]["id"], "session-reasoning");
    assert_eq!(start["model_group"], "Replay");
    assert_eq!(start["exception"]["reason"], "other");
    assert_eq!(start["exception"]["recovery_policy"], "recovery");
    let recorded = traces
        .iter()
        .find(|row| row["event"] == "responses_reasoning_text_replay_recorded")
        .unwrap();
    assert_eq!(recorded["request_id"], "req-reasoning");
    assert!(
        recorded["cache_key"]
            .as_str()
            .unwrap()
            .contains(":responses")
    );
    assert!(recorded["expires_at"].as_f64().unwrap() > recorded["ttl_seconds"].as_f64().unwrap());
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0]["input"][1]["content"].is_null(), "{}", seen[0]);
        assert_eq!(seen[1]["input"][1]["content"][0]["type"], "reasoning_text");
        assert_eq!(
            seen[1]["input"][1]["content"][0]["text"],
            "[reasoning text unavailable]"
        );
        assert_eq!(seen[1]["input"][1]["encrypted_content"], "opaque");
    }
    let doc = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert!(
        doc["reasoning_text_replay"]["id:a1b2c3d4:responses"].is_object(),
        "{doc}"
    );
    assert!(
        doc["reasoning_text_replay"]
            .get("id:a1b2c3d4:chat")
            .is_none()
    );

    let second = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2]["input"][1]["content"][0]["type"], "reasoning_text");
    task.abort();
}

fn message_ok() -> axum::response::Response {
    Json(json!({
        "id":"msg_ok","type":"message","role":"assistant",
        "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"
    }))
    .into_response()
}

#[tokio::test]
async fn blanked_thinking_signature_retries_once_and_is_scoped_to_session_and_route() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let upstream_seen = seen.clone();
    let upstream_calls = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = upstream_seen.clone();
        let calls = upstream_calls.clone();
        async move {
            // `_with_internal_litellm_metadata` moves the caller's metadata
            // into the internal litellm_metadata channel before dispatch.
            let session = body["metadata"]["session_id"]
                .as_str()
                .or_else(|| body["litellm_metadata"]["session_id"].as_str())
                .unwrap_or("")
                .to_owned();
            let signature = body["messages"][1]["content"][0]["signature"]
                .as_str()
                .unwrap_or("missing")
                .to_owned();
            seen.lock().unwrap().push((session, json!(signature)));
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error":{"type":"upstream_error","message":"Upstream request failed after retries"}})),
                )
                    .into_response();
            }
            message_ok()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Signed\n   litellm_params: {{model: anthropic/claude-fable-5-2, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: b2c3d4e5, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model":"Signed","max_tokens":64,"request_id":"req-signature",
        "metadata":{"session_id":"sess-a"},
        "messages":[
            {"role":"user","content":"hi"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"hmm","signature":"sig-from-elsewhere"},
                {"type":"tool_use","id":"t1","name":"Bash","input":{}}
            ]}
        ]
    });
    let first = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let traces: Vec<Value> = std::fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect();
    let start = traces
        .iter()
        .find(|row| row["event"] == "thinking_signature_replay_start")
        .unwrap();
    assert_eq!(start["request_id"], "req-signature");
    assert_eq!(start["session"]["id"], "sess-a");
    assert_eq!(start["exception"]["status_code"], 502);
    let recorded = traces
        .iter()
        .find(|row| row["event"] == "thinking_signature_replay_recorded")
        .unwrap();
    assert_eq!(recorded["status"], "unsigned");
    assert!(recorded["expires_at"].as_f64().unwrap() > recorded["ttl_seconds"].as_f64().unwrap());
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].1, "sig-from-elsewhere");
        assert_eq!(seen[1].1, "");
    }
    let doc = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert!(
        doc["thinking_signature_replay"]
            .as_object()
            .is_some_and(|entries| entries
                .keys()
                .any(|key| key.contains("sess-a") && key.contains("b2c3d4e5"))),
        "{doc}"
    );

    let second = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[2].1, "");
    }

    let mut other = body.clone();
    other["metadata"]["session_id"] = json!("sess-b");
    let third = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&other)
        .send()
        .await
        .unwrap();
    assert_eq!(third.status(), 200);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[3].1, "sig-from-elsewhere");
    task.abort();
}

#[tokio::test]
async fn a_route_that_refuses_the_blanked_signature_is_not_retried_again() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upstream_seen = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = upstream_seen.clone();
        async move {
            seen.lock().unwrap().push(body);
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error":{"type":"upstream_error","message":"Upstream request failed after retries"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Declined\n   litellm_params: {{model: anthropic/claude-fable-5-2, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: c3d4e5f6, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model":"Declined","max_tokens":64,
        "metadata":{"session_id":"sess-declined"},
        "messages":[
            {"role":"user","content":"hi"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"hmm","signature":"sig-from-elsewhere"},
                {"type":"tool_use","id":"t1","name":"Bash","input":{}}
            ]}
        ]
    });
    let first = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(!first.status().is_success());
    assert_eq!(
        seen.lock()
            .unwrap()
            .as_slice()
            .iter()
            .map(|b| b["messages"][1]["content"][0]["signature"]
                .as_str()
                .unwrap()
                .to_owned())
            .collect::<Vec<_>>(),
        ["sig-from-elsewhere", ""]
    );
    let second = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(!second.status().is_success());
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(
        seen[2]["messages"][1]["content"][0]["signature"],
        "sig-from-elsewhere"
    );
    task.abort();
}

#[tokio::test]
async fn an_encrypted_history_refusal_retries_the_same_route_without_ciphertext() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upstream_seen = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = upstream_seen.clone();
        async move {
            seen.lock().unwrap().push(body.clone());
            if body.to_string().contains("encrypted_content") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"type":"invalid_request_error","message":"Encrypted function output content could not be decrypted or decoded. Encrypted content is tied to the organization that created it."}})),
                )
                    .into_response();
            }
            response_ok("ok")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: EncryptedReplay\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: d4e5f6a7, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model":"EncryptedReplay",
        "input":[
            {"role":"user","content":"keep working"},
            {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"reading"}],"encrypted_content":"opaque"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"I will read it."}]},
            {"type":"agent_message","id":"msg_1","content":[{"type":"input_text","text":"subagent finished"},{"type":"encrypted_content","encrypted_content":"opaque"}]}
        ]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].to_string().contains("encrypted_content"));
    assert!(!seen[0].to_string().contains("encrypted_replay_stripped"));
    assert!(!seen[1].to_string().contains("encrypted_content"));
    assert_eq!(seen[1]["encrypted_replay_stripped"], true);
    assert_eq!(seen[1]["input"].as_array().unwrap().len(), 3);
    assert_eq!(seen[1]["input"][2]["type"], "message");
    assert_eq!(seen[1]["input"][2]["role"], "user");
    task.abort();
}

#[tokio::test]
async fn an_agent_message_shape_refusal_retries_as_a_user_message() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upstream_seen = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = upstream_seen.clone();
        async move {
            seen.lock().unwrap().push(body.clone());
            if body["input"][0]["type"] == "agent_message" {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"request field input must be a string","type":"invalid_request_error"}})),
                )
                    .into_response();
            }
            response_ok("ok")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    // An OpenAI-host route keeps the Beta item for the refusal-triggered
    // repair; a local HTTP proxy serves that hostname without real network.
    let raw = "general_settings: {master_key: client}\nmodel_list:\n - model_name: AgentMessage\n   litellm_params: {model: openai/actual, api_key: k, api_base: http://api.openai.com/v1}\n   model_info: {id: e5f6a7b8, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}\n".to_owned();
    let server = Server::start_with_env(
        &raw,
        &[
            ("LITELLM_USE_SYSTEM_PROXIES".into(), "1".into()),
            ("HTTP_PROXY".into(), format!("http://{addr}")),
            ("http_proxy".into(), format!("http://{addr}")),
            ("NO_PROXY".into(), "127.0.0.1,localhost".into()),
            ("no_proxy".into(), "127.0.0.1,localhost".into()),
        ],
    );
    let body = json!({
        "model":"AgentMessage",
        "input":[{"type":"agent_message","id":"msg_task","content":[{"type":"input_text","text":"finish the task"}]}]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0]["input"][0]["type"], "agent_message");
    assert_eq!(seen[1]["input"][0]["type"], "message");
    assert_eq!(seen[1]["input"][0]["role"], "user");
    assert_eq!(seen[1]["input"][0]["content"][0]["text"], "finish the task");
    assert!(seen[1].get("litellm_metadata").is_none());
    task.abort();
}

#[tokio::test]
async fn encrypted_replay_exhaustion_advances_to_a_fallback_group() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let upstream_seen = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(
        move |uri: axum::http::Uri, Json(body): Json<Value>| {
            let seen = upstream_seen.clone();
            async move {
                seen.lock()
                    .unwrap()
                    .push((uri.path().to_owned(), body.clone()));
                if uri.path().starts_with("/peer/") {
                    return response_ok("peer answered");
                }
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"type":"invalid_request_error","message":"Encrypted function output content could not be decrypted or decoded. Encrypted content is tied to the organization that created it."}})),
                )
                    .into_response()
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nrouter_settings:\n  fallbacks:\n    - EncryptedReplay: [EncryptedPeer]\nmodel_list:\n - model_name: EncryptedReplay\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/main/v1}}\n   model_info: {{id: d4e5f6a7, order: 0, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: EncryptedPeer\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/peer/v1}}\n   model_info: {{id: e5f6a7b8, order: 1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model":"EncryptedReplay",
        "input":[
            {"role":"user","content":"keep working"},
            {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"}
        ]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("peer answered"));
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/main/v1/responses",
            "/main/v1/responses",
            "/peer/v1/responses"
        ]
    );
    assert!(seen[0].1.to_string().contains("encrypted_content"));
    assert!(!seen[1].1.to_string().contains("encrypted_content"));
    assert!(!seen[2].1.to_string().contains("encrypted_content"));
    task.abort();
}

#[tokio::test]
async fn agent_message_bridge_exhaustion_advances_to_a_fallback_group() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let upstream_seen = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(
        move |uri: axum::http::Uri, Json(body): Json<Value>| {
            let seen = upstream_seen.clone();
            async move {
                seen.lock()
                    .unwrap()
                    .push((uri.path().to_owned(), body.clone()));
                if uri.path().starts_with("/peer/") {
                    return response_ok("peer answered");
                }
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"type":"invalid_request_error","message":"request field input must be a string"}})),
                )
                    .into_response()
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    // The OpenAI-host routes keep the item so the refusal path is exercised;
    // the local proxy answers their api_base hostname without real network.
    let raw = "general_settings: {master_key: client}\nrouter_settings:\n  fallbacks:\n    - AgentMessage: [AgentMessagePeer]\nmodel_list:\n - model_name: AgentMessage\n   litellm_params: {model: openai/actual, api_key: k, api_base: http://api.openai.com/main/v1}\n   model_info: {id: f6a7b8c9, order: 0, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}\n - model_name: AgentMessagePeer\n   litellm_params: {model: openai/actual, api_key: k, api_base: http://api.openai.com/peer/v1}\n   model_info: {id: a7b8c9d0, order: 1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}\n".to_owned();
    let server = Server::start_with_env(
        &raw,
        &[
            ("LITELLM_USE_SYSTEM_PROXIES".into(), "1".into()),
            ("HTTP_PROXY".into(), format!("http://{addr}")),
            ("http_proxy".into(), format!("http://{addr}")),
            ("NO_PROXY".into(), "127.0.0.1,localhost".into()),
            ("no_proxy".into(), "127.0.0.1,localhost".into()),
        ],
    );
    let body = json!({
        "model":"AgentMessage",
        "input":[{"type":"agent_message","id":"msg_task","content":[{"type":"input_text","text":"finish the task"}]}]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("peer answered"));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].1["input"][0]["type"], "agent_message");
    assert_eq!(seen[1].1["input"][0]["type"], "message");
    assert_eq!(seen[2].1["input"][0]["type"], "message");
    assert_eq!(
        seen.iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/main/v1/responses",
            "/main/v1/responses",
            "/peer/v1/responses"
        ]
    );
    task.abort();
}

#[tokio::test]
async fn local_gateway_auth_rejection_does_not_start_thinking_signature_replay() {
    let calls = Arc::new(AtomicUsize::new(0));
    let upstream_calls = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let calls = upstream_calls.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"type":"no_db_connection","message":"No connected db."}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: LocalAuth\n   litellm_params: {{model: anthropic/claude-fable-5-2, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: b8c9d0e1, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model":"LocalAuth","max_tokens":64,"metadata":{"session_id":"sess-local-auth"},
        "messages":[
            {"role":"user","content":"hi"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"hmm","signature":"sig"},
                {"type":"tool_use","id":"t1","name":"Bash","input":{}}
            ]}
        ]
    });
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let traces: Vec<Value> = std::fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect();
    assert!(
        !traces
            .iter()
            .any(|row| row["event"] == "thinking_signature_replay_start")
    );
    task.abort();
}
