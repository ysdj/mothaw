use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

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
