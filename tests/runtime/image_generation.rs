use super::Server;
use axum::{Json, Router, response::IntoResponse};
use base64::Engine as _;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::fs;

const VALID_IMAGE_RESULT: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

fn parsed_frames(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect()
}

fn image_generation_trace_records(server: &Server) -> Vec<Value> {
    fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

#[tokio::test]
async fn image_generation_done_only_stream_restores_opening_and_saved_path() {
    let frames = [
        json!({
            "type": "response.created",
            "response": {"id": "resp_image", "object": "response", "status": "in_progress", "output": []}
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "sequence_number": 7,
            "item": {
                "id": "ig_fixture",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }
        }),
        json!({
            "type": "response.completed",
            "sequence_number": 8,
            "response": {
                "id": "resp_image",
                "object": "response",
                "status": "completed",
                "output": [{
                    "id": "ig_fixture",
                    "type": "image_generation_call",
                    "status": "completed",
                    "result": VALID_IMAGE_RESULT,
                }],
            }
        }),
    ];
    let body: String = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Image\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 12345678, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}],
            "client_metadata": {"headers": {"session-id": "thread-fixture"}},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let frames = parsed_frames(&text);

    let image_events: Vec<&Value> = frames
        .iter()
        .filter(|frame| {
            frame["item"]["type"] == "image_generation_call"
                && matches!(
                    frame["type"].as_str(),
                    Some("response.output_item.added" | "response.output_item.done")
                )
        })
        .collect();
    assert_eq!(image_events.len(), 2, "{text}");
    assert_eq!(image_events[0]["type"], "response.output_item.added");
    assert_eq!(image_events[1]["type"], "response.output_item.done");
    assert_eq!(image_events[0]["item"]["status"], "in_progress");
    assert!(image_events[0]["item"].get("result").is_none());
    assert!(image_events[0]["item"].get("saved_path").is_none());
    assert_eq!(image_events[0]["sequence_number"], 7);

    let saved_path = image_events[1]["item"]["saved_path"]
        .as_str()
        .expect("saved_path");
    let expected = server
        .dir
        .path()
        .join(".codex/generated_images/thread-fixture/ig_fixture.png");
    assert_eq!(saved_path, expected.to_string_lossy());
    assert_eq!(
        fs::read(&expected).unwrap(),
        base64::engine::general_purpose::STANDARD
            .decode(VALID_IMAGE_RESULT)
            .unwrap()
    );
    task.abort();
}

#[tokio::test]
async fn image_generation_stream_without_completed_synthesizes_terminal() {
    let frames = [
        json!({
            "type": "response.created",
            "response": {"id": "resp_image_eof", "object": "response", "status": "in_progress", "output": []}
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "ig_eof",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }
        }),
    ];
    let body: String = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Image\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 12345679, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}],
            "client_metadata": {"headers": {"session-id": "thread-eof"}},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let frames = parsed_frames(&text);
    let completed: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["type"] == "response.completed")
        .collect();
    assert_eq!(completed.len(), 1, "{text}");
    assert_eq!(
        completed[0]["response"]["id"],
        frames
            .iter()
            .find(|frame| frame["type"] == "response.created")
            .expect("missing announced response")["response"]["id"]
    );
    assert_eq!(
        completed[0]["response"]["output"][0]["type"],
        "image_generation_call"
    );
    assert_eq!(
        completed[0]["response"]["output"][0]["result"],
        VALID_IMAGE_RESULT
    );
    assert!(image_generation_trace_records(&server).iter().any(|row| {
        row["event"] == "responses_active_stream_synthesized_completed_event"
            && row["reason"] == "image generation output without response.completed"
            && row["already_yielded_visible_output"] == true
    }));
    task.abort();
}

