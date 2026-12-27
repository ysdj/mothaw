use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn route_trace_records(server: &Server) -> Vec<Value> {
    std::fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

fn replay_request(session: &str) -> Value {
    json!({
        "model": "Deep",
        "max_tokens": 64,
        "request_id": "req-thinking-block-replay",
        "client_metadata": {"session_id": session},
        "messages": [
            {"role": "user", "content": "list files"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "shell", "input": {}}]}
        ]
    })
}

fn replay_config(addr: std::net::SocketAddr) -> String {
    format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Deep\n   litellm_params: {{model: deepseek-v4,api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: anthropic, provider: deepseek}}\nproviders:\n  deepseek: {{api_base: http://{addr}}}\n"
    )
}

#[tokio::test]
async fn thinking_block_replay_traces_start_recorded_and_applied() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let router = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            let repaired = body["messages"][1]["content"][0]["type"] == "thinking";
            if repaired {
                Json(json!({"id":"msg-ok","type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}))
                    .into_response()
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"type":"invalid_request_error","message":"The `content[].thinking` in the thinking mode must be passed back to the API."}})),
                )
                    .into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&replay_config(addr));

    let first = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&replay_request("learn"))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let traces = route_trace_records(&server);
    let start = traces
        .iter()
        .find(|row| row["event"] == "thinking_block_replay_start")
        .expect("missing thinking_block_replay_start");
    assert_eq!(start["request_id"], "req-thinking-block-replay");
    assert_eq!(start["session"]["id"], "learn");
    assert_eq!(start["model_group"], "Deep");
    assert_eq!(
        start["body"],
        json!({"assistant_messages":1,"tool_turns":1,"tool_turns_without_thinking":0})
    );
    assert_eq!(start["exception"]["status_code"], 400);
    let deployment_id = start["deployment_id"].as_str().unwrap();
    let recorded = traces
        .iter()
        .find(|row| row["event"] == "thinking_block_replay_recorded")
        .expect("missing thinking_block_replay_recorded");
    assert_eq!(recorded["status"], "required");
    assert_eq!(recorded["ttl_seconds"], 43200.0);
    assert_eq!(
        recorded["cache_key"],
        format!("session:learn:route:{deployment_id}")
    );
    assert!(
        !traces
            .iter()
            .any(|row| row["event"] == "thinking_block_replay_applied")
    );

    let second = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&replay_request("learn"))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let traces = route_trace_records(&server);
    let applied = traces
        .iter()
        .find(|row| row["event"] == "thinking_block_replay_applied")
        .expect("missing thinking_block_replay_applied");
    assert_eq!(applied["deployment_id"], deployment_id);
    assert_eq!(
        traces
            .iter()
            .filter(|row| row["event"] == "thinking_block_replay_start")
            .count(),
        1
    );
    task.abort();
}

#[tokio::test]
async fn thinking_block_replay_second_refusal_records_declined_and_error_trace() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let router = Router::new().fallback(move |Json(_body): Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"type":"invalid_request_error","message":"content[].thinking must be passed back to the API"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&replay_config(addr));

    let first = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&replay_request("reject"))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 400);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let traces = route_trace_records(&server);
    let error = traces
        .iter()
        .find(|row| row["event"] == "thinking_block_replay_error")
        .expect("missing thinking_block_replay_error");
    assert_eq!(error["exception"]["status_code"], 400);
    assert_eq!(
        error["body"],
        json!({"assistant_messages":1,"tool_turns":1,"tool_turns_without_thinking":0})
    );
    assert_eq!(
        error["body_shape"]["shapes"]["assistant:thinking+tool_use"],
        1
    );
    assert_eq!(error["body_shape"]["positions"]["1"], 1);
    assert!(error["body_shape"]["samples"].is_array());
    let recorded = traces
        .iter()
        .find(|row| row["event"] == "thinking_block_replay_recorded")
        .expect("missing declined record");
    assert_eq!(recorded["status"], "declined");
    assert_eq!(recorded["ttl_seconds"], 600.0);

    let second = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&replay_request("reject"))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 400);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    task.abort();
}

#[tokio::test]
async fn thinking_block_replay_capture_hook_writes_only_the_refused_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().fallback(move |Json(body): Json<Value>| async move {
        let repaired = body["messages"][1]["content"][0]["type"] == "thinking";
        if repaired {
            Json(json!({"id":"msg-ok","type":"message","role":"assistant","content":[{"type":"text","text":"ok"}]}))
                .into_response()
        } else {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"content[].thinking must be passed back to the API"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let capture = tempfile::tempdir().unwrap();
    let capture_path = capture.path().join("capture.json");
    let server = Server::start_with_env(
        &replay_config(addr),
        &[(
            "YOUNG_ROUTER_CAPTURE_ANTHROPIC_BODY".to_owned(),
            capture_path.to_string_lossy().into_owned(),
        )],
    );
    let _ = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&replay_request("capture"))
        .send()
        .await
        .unwrap();
    let captured: Value =
        serde_json::from_str(&std::fs::read_to_string(&capture_path).unwrap()).unwrap();
    assert_eq!(
        captured["body"]["messages"][1]["content"][0]["type"],
        "thinking"
    );
    assert!(
        captured["refusal"]
            .as_str()
            .unwrap()
            .contains("content[].thinking")
    );
    assert_eq!(captured["body"]["model"], "deepseek-v4");
    task.abort();
}
