use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse};
use serde_json::json;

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