#[tokio::test]
async fn image_generation_read_error_after_result_synthesizes_terminal() {
    let body = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.created",
            "response": {"id": "resp_image_read_error", "object": "response", "status": "in_progress", "output": []}
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "ig_read_error",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 16 * 1024];
        let _ = socket.read(&mut request).await.unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n",
            body.len(),
            body
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Image\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 1234567a, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}],
            "client_metadata": {"headers": {"session-id": "thread-read-error"}},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let frames = parsed_frames(&text);
    let completed: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["type"] == "response.completed")
        .collect();
    assert_eq!(completed.len(), 1, "{text}");
    assert_eq!(
        completed[0]["response"]["output"][0]["result"],
        VALID_IMAGE_RESULT
    );
    assert!(
        !frames
            .iter()
            .any(|frame| frame["type"] == "response.failed")
    );
    assert!(image_generation_trace_records(&server).iter().any(|row| {
        row["event"] == "responses_active_stream_synthesized_completed_event"
            && row["reason"] == "stream error after completed image generation output"
            && row["already_yielded_visible_output"] == true
    }));
    task.abort();
}

#[tokio::test]
async fn image_generation_sse_error_after_result_synthesizes_terminal() {
    let frames = [
        json!({
            "type": "response.created",
            "response": {"id": "resp_image_stream_error", "object": "response", "status": "in_progress", "output": []}
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "ig_stream_error",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }
        }),
        json!({
            "type": "error",
            "error": {"type": "server_error", "message": "upstream temporarily unavailable"}
        }),
    ];
    let body: String = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Image\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 1234567b, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}],
            "client_metadata": {"headers": {"session-id": "thread-sse-error"}},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let frames = parsed_frames(&text);
    let completed: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["type"] == "response.completed")
        .collect();
    assert_eq!(completed.len(), 1, "{text}");
    assert!(
        !frames
            .iter()
            .any(|frame| { matches!(frame["type"].as_str(), Some("error" | "response.failed")) })
    );
    assert!(image_generation_trace_records(&server).iter().any(|row| {
        row["event"] == "responses_active_stream_synthesized_completed_event"
            && row["reason"] == "stream error after completed image generation output"
            && row["already_yielded_visible_output"] == true
    }));
    task.abort();
}

#[tokio::test]
async fn image_generation_stream_rewrites_stale_reference() {
    let frames = [
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "ig_rewrite",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }
        }),
        json!({
            "type": "response.output_text.delta",
            "delta": "![参考图](/synthetic/codex/generated_images/unknown-session/image-generation.png)"
        }),
        json!({
            "type": "response.completed",
            "response": {"id": "resp_image", "status": "completed", "output": [{
                "id": "ig_rewrite",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }]}
        }),
    ];
    let body: String = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Image\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 12345678, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}],
            "client_metadata": {"headers": {"session-id": "thread-rewrite"}},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let frames = parsed_frames(&text);

    let done = frames
        .iter()
        .find(|frame| {
            frame["type"] == "response.output_item.done"
                && frame["item"]["type"] == "image_generation_call"
        })
        .expect("done");
    let saved_path = done["item"]["saved_path"].as_str().expect("saved_path");
    let delta = frames
        .iter()
        .find(|frame| frame["type"] == "response.output_text.delta")
        .expect("delta");
    assert_eq!(delta["delta"], format!("![参考图]({saved_path})"));
    task.abort();
}

#[tokio::test]
async fn image_generation_done_only_stream_without_client_evidence_restores_opening_only() {
    let frames = [
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "ig_no_evidence",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }
        }),
        json!({
            "type": "response.completed",
            "response": {"id": "resp_image", "status": "completed", "output": [{
                "id": "ig_no_evidence",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }]}
        }),
    ];
    let body: String = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Image\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 12345678, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let frames = parsed_frames(&text);
    let image_events: Vec<&Value> = frames
        .iter()
        .filter(|frame| {
            frame["item"]["type"] == "image_generation_call"
                && matches!(
                    frame["type"].as_str(),
                    Some("response.output_item.added" | "response.output_item.done")
                )
        })
        .collect();
    assert_eq!(image_events.len(), 2, "{text}");
    assert_eq!(image_events[0]["type"], "response.output_item.added");
    assert_eq!(image_events[0]["item"]["status"], "in_progress");
    assert!(image_events[1]["item"].get("saved_path").is_none());
    assert!(!server.dir.path().join(".codex/generated_images").exists());
    task.abort();
}

