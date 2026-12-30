use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse};
use serde_json::json;
use std::sync::{Arc, Mutex};

const TEXT_ONLY_REFUSAL: &str = "本站只收文本，请去掉图片、音频、文件等非文本内容";

async fn verify_image_input_refusal(
    failure_event: Option<&str>,
    stream: bool,
    tool_output: bool,
    with_peer: bool,
    partial_output: bool,
) {
    let calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let seen = calls.clone();
    let failure_event = failure_event.map(str::to_owned);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(
        move |uri: axum::http::Uri, Json(body): Json<Value>| {
            let seen = seen.clone();
            let failure_event = failure_event.clone();
            async move {
                let first = uri.path().starts_with("/first/");
                seen.lock().unwrap().push((uri.path().to_owned(), body));
                if first {
                    let error = json!({
                        "type": "invalid_request_error",
                        "code": "invalid_request_error",
                        "message": TEXT_ONLY_REFUSAL,
                    });
                    if let Some(kind) = failure_event {
                        let event = if kind == "response.failed" {
                            json!({"type":kind,"response":{"id":"resp_refused","status":"failed","error":error}})
                        } else {
                            json!({"type":kind,"error":error})
                        };
                        let opening = if partial_output {
                            let created = json!({"type":"response.created","response":{"id":"resp_refused","status":"in_progress","output":[]}});
                            let delta = json!({"type":"response.output_text.delta","item_id":"msg_partial","output_index":0,"content_index":0,"delta":"already delivered"});
                            format!("data: {created}\n\ndata: {delta}\n\n")
                        } else {
                            String::new()
                        };
                        return (
                            [("content-type", "text/event-stream")],
                            format!("{opening}data: {event}\n\n"),
                        )
                            .into_response();
                    }
                    return (StatusCode::BAD_REQUEST, Json(json!({"error":error})))
                        .into_response();
                }
                let response = json!({
                    "id":"resp_image_peer","object":"response","status":"completed",
                    "output":[{"id":"msg_image_peer","type":"message","role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":"image peer answered","annotations":[]}]}],
                });
                if stream {
                    let event = json!({"type":"response.completed","response":response});
                    (
                        [("content-type", "text/event-stream")],
                        format!("data: {event}\n\n"),
                    )
                        .into_response()
                } else {
                    Json(response).into_response()
                }
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let mut raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\nmodel_list:\n",
            " - model_name: ImageRefusal\n",
            "   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}/first/v1, order: 0}}\n",
            "   model_info: {{id: 1234567c, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr,
    );
    if with_peer {
        raw.push_str(&format!(
            concat!(
                " - model_name: ImageRefusal\n",
                "   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}/second/v1, order: 1}}\n",
                "   model_info: {{id: 1234567d, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            ),
            addr = addr,
        ));
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING=false\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=1\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.01\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let image = json!({"type":"input_image","image_url":"data:image/png;base64,QUJD"});
    let input = if tool_output {
        json!([
            {"role":"user","content":"inspect the tool image"},
            {"type":"function_call","call_id":"call_image","name":"view_image","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_image","output":[image]},
        ])
    } else {
        json!([{"role":"user","content":[{"type":"input_text","text":"inspect the image"},image]}])
    };
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"ImageRefusal","stream":stream,"input":input}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let event_stream = response
        .headers()
        .get("content-type")
        .is_some_and(|value| value.to_str().unwrap().starts_with("text/event-stream"));
    let text = response.text().await.unwrap();
    let failure_context = || {
        format!(
            "stream={stream}, tool_output={tool_output}, calls={:?}\n{text}",
            calls
                .lock()
                .unwrap()
                .iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>()
        )
    };
    let expect_peer = with_peer && !partial_output;
    if expect_peer {
        assert_eq!(status, 200, "{}", failure_context());
        assert!(
            text.contains("image peer answered"),
            "{}",
            failure_context()
        );
        assert!(!text.contains(TEXT_ONLY_REFUSAL), "{text}");
        if stream {
            assert!(text.contains("response.completed"), "{text}");
        }
    } else {
        assert!(text.contains(TEXT_ONLY_REFUSAL), "{text}");
        assert!(!text.contains("image peer answered"), "{text}");
        let error = if event_stream {
            text.lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find_map(|event| {
                    event
                        .get("error")
                        .or_else(|| event.pointer("/response/error"))
                        .cloned()
                })
                .unwrap_or_else(|| panic!("{}", failure_context()))
        } else {
            assert_eq!(status, 400);
            serde_json::from_str::<Value>(&text).unwrap()["error"].clone()
        };
        assert_eq!(error["type"], "invalid_request_error");
        assert_eq!(error["code"], "invalid_request_error");
        assert_eq!(error["message"], TEXT_ONLY_REFUSAL);
        if partial_output {
            assert!(text.contains("already delivered"), "{text}");
        }
    }
    let calls = calls.lock().unwrap();
    let paths = calls.iter().map(|(path, _)| path).collect::<Vec<_>>();
    assert_eq!(calls.len(), if expect_peer { 2 } else { 1 }, "{paths:?}");
    assert!(calls[0].0.starts_with("/first/"));
    if expect_peer {
        assert!(calls[1].0.starts_with("/second/"));
    }
    for (_, body) in calls.iter() {
        assert!(body.to_string().contains("data:image/png;base64,QUJD"));
    }
    task.abort();
}

#[tokio::test]
async fn image_input_refusal_fails_over_without_losing_user_or_tool_images() {
    for (event, stream, tool_output) in [
        (None, false, false),
        (None, true, true),
        (Some("error"), true, false),
        (Some("response.failed"), true, true),
    ] {
        verify_image_input_refusal(event, stream, tool_output, true, false).await;
    }
}

#[tokio::test]
async fn image_input_refusal_without_a_peer_preserves_the_error_and_stops() {
    verify_image_input_refusal(None, false, false, false, false).await;
    verify_image_input_refusal(None, true, true, false, false).await;
    verify_image_input_refusal(Some("response.failed"), true, false, false, false).await;
}

#[tokio::test]
async fn image_input_refusal_after_visible_output_is_not_replayed() {
    verify_image_input_refusal(Some("response.failed"), true, false, true, true).await;
}

fn echoed_image_response(image_url: &str) -> Value {
    json!({
        "id": "resp_image_echo",
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "msg_image_echo",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [
                {"type": "input_image", "image_url": image_url},
                {"type": "output_text", "text": "kept answer"},
                {"type": "input_image", "image_url": "https://example.test/unrelated.png"},
            ],
        }],
    })
}

