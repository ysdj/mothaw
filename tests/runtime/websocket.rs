use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message as WsMessage, client::IntoClientRequest},
};

fn ws_url(server: &Server, path: &str) -> String {
    format!("{}{}", server.base.replacen("http://", "ws://", 1), path)
}

async fn connect_with_auth(
    server: &Server,
    path: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let mut request = ws_url(server, path).into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", "Bearer client".parse().unwrap());
    let (socket, _) = connect_async(request).await.unwrap();
    socket
}

async fn next_json(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let WsMessage::Text(text) = message {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

#[tokio::test]
async fn responses_websocket_accepts_response_create_and_streams_events() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream_seen = seen.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let upstream_seen = upstream_seen.clone();
        async move {
            upstream_seen.lock().unwrap().push(body);
            let completed = json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_ws",
                    "object": "response",
                    "created_at": 1,
                    "status": "completed",
                    "model": "ws-upstream",
                    "output": [{
                        "id": "msg_ws",
                        "type": "message",
                        "status": "completed",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "hello over websocket", "annotations": []}]
                    }],
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                }
            });
            let body = format!("data: {}\n\ndata: [DONE]\n\n", completed);
            ([("content-type", "text/event-stream")], body).into_response()
        }
    });
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: WsDemo\n   litellm_params: {{model: openai/ws-upstream, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: d1e2f3a4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let mut socket = connect_with_auth(&server, "/v1/responses?model=WsDemo").await;
    socket
        .send(WsMessage::Text(
            json!({"type":"response.create","model":"WsDemo","input":"hello"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let event = next_json(&mut socket).await;
    assert_eq!(event["type"], "response.completed");
    assert_eq!(
        event["response"]["output"][0]["content"][0]["text"],
        "hello over websocket"
    );
    socket
        .send(WsMessage::Text(
            json!({"type":"response.create","model":"WsDemo","input":"again"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let second = next_json(&mut socket).await;
    assert_eq!(second["type"], "response.completed");
    {
        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0]["stream"], true);
        assert_eq!(captured[0]["model"], "ws-upstream");
        assert_eq!(captured[1]["input"], "again");
    }
    upstream_task.abort();
}

#[tokio::test]
async fn responses_websocket_previous_response_id_reconstructs_connection_history() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream_seen = seen.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let upstream_seen = upstream_seen.clone();
        async move {
            upstream_seen.lock().unwrap().push(body);
            let completed = json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_ws_history",
                    "object": "response",
                    "created_at": 1,
                    "status": "completed",
                    "model": "ws-history-upstream",
                    "output": [{
                        "id": "msg_history",
                        "type": "message",
                        "status": "completed",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "first answer", "annotations": []}]
                    }],
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                }
            });
            let body = format!("data: {}\n\ndata: [DONE]\n\n", completed);
            ([("content-type", "text/event-stream")], body).into_response()
        }
    });
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: WsHistory\n   litellm_params: {{model: openai/ws-history, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: f1e2f3a4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let mut socket = connect_with_auth(&server, "/v1/responses?model=WsHistory").await;
    socket
        .send(WsMessage::Text(
            json!({"type":"response.create","model":"WsHistory","input":"hello"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let first = next_json(&mut socket).await;
    assert_eq!(first["type"], "response.completed");
    socket
        .send(WsMessage::Text(
            json!({
                "type":"response.create",
                "model":"WsHistory",
                "previous_response_id":"resp_ws_history",
                "input":"follow up"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let second = next_json(&mut socket).await;
    assert_eq!(second["type"], "response.completed");
    socket
        .send(WsMessage::Text(
            json!({
                "type":"response.create",
                "model":"WsHistory",
                "previous_response_id":"resp_missing",
                "input":"after unknown"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let third = next_json(&mut socket).await;
    assert_eq!(third["type"], "response.completed");
    let captured = seen.lock().unwrap();
    assert_eq!(captured.len(), 3);
    assert!(captured[1].get("previous_response_id").is_none());
    assert_eq!(captured[2]["previous_response_id"], "resp_missing");
    assert_eq!(
        captured[1]["input"],
        json!([
            {
                "type":"message",
                "role":"user",
                "content":[{"type":"input_text","text":"hello"}]
            },
            {
                "type":"message",
                "role":"assistant",
                "content":[{"type":"output_text","text":"first answer"}]
            },
            {
                "type":"message",
                "role":"user",
                "content":[{"type":"input_text","text":"follow up"}]
            }
        ])
    );
    upstream_task.abort();
}

#[tokio::test]
async fn responses_websocket_emits_keepalive_during_a_silent_upstream_wait() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_millis(120)).await;
        let completed = json!({
            "type": "response.completed",
            "response": {
                "id": "resp_ws_keepalive",
                "object": "response",
                "created_at": 1,
                "status": "completed",
                "model": "ws-keepalive",
                "output": [{
                    "id": "msg_keepalive",
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "kept alive", "annotations": []}]
                }],
                "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
            }
        });
        let body = format!("data: {}\n\ndata: [DONE]\n\n", completed);
        ([("content-type", "text/event-stream")], body).into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: WsKeepalive\n   litellm_params: {{model: openai/ws-keepalive, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1e2f3a4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start_with_env(
        &raw,
        &[(
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0.02".into(),
        )],
    );
    let mut socket = connect_with_auth(&server, "/v1/responses?model=WsKeepalive").await;
    socket
        .send(WsMessage::Text(
            json!({"type":"response.create","model":"WsKeepalive","input":"hello"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let mut saw_keepalive = false;
    for _ in 0..20 {
        let event = next_json(&mut socket).await;
        if event["type"] == "response.metadata" {
            assert_eq!(event["metadata"]["phase"], "keepalive");
            saw_keepalive = true;
        } else {
            assert_eq!(event["type"], "response.completed", "{event}");
            break;
        }
    }
    assert!(saw_keepalive);
    task.abort();
}

#[tokio::test]
async fn responses_websocket_warmup_does_not_call_upstream() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            (StatusCode::INTERNAL_SERVER_ERROR, "must not be called").into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: WsWarm\n   litellm_params: {{model: openai/ws-warm, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: e1e2f3a4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let mut socket = connect_with_auth(&server, "/responses?model=WsWarm").await;
    socket
        .send(WsMessage::Text(
            json!({"type":"response.create","model":"WsWarm","generate":false})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let created = next_json(&mut socket).await;
    let completed = next_json(&mut socket).await;
    assert_eq!(created["type"], "response.created");
    assert_eq!(completed["type"], "response.completed");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    task.abort();
}

#[tokio::test]
async fn responses_websocket_rejects_invalid_first_frame_and_missing_model() {
    let server = Server::start("general_settings: {master_key: client}\nmodel_list: []\n");
    let mut socket = connect_with_auth(&server, "/v1/responses").await;
    socket
        .send(WsMessage::Text("not-json".into()))
        .await
        .unwrap();
    let error = next_json(&mut socket).await;
    assert_eq!(error["status"], 400);
    assert_eq!(
        error["error"]["message"],
        "First message is not valid JSON."
    );
    match socket.next().await.unwrap().unwrap() {
        WsMessage::Close(Some(frame)) => assert_eq!(u16::from(frame.code), 1008),
        other => panic!("expected close, got {other:?}"),
    }
    let mut socket = connect_with_auth(&server, "/v1/responses").await;
    socket
        .send(WsMessage::Text(
            json!({"type":"response.create","input":"hi"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let missing_model = next_json(&mut socket).await;
    assert!(
        missing_model["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("No model provided.")
    );
}

#[tokio::test]
async fn responses_websocket_echoes_first_requested_subprotocol() {
    let server = Server::start("general_settings: {master_key: client}\nmodel_list: []\n");
    let mut request = ws_url(&server, "/v1/responses")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("authorization", "Bearer client".parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "realtime, gap".parse().unwrap());
    let (_, response) = connect_async(request).await.unwrap();
    assert_eq!(
        response.headers().get("sec-websocket-protocol").unwrap(),
        "realtime"
    );
}

#[tokio::test]
async fn responses_websocket_enforces_configured_frame_limit() {
    let server = Server::start_with_env(
        "general_settings: {master_key: client}\nmodel_list: []\n",
        &[(
            "YOUNG_ROUTER_WEBSOCKET_MAX_FRAME_BYTES".into(),
            "1048576".into(),
        )],
    );
    let mut socket = connect_with_auth(&server, "/v1/responses?model=WsDemo").await;
    if socket
        .send(WsMessage::Text("x".repeat(1_048_600).into()))
        .await
        .is_ok()
    {
        let outcome = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap();
        let closed = match outcome {
            Some(Err(_)) | None => true,
            Some(Ok(WsMessage::Close(_))) => true,
            Some(Ok(_)) => false,
        };
        assert!(closed);
    }
}

#[tokio::test]
async fn responses_websocket_incomplete_history_drops_unanswered_call_ids() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let turn = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = seen.clone();
    let turn_count = turn.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let captured = captured.clone();
        let turn_count = turn_count.clone();
        async move {
            captured.lock().unwrap().push(body);
            let index = turn_count.fetch_add(1, Ordering::SeqCst);
            let event = if index == 0 {
                json!({
                    "type": "response.incomplete",
                    "response": {
                        "id": "resp_ws_incomplete",
                        "object": "response",
                        "created_at": 1,
                        "status": "incomplete",
                        "model": "ws-incomplete",
                        "error": {"code": "server_error", "message": "cut off"},
                        "incomplete_details": {"reason": "content_filter"},
                        "output": [{
                            "id": "msg_incomplete",
                            "type": "message",
                            "status": "incomplete",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "partial", "annotations": []}]
                        }, {
                            "id": "fc_incomplete",
                            "type": "function_call",
                            "status": "completed",
                            "call_id": "call_incomplete",
                            "name": "lookup",
                            "arguments": "{}"
                        }],
                        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                    }
                })
            } else {
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_ws_after_incomplete",
                        "object": "response",
                        "created_at": 1,
                        "status": "completed",
                        "model": "ws-incomplete",
                        "output": [{
                            "id": "msg_after_incomplete",
                            "type": "message",
                            "status": "completed",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "recovered", "annotations": []}]
                        }],
                        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                    }
                })
            };
            let body = format!("data: {}\n\ndata: [DONE]\n\n", event);
            ([("content-type", "text/event-stream")], body).into_response()
        }
    });
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: WsIncomplete\n   litellm_params: {{model: openai/ws-incomplete, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: e2e2f3a4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let mut socket = connect_with_auth(&server, "/v1/responses?model=WsIncomplete").await;
    socket
        .send(WsMessage::Text(
            json!({"type":"response.create","model":"WsIncomplete","input":"first"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let incomplete = loop {
        let event = next_json(&mut socket).await;
        if event["type"] == "response.incomplete" {
            break event;
        }
    };
    assert_eq!(incomplete["type"], "response.incomplete");
    socket
        .send(WsMessage::Text(
            json!({
                "type":"response.create",
                "model":"WsIncomplete",
                "previous_response_id":"resp_ws_incomplete",
                "input":"second"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let completed = loop {
        let event = next_json(&mut socket).await;
        if event["type"] == "response.completed" {
            break event;
        }
    };
    assert_eq!(completed["type"], "response.completed");
    let captured = seen.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert!(captured[1].get("previous_response_id").is_none());
    assert_eq!(captured[1]["input"].as_array().unwrap().len(), 3);
    assert_eq!(captured[1]["input"][0]["content"][0]["text"], "first");
    assert!(!captured[1]["input"].to_string().contains("call_incomplete"));
    upstream_task.abort();
}

#[tokio::test]
async fn responses_websocket_stream_strips_an_echoed_request_image() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let image_url = "data:image/png;base64,QUJD";
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| async move {
        let completed = json!({
            "type": "response.completed",
            "response": {
                "id": "resp_ws_image_echo",
                "object": "response",
                "created_at": 1,
                "status": "completed",
                "model": "ws-image-echo",
                "output": [{
                    "id": "msg_ws_image_echo",
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {"type": "input_image", "image_url": image_url},
                        {"type": "output_text", "text": "kept answer", "annotations": []}
                    ]
                }],
                "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
            }
        });
        let body = format!("data: {}\n\ndata: [DONE]\n\n", completed);
        ([("content-type", "text/event-stream")], body).into_response()
    });
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: WsImageEcho\n   litellm_params: {{model: openai/ws-image-echo, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b1e2f3a4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let mut socket = connect_with_auth(&server, "/v1/responses?model=WsImageEcho").await;
    socket
        .send(WsMessage::Text(
            json!({
                "type": "response.create",
                "model": "WsImageEcho",
                "input": [{"role": "user", "content": [
                    {"type": "input_text", "text": "look"},
                    {"type": "input_image", "image_url": image_url},
                ]}]
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let event = next_json(&mut socket).await;
    assert_eq!(event["type"], "response.completed");
    let text = event.to_string();
    assert!(!text.contains("data:image"), "{text}");
    assert!(text.contains("kept answer"), "{text}");
    assert_eq!(
        event["response"]["output"][0]["content"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    upstream_task.abort();
}