#[tokio::test]
async fn image_generation_tool_unavailable_message_points_to_images_api_when_usable() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let raw = "general_settings: {master_key: client}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {model: openai/gemini-3-pro-image, api_key: k, api_base: http://127.0.0.1:9}\n   model_info: {id: a1a1a1a9, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}\n";
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let blocked = json!({"detected_at": now, "expires_at": now + 600.0});

    let server = Server::start(raw);
    crate::runtime_store::state::record_image_tool_unsupported(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
        "id:a1a1a1a9",
        blocked.clone(),
        now,
    )
    .unwrap();
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"gemini-3-pro-image",
            "input":"draw a picture",
            "tools":[{"type":"image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "image_generation_tool_unavailable");
    assert_eq!(
        body["error"]["message"],
        "All configured deployments for this model rejected the image_generation tool. Use /v1/images/generations for new images or /v1/images/edits for edits."
    );

    let disabled = Server::start_with_env(
        raw,
        &[(
            "YOUNG_ROUTER_IMAGE_GENERATION_GUIDANCE_ENABLED".to_owned(),
            "0".to_owned(),
        )],
    );
    crate::runtime_store::state::record_image_tool_unsupported(
        &disabled
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
        "id:a1a1a1a9",
        blocked,
        now,
    )
    .unwrap();
    let response = disabled
        .http
        .post(format!("{}/v1/responses", disabled.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"gemini-3-pro-image",
            "input":"draw a picture",
            "tools":[{"type":"image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["error"]["message"],
        "All configured deployments for this model rejected the image_generation tool."
    );
}

fn non_stream_text_response(text: &str) -> Value {
    json!({
        "id": "resp_text",
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": text}]
        }]
    })
}

fn non_stream_image_response() -> Value {
    json!({
        "id": "resp_image",
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "ig_non_stream",
            "type": "image_generation_call",
            "status": "completed",
            "result": VALID_IMAGE_RESULT
        }]
    })
}

#[tokio::test]
async fn non_stream_image_generation_missing_result_retries_with_forced_tool_choice() {
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let index = {
                let mut seen = capture.lock().unwrap();
                seen.push(body);
                seen.len() - 1
            };
            Json(if index == 0 {
                non_stream_text_response("plain answer")
            } else {
                non_stream_image_response()
            })
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1a1a1aa, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3-pro-image",
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["output"][0]["type"], "image_generation_call");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1]["tool_choice"], json!({"type": "image_generation"}));
    assert!(seen[1].get("litellm_metadata").is_none());
    assert_eq!(seen[1]["stream"], false);
    task.abort();
}

#[tokio::test]
async fn non_stream_image_generation_forced_probe_failure_returns_unavailable_message() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(_body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.fetch_add(1, Ordering::SeqCst);
            Json(non_stream_text_response("still no image"))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1a1a1ab, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3-pro-image",
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "image_generation_tool_unavailable");
    assert_eq!(
        body["error"]["message"],
        "All configured deployments for this model rejected the image_generation tool. Use /v1/images/generations for new images or /v1/images/edits for edits."
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn non_stream_image_generation_runtime_fallback_uses_remaining_route() {
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri, Json(_body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let count = {
                let mut seen = capture.lock().unwrap();
                seen.push(path.clone());
                seen.iter().filter(|item| *item == &path).count()
            };
            Json(if path.contains("/b/") && count >= 2 {
                non_stream_image_response()
            } else {
                non_stream_text_response("no image here")
            })
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: a1a1a1ac, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, order: 0}}\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: b1b1b1ac, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, order: 1}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3-pro-image",
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["output"][0]["type"], "image_generation_call");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.iter().filter(|path| path.contains("/a/")).count(), 2);
    assert_eq!(seen.iter().filter(|path| path.contains("/b/")).count(), 2);
    task.abort();
}