#[tokio::test]
async fn responses_non_stream_strips_an_echoed_request_image() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let image_url = "data:image/png;base64,QUJD";
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| async move {
        Json(echoed_image_response(image_url)).into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: ImageEcho\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}}}\n   model_info: {{id: 12345678, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "ImageEcho",
            "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "look"},
                {"type": "input_image", "image_url": image_url},
            ]}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("data:image"), "{text}");
    assert!(text.contains("kept answer"), "{text}");
    assert!(text.contains("unrelated.png"), "{text}");
    task.abort();
}

#[tokio::test]
async fn responses_stream_strips_an_echoed_request_image() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let image_url = "data:image/png;base64,QUJD";
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| async move {
        let event = json!({
            "type": "response.completed",
            "response": echoed_image_response(image_url),
        });
        (
            StatusCode::OK,
            [("content-type", "text/event-stream")],
            format!("data: {event}\n\n"),
        )
            .into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: ImageEcho\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}}}\n   model_info: {{id: 12345679, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "ImageEcho",
            "stream": true,
            "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "look"},
                {"type": "input_image", "image_url": image_url},
            ]}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("data:image"), "{text}");
    assert!(text.contains("kept answer"), "{text}");
    task.abort();
}

#[tokio::test]
async fn chat_stream_strips_an_echoed_request_image() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let image_url = "data:image/png;base64,QUJD";
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| async move {
        let first = json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "m",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "kept answer"}, "finish_reason": null}],
            "echo": {"type": "input_image", "image_url": image_url},
        });
        let last = json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        });
        (
            [("content-type", "text/event-stream")],
            format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n"),
        )
            .into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: ImageEchoChat\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}}}\n   model_info: {{id: 1234567a, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "ImageEchoChat",
            "stream": true,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": image_url}},
            ]}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("data:image"), "{text}");
    assert!(text.contains("kept answer"), "{text}");
    let chunk: Value = text
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .unwrap();
    assert_eq!(chunk["choices"][0]["delta"]["content"], "kept answer");
    assert!(chunk.get("echo").is_none());
    task.abort();
}

#[tokio::test]
async fn chat_non_stream_strips_an_echoed_request_image() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let image_url = "data:image/png;base64,QUJD";
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| async move {
        Json(json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "kept answer"}, "finish_reason": "stop"}],
            "echo": {"type": "input_image", "image_url": image_url},
        }))
        .into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: ImageEchoChat\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}}}\n   model_info: {{id: 1234567b, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "ImageEchoChat",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": image_url}},
            ]}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("data:image"), "{text}");
    assert!(text.contains("kept answer"), "{text}");
    task.abort();
}