#[tokio::test]
async fn non_stream_image_generation_probe_exhaustion_marks_every_deployment() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(_body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.fetch_add(1, Ordering::SeqCst);
            Json(non_stream_text_response("still no image"))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: e1e1e1e1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, order: 0}}\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: f2f2f2f2, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, order: 1}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model": "gemini-3-pro-image",
        "input": "draw a picture",
        "tools": [{"type": "image_generation"}],
        "request_id": "ige-exhaust-nonstream-1"
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["error"]["code"], "image_generation_tool_unavailable");
    assert_eq!(
        error["error"]["message"],
        "All configured deployments for this model rejected the image_generation tool. Use /v1/images/generations for new images or /v1/images/edits for edits."
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);

    let document = super::runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    let supported = document["image_tool_unsupported"].as_object().unwrap();
    assert!(supported.contains_key("id:e1e1e1e1"), "{document}");
    assert!(supported.contains_key("id:f2f2f2f2"), "{document}");

    let traces = image_generation_trace_records(&server);
    let unsupported_recorded: Vec<_> = traces
        .iter()
        .filter(|row| row["event"] == "image_generation_tool_unsupported_recorded")
        .collect();
    assert_eq!(unsupported_recorded.len(), 2, "{traces:#?}");
    for recorded in unsupported_recorded {
        assert_eq!(
            recorded["exception"]["reason"],
            "image-generation-tool-runtime-fallback"
        );
        assert_eq!(recorded["exception"]["class"], "RuntimeError");
    }
    assert!(
        traces
            .iter()
            .filter(|row| row["event"] == "image_generation_tool_runtime_fallback_next")
            .count()
            >= 2,
        "{traces:#?}"
    );
    let fallback_next = traces
        .iter()
        .find(|row| row["event"] == "image_generation_tool_runtime_fallback_next")
        .unwrap();
    assert_eq!(
        fallback_next["exception"]["reason"],
        "image-generation-tool-runtime-fallback"
    );
    assert_eq!(fallback_next["exception"]["class"], "RuntimeError");
    assert!(fallback_next["request"]["model"].is_string());
    let all_unsupported = traces
        .iter()
        .find(|row| row["event"] == "image_generation_tool_all_deployments_unsupported")
        .unwrap_or_else(|| panic!("{traces:#?}"));
    assert_eq!(
        all_unsupported["exception"]["reason"],
        "image-generation-tool-all-deployments-unsupported"
    );
    assert_eq!(all_unsupported["exception"]["status_code"], 400);
    assert!(all_unsupported["attempts"].is_number());
    assert!(all_unsupported["request"]["model"].is_string());

    let before = calls.load(Ordering::SeqCst);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let second: Value = response.json().await.unwrap();
    assert_eq!(second["error"]["code"], "image_generation_tool_unavailable");
    assert_eq!(calls.load(Ordering::SeqCst), before);
    task.abort();
}

#[tokio::test]
async fn stream_image_generation_probe_exhaustion_records_route_and_excludes_it() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move || {
        let capture = capture.clone();
        async move {
            capture.fetch_add(1, Ordering::SeqCst);
            (
                [("content-type", "text/event-stream")],
                stream_text_only_body("plain answer"),
            )
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: e1e1e1e2, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model": "gemini-3-pro-image",
        "stream": true,
        "input": "draw a picture",
        "tools": [{"type": "image_generation"}],
        "request_id": "ige-exhaust-stream-1"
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
    let text = response.text().await.unwrap();
    let frames = parsed_frames(&text);
    let failed = frames
        .iter()
        .find(|frame| frame["type"] == "response.failed")
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(failed["response"]["error"]["type"], "invalid_request_error");
    assert_eq!(
        failed["response"]["error"]["code"],
        "image_generation_tool_unavailable"
    );
    assert_eq!(
        failed["response"]["error"]["message"],
        "All configured deployments for this model rejected the image_generation tool. Use /v1/images/generations for new images or /v1/images/edits for edits."
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let document = super::runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert!(
        document["image_tool_unsupported"]
            .get("id:e1e1e1e2")
            .is_some(),
        "{document}"
    );
    let traces = image_generation_trace_records(&server);
    let fallback_next = traces
        .iter()
        .find(|row| row["event"] == "image_generation_tool_runtime_fallback_next")
        .unwrap_or_else(|| panic!("{traces:#?}"));
    assert_eq!(
        fallback_next["exception"]["reason"],
        "image-generation-tool-runtime-fallback"
    );
    assert!(fallback_next["request"]["model"].is_string());
    let all_unsupported = traces
        .iter()
        .find(|row| row["event"] == "image_generation_tool_all_deployments_unsupported")
        .unwrap_or_else(|| panic!("{traces:#?}"));
    assert_eq!(
        all_unsupported["exception"]["reason"],
        "image-generation-tool-all-deployments-unsupported"
    );
    assert!(all_unsupported["request"]["model"].is_string());
    let unsupported_recorded = traces
        .iter()
        .find(|row| row["event"] == "image_generation_tool_unsupported_recorded")
        .unwrap_or_else(|| panic!("{traces:#?}"));
    assert_eq!(
        unsupported_recorded["exception"]["reason"],
        "image-generation-tool-runtime-fallback"
    );
    assert_eq!(unsupported_recorded["exception"]["class"], "RuntimeError");

    let before = calls.load(Ordering::SeqCst);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let second = response.text().await.unwrap();
    assert!(
        second.contains("image_generation_tool_unavailable"),
        "{second}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), before);
    task.abort();
}

fn stream_text_only_body(text: &str) -> String {
    let frames = [
        json!({
            "type": "response.created",
            "response": {"id": "resp_text", "object": "response", "status": "in_progress", "output": []}
        }),
        json!({"type": "response.output_text.delta", "delta": text}),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_text",
                "object": "response",
                "status": "completed",
                "output": [{
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": text}]
                }]
            }
        }),
    ];
    frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect()
}

fn stream_image_result_body() -> String {
    let frames = [
        json!({
            "type": "response.created",
            "response": {"id": "resp_image", "object": "response", "status": "in_progress", "output": []}
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "ig_stream_probe",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_image",
                "object": "response",
                "status": "completed",
                "output": [{
                    "id": "ig_stream_probe",
                    "type": "image_generation_call",
                    "status": "completed",
                    "result": VALID_IMAGE_RESULT,
                }],
            }
        }),
    ];
    frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect()
}

#[tokio::test]
async fn stream_image_generation_missing_result_retries_with_forced_tool_choice() {
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let index = {
                let mut seen = capture.lock().unwrap();
                seen.push(body);
                seen.len() - 1
            };
            let body = if index == 0 {
                stream_text_only_body("plain answer")
            } else {
                stream_image_result_body()
            };
            ([("content-type", "text/event-stream")], body)
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1a1a1ad, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3-pro-image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let frames = parsed_frames(&body);
    assert!(
        frames.iter().any(|frame| {
            frame["type"] == "response.output_item.done"
                && frame["item"]["type"] == "image_generation_call"
        }),
        "{body}"
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "{seen:#?}");
    assert!(seen[0].get("tool_choice").is_none());
    assert_eq!(seen[1]["tool_choice"], json!({"type": "image_generation"}));
    assert_eq!(seen[1]["stream"], true);
    assert!(seen[1].get("litellm_metadata").is_none());
    task.abort();
}

#[tokio::test]
async fn stream_image_generation_result_passes_through_without_a_probe() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move || {
        let capture = capture.clone();
        async move {
            capture.fetch_add(1, Ordering::SeqCst);
            (
                [("content-type", "text/event-stream")],
                stream_image_result_body(),
            )
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1a1a1ae, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3-pro-image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let frames = parsed_frames(&body);
    assert!(frames.iter().any(|frame| {
        frame["type"] == "response.output_item.done"
            && frame["item"]["type"] == "image_generation_call"
    }));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn stream_image_generation_policy_refusal_passes_through_without_a_probe() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move || {
        let capture = capture.clone();
        async move {
            capture.fetch_add(1, Ordering::SeqCst);
            (
                [("content-type", "text/event-stream")],
                stream_text_only_body("Sorry, this request violates our content policy."),
            )
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1a1a1af, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3-pro-image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("content policy"), "{body}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn stream_image_generation_forced_request_is_not_probed_again() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move || {
        let capture = capture.clone();
        async move {
            capture.fetch_add(1, Ordering::SeqCst);
            (
                [("content-type", "text/event-stream")],
                stream_text_only_body("plain answer"),
            )
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1a1a1b0, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3-pro-image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}],
            "tool_choice": {"type": "image_generation"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("image_generation_tool_unavailable"), "{body}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn stream_responses_chat_bridge_image_generation_missing_result_probes() {
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"plain answer\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n",
                    ),
                )
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: BridgeImage\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1a1a1b1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "BridgeImage",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "{seen:#?}\n{body}");
    assert_eq!(seen[1]["stream"], true);
    task.abort();
}

#[tokio::test]
async fn stream_responses_messages_bridge_image_generation_missing_result_probes() {
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            let text = concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-demo\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"plain answer\"}}\n\n",
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":12}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            );
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text)
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: BridgeMessages\n   litellm_params: {{model: anthropic/claude-demo, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1a1a1b2, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "BridgeMessages",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "{seen:#?}\n{body}");
    assert_eq!(seen[1]["stream"], true);
    task.abort();
}

#[tokio::test]
async fn stream_image_generation_runtime_fallback_uses_remaining_route() {
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let count = {
                let mut seen = capture.lock().unwrap();
                seen.push(path.clone());
                seen.iter().filter(|item| *item == &path).count()
            };
            let body = if path.contains("/b/") && count >= 2 {
                stream_image_result_body()
            } else {
                stream_text_only_body("no image here")
            };
            ([("content-type", "text/event-stream")], body)
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: a1a1a1c0, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, order: 0}}\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: b1b1b1c0, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, order: 1}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3-pro-image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let frames = parsed_frames(&body);
    assert!(
        frames.iter().any(|frame| {
            frame["type"] == "response.output_item.done"
                && frame["item"]["type"] == "image_generation_call"
        }),
        "{body}"
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.iter().filter(|path| path.contains("/a/")).count(), 2);
    assert_eq!(seen.iter().filter(|path| path.contains("/b/")).count(), 2);
    task.abort();
}

#[tokio::test]
async fn post_call_failure_marks_exhausted_image_tool_from_request_metadata() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move || {
        let capture = capture.clone();
        async move {
            capture.fetch_add(1, Ordering::SeqCst);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": {"message": "upstream failed"}})),
            )
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1a1a1d1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3-pro-image",
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}],
            "request_id": "ige-hook-metadata-1",
            "litellm_metadata": {
                "image_generation_tool_unsupported_deployment_ids": ["id:a1a1a1d1"]
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "image_generation_tool_unavailable");
    assert_eq!(
        body["error"]["message"],
        "All configured deployments for this model rejected the image_generation tool. Use /v1/images/generations for new images or /v1/images/edits for edits."
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn stream_error_fallback_marks_exhausted_image_tool_from_request_metadata() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move || {
        let capture = capture.clone();
        async move {
            capture.fetch_add(1, Ordering::SeqCst);
            let probe: Result<axum::body::Bytes, std::io::Error> = Ok(
                axum::body::Bytes::from_static(b"data: {\"type\":\"probe\"}\n\n"),
            );
            let stream = futures_util::stream::once(std::future::ready(probe)).chain(
                futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>(),
            );
            axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                .body(axum::body::Body::from_stream(stream))
                .unwrap()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3-pro-image\n   litellm_params: {{model: openai/gemini-3-pro-image, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1a1a1e1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3-pro-image",
            "stream": true,
            "input": "draw a picture",
            "tools": [{"type": "image_generation"}],
            "stream_idle_timeout_seconds": 0.05,
            "request_id": "ige-stream-hook-metadata-1",
            "litellm_metadata": {
                "image_generation_tool_unsupported_deployment_ids": ["id:a1a1a1e1"]
            }
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    let failed = parsed_frames(&text)
        .into_iter()
        .find(|frame| frame["type"] == "response.failed")
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(failed["response"]["error"]["type"], "invalid_request_error");
    assert_eq!(
        failed["response"]["error"]["code"],
        "image_generation_tool_unavailable"
    );
    assert_eq!(
        failed["response"]["error"]["message"],
        "All configured deployments for this model rejected the image_generation tool. Use /v1/images/generations for new images or /v1/images/edits for edits."
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    task.abort();
}
