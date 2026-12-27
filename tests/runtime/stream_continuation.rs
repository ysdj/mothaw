use super::*;
use axum::{Json, Router, response::IntoResponse};
use futures_util::StreamExt;
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn chat_length_at_the_routes_own_ceiling_continues_the_same_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let call_counter = calls.clone();
    let body_log = bodies.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let call_counter = call_counter.clone();
        let body_log = body_log.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            body_log.lock().unwrap().push(body);
            let text = if n == 0 {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n"
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            };
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                text,
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c1111111, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("Hello"), "{text}");
    assert!(text.contains(" world"), "{text}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let seen = bodies.lock().unwrap();
    let messages = seen[1]["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["role"], "user");
    assert!(
        messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("previous answer was cut off"),
        "{messages:?}"
    );
    assert_eq!(messages[messages.len() - 2]["role"], "assistant");
    assert_eq!(messages[messages.len() - 2]["content"], "Hello");
    assert!(seen[1].get("max_tokens").is_none());
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("native_stream_continuation_start"), "{log}");
    task.abort();
}

#[tokio::test]
async fn a_continuation_streams_its_text_before_the_round_ends() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let release = Arc::new(tokio::sync::Notify::new());
    let release_handle = release.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        let release = release_handle.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            let stream = async_stream::stream! {
                yield Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"续写的\"}}]}\n\n"
                        .as_bytes()
                        .to_vec(),
                ));
                release.notified().await;
                yield Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"后半段。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                        .as_bytes()
                        .to_vec(),
                ));
            };
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from_stream(stream))
                .unwrap()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c1111111, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut chunks = response.bytes_stream();
    let mut text = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !text.contains("续写的") {
            let chunk = chunks.next().await.expect("stream ended").unwrap();
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    })
    .await
    .expect("the continuation text was buffered until the whole round finished");
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !text.contains("\"finish_reason\":\"stop\"") {
            let chunk = chunks.next().await.expect("stream ended").unwrap();
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    })
    .await
    .unwrap();
    assert_eq!(continuation_text(&text), "前半句。续写的后半段。", "{text}");
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn a_continuation_that_adds_no_text_resumes_on_a_sibling_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let call_counter = calls.clone();
    let body_log = bodies.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let call_counter = call_counter.clone();
        let body_log = body_log.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            body_log.lock().unwrap().push(body);
            let text = match n {
                0 => "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"先思考。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                1 => "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"又只思考。\",\"refusal\":\"x\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                _ => "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"换一条路线后的答案。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            };
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: a2a2a2a2, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: b2b2b2b2, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "n": "2",
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(continuation_text(&text), "换一条路线后的答案。", "{text}");
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let seen = bodies.lock().unwrap();
    assert!(
        seen[1]
            .get("_young_router_verified_fallback_deployment_ids")
            .is_none()
    );
    assert!(seen[2].get("_excluded_deployment_ids").is_none());
    assert_eq!(seen[1]["messages"], seen[2]["messages"]);
    assert_eq!(seen[1]["messages"].as_array().unwrap().len(), 1);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("native_stream_continuation_failover"), "{log}");
    task.abort();
}

#[tokio::test]
async fn a_continuation_cut_without_a_terminal_resumes_on_a_sibling() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let call_counter = calls.clone();
    let body_log = bodies.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let call_counter = call_counter.clone();
        let body_log = body_log.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            body_log.lock().unwrap().push(body);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            if n == 1 {
                let stream = async_stream::stream! {
                    yield Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"续写的前半段。\"}}]}\n\n"
                            .as_bytes()
                            .to_vec(),
                    ));
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    yield Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "cut"));
                };
                return axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from_stream(stream))
                    .unwrap();
            }
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"续写的后半段。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: c3c3c3c3, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: d3d3d3d3, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(
        continuation_text(&text),
        "前半句。续写的前半段。续写的后半段。",
        "{text}"
    );
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let seen = bodies.lock().unwrap();
    assert!(seen[2].get("_excluded_deployment_ids").is_none());
    let messages = seen[2]["messages"].as_array().unwrap();
    assert_eq!(
        messages[messages.len() - 2]["content"],
        "前半句。续写的前半段。"
    );
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("native_stream_continuation_stream_error"),
        "{log}"
    );
    task.abort();
}

struct ContinuationEnvGuard {
    key: &'static str,
    previous: Option<String>,
}

impl ContinuationEnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var(key).ok();
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }
}

impl Drop for ContinuationEnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => unsafe { std::env::set_var(self.key, value) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

fn continuation_reasons(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .flat_map(|value| {
            value["choices"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|choice| choice["finish_reason"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn continuation_text(text: &str) -> String {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .flat_map(|value| {
            value["choices"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|choice| choice["delta"]["content"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect()
}

#[tokio::test]
async fn rounds_splice_the_continuation_into_one_answer() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let call_counter = calls.clone();
    let body_log = bodies.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let call_counter = call_counter.clone();
        let body_log = body_log.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            body_log.lock().unwrap().push(body);
            let text = match n {
                0 => "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"第一段。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                1 => "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"第二段。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                _ => "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"第三段。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            };
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c1111111, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("第一段。"), "{text}");
    assert!(text.contains("第二段。"), "{text}");
    assert!(text.contains("第三段。"), "{text}");
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let seen = bodies.lock().unwrap();
    let messages = seen[2]["messages"].as_array().unwrap();
    assert_eq!(
        messages[messages.len() - 2]["content"],
        "第一段。第二段。",
        "{messages:?}"
    );
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("native_stream_continuation_start"), "{log}");
    assert!(log.contains("native_stream_continuation_done"), "{log}");
    task.abort();
}

#[tokio::test]
async fn exhausting_the_rounds_reports_an_incomplete_answer() {
    let _guard = ContinuationEnvGuard::set("YOUNG_ROUTER_STREAM_CONTINUATION_MAX_ROUNDS", "2");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let n = call_counter.fetch_add(1, Ordering::SeqCst);
        async move {
            let content = if n == 0 { "第一段。" } else { "继续写。" };
            let body = format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{content}\"}}}}]}}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"length\"}}]}}\n\ndata: [DONE]\n\n"
            );
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                body,
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c1111111, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "写长一点。"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(continuation_text(&text), "第一段。继续写。继续写。");
    assert_eq!(continuation_reasons(&text), Vec::<String>::new());
    let errors: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .filter_map(|value| value.get("error").cloned())
        .collect();
    assert_eq!(errors.len(), 1, "{text}");
    assert_eq!(errors[0]["code"], "upstream_stream_incomplete");
    assert!(
        errors[0]["message"]
            .as_str()
            .unwrap()
            .contains("The answer is incomplete."),
        "{text}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    task.abort();
}

#[tokio::test]
async fn a_continuation_recovery_poll_can_finish_the_answer() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            if n < 6 {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"insufficient_quota"}})),
                )
                    .into_response();
            }
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"恢复完成。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: a5a5a5a5, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: b5b5b5b5, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "1".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.05".into(),
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    let server = Server::launch_with(dir, "300", &extra);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "metadata": {"request_id": "continuation-recovery-visible"},
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let recovery_path = server
        .dir
        .path()
        .join(".litellm-runtime/route-recovery-state.json");
    let mut chunks = response.bytes_stream();
    let mut text = String::new();
    let mut observed = None;
    while observed.is_none() {
        tokio::select! {
            chunk = chunks.next() => {
                let Some(chunk) = chunk else { break };
                text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                let document = runtime_document(&recovery_path);
                if let Some(record) = document.get("recoveries").and_then(Value::as_object)
                    .and_then(|records| records.get("request:continuation-recovery-visible"))
                {
                    observed = Some(record.clone());
                }
            }
        }
    }
    let record = observed.unwrap_or_else(|| {
        let document = runtime_document(&recovery_path);
        let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
        panic!("continuation recovery must be visible to the Recovery pane\ndocument={document}\ntext={text}\nlog={log}")
    });
    assert_eq!(record["request_id"], "continuation-recovery-visible");
    assert_eq!(
        record["request"]["preview"]["latest_user"],
        "Your previous answer was cut off because it reached the output limit. Continue it from exactly where it stopped. Do not repeat any text that was already written, do not restate the question, and do not add a preamble. Resume in the middle of the sentence if that is where it stopped."
    );
    assert_eq!(record["request"]["interface"]["client_surface"], "chat");
    assert_eq!(record["request"]["model_group"], "Continue");
    assert!(record["request"].get("input_shape").is_some(), "{record}");
    assert_eq!(record["diagnostic"]["kind"], "billing", "{record}");
    assert_eq!(record["diagnostic"]["title"], "Billing or credit limit");
    assert_eq!(
        record["diagnostic"]["detail"],
        "The upstream reported insufficient balance, quota, or credits."
    );
    assert_eq!(record["diagnostic"]["status_code"], 429);
    assert_eq!(record["exception"]["status_code"], 429);
    assert_eq!(record["exception"]["reason"], "upstream-auth-or-balance");
    assert_eq!(record["exception"]["recovery_policy"], "recovery_cooldown");
    assert!(
        record["exception"]["failed_deployment_id"].is_string(),
        "{record}"
    );
    assert_eq!(
        record["exception"]["failed_deployment_surface"],
        "openai/chat"
    );
    assert!(
        record["exception"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("insufficient_quota")),
        "{record}"
    );
    assert!(matches!(
        record["status"].as_str(),
        Some("polling" | "waiting")
    ));
    while let Some(chunk) = chunks.next().await {
        text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
    }
    assert_eq!(continuation_text(&text), "前半句。恢复完成。", "{text}");
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    let cleared = runtime_document(&recovery_path);
    assert!(
        cleared
            .get("recoveries")
            .and_then(Value::as_object)
            .is_none_or(|rows| rows.is_empty()),
        "{cleared}"
    );
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("native_stream_continuation_recovery_poll_start"),
        "{log}"
    );
    assert!(
        calls.load(Ordering::SeqCst) >= 6,
        "calls={}",
        calls.load(Ordering::SeqCst)
    );
    task.abort();
}

#[tokio::test]
async fn a_ceiling_chunk_with_text_releases_its_delta_before_continuing() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let n = call_counter.fetch_add(1, Ordering::SeqCst);
        async move {
            let text = if n == 0 {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n"
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            };
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c1111111, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(text.matches("Hello").count(), 1, "{text}");
    assert!(text.contains(" world"), "{text}");
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn a_client_budget_length_stop_is_left_alone() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        call_counter.fetch_add(1, Ordering::SeqCst);
        async move {
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c1111111, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "max_tokens": 4096
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("Hello"), "{text}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(!log.contains("native_stream_continuation_start"), "{log}");
    task.abort();
}

#[tokio::test]
async fn an_implicit_8192_stop_with_trailing_usage_is_continued() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let call_counter = calls.clone();
    let body_log = bodies.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let call_counter = call_counter.clone();
        let body_log = body_log.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            body_log.lock().unwrap().push(body);
            let text = if n == 0 {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半段已经到达。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"completion_tokens\":8192,\"prompt_tokens\":100}}\n\ndata: [DONE]\n\n"
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"续传到完整答案。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            };
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c1111111, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "max_tokens": 32000,
            "stream_options": {"include_usage": true}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(continuation_text(&text), "前半段已经到达。续传到完整答案。");
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let seen = bodies.lock().unwrap();
    assert_eq!(seen[1]["stream_options"], json!({"include_usage": true}));
    task.abort();
}

fn continuation_usage_frames(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .filter(|value| {
            value["choices"].as_array().is_some_and(Vec::is_empty)
                && value.get("usage").is_some_and(Value::is_object)
        })
        .collect()
}

#[tokio::test]
async fn continuation_usage_sums_initial_and_round_counts() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            let text = match n {
                0 => concat!(
                    "data: {\"id\":\"chatcmpl-a\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半段。\"}}]}\n\n",
                    "data: {\"id\":\"chatcmpl-a\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":325,\"total_tokens\":425,\"completion_tokens_details\":{\"reasoning_tokens\":5}}}\n\n",
                    "data: [DONE]\n\n",
                ),
                1 => concat!(
                    "data: {\"id\":\"chatcmpl-b\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"后半段。\"}}]}\n\n",
                    "data: {\"id\":\"chatcmpl-b\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"id\":\"chatcmpl-b\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":12,\"total_tokens\":22,\"completion_tokens_details\":{\"reasoning_tokens\":1}}}\n\n",
                    "data: [DONE]\n\n",
                ),
                _ => unreachable!(),
            };
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c1111111, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "max_tokens": 32000,
            "stream_options": {"include_usage": true}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(continuation_text(&text), "前半段。后半段。", "{text}");
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    let usages = continuation_usage_frames(&text);
    assert_eq!(usages.len(), 1, "{text}");
    assert_eq!(
        usages[0]["usage"],
        json!({
            "prompt_tokens": 110,
            "completion_tokens": 337,
            "total_tokens": 447,
            "completion_tokens_details": {"reasoning_tokens": 6}
        }),
        "{text}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn trailing_usage_after_a_length_frame_decides_and_seeds_the_continuation() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            let text = match n {
                0 => concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半段。\"}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":8188,\"total_tokens\":8288}}\n\n",
                    "data: [DONE]\n\n",
                ),
                1 => concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"后半段。\"}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":90,\"completion_tokens\":12,\"total_tokens\":102}}\n\n",
                    "data: [DONE]\n\n",
                ),
                _ => unreachable!(),
            };
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c1111111, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "max_tokens": 32000,
            "stream_options": {"include_usage": true}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(continuation_text(&text), "前半段。后半段。", "{text}");
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    let usages = continuation_usage_frames(&text);
    assert_eq!(usages.len(), 1, "{text}");
    assert_eq!(
        usages[0]["usage"],
        json!({"prompt_tokens": 190, "completion_tokens": 8200, "total_tokens": 8390}),
        "{text}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    task.abort();
}

fn messages_continuation_text(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if value["type"] == "content_block_delta"
            && value["delta"]["type"] == "text_delta"
            && let Some(part) = value["delta"]["text"].as_str()
        {
            out.push_str(part);
        }
    }
    out
}

fn messages_events(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect()
}

#[tokio::test]
async fn messages_wire_ceiling_is_continued_and_reindexed() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let call_counter = calls.clone();
    let body_log = bodies.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let call_counter = call_counter.clone();
        let body_log = body_log.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            body_log.lock().unwrap().push(body);
            let text = if n == 0 {
                concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-demo\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"前半段。\"}}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":8192}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )
            } else {
                concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-demo\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"后半段。\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":123}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )
            };
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Claude\n   litellm_params: {{model: anthropic/claude-demo, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Claude",
            "max_tokens": 32000,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(
        messages_continuation_text(&text),
        "前半段。后半段。",
        "{text}"
    );
    let events = messages_events(&text);
    let types: Vec<_> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(types.last().copied(), Some("message_stop"), "{types:?}");
    assert!(types.contains(&"content_block_start"), "{types:?}");
    let starts: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "content_block_start")
        .filter_map(|event| event["index"].as_u64())
        .collect();
    assert_eq!(starts, vec![0, 1], "{starts:?}");
    let stops: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "content_block_stop")
        .filter_map(|event| event["index"].as_u64())
        .collect();
    assert_eq!(stops, vec![1], "{stops:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let seen = bodies.lock().unwrap();
    assert_eq!(seen[1]["call_type"], "anthropic_messages");
    assert_eq!(seen[1]["max_tokens"], 32000);
    let messages = seen[1]["messages"].as_array().unwrap();
    assert_eq!(messages[messages.len() - 2]["role"], "assistant");
    assert_eq!(messages[messages.len() - 2]["content"], "前半段。");
    task.abort();
}

#[tokio::test]
async fn messages_reasoning_only_normal_stop_requires_visible_text_round() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            let text = if n == 0 {
                concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"只思考。\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":20000}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )
            } else {
                concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"续传正文。\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":123}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )
            };
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Claude\n   litellm_params: {{model: anthropic/claude-demo, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Claude",
            "max_tokens": 32000,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(messages_continuation_text(&text), "续传正文。", "{text}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let events = messages_events(&text);
    let last_delta = events
        .iter()
        .rev()
        .find(|event| event["type"] == "message_delta")
        .unwrap();
    assert_eq!(last_delta["usage"]["output_tokens"], 20123, "{last_delta}");
    task.abort();
}

#[tokio::test]
async fn a_failed_continuation_hop_fails_over_to_a_sibling_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let call_log = calls.clone();
    let upstream = Router::new().fallback(
        move |uri: axum::http::Uri, Json(body): Json<Value>| {
            let call_log = call_log.clone();
            async move {
                let path = uri.path().to_owned();
                call_log.lock().unwrap().push(path.clone());
                let continuation = body["messages"]
                    .as_array()
                    .is_some_and(|messages| messages.len() > 1);
                if path.starts_with("/a") {
                    if continuation {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error": {"message": "insufficient_quota"}})),
                        )
                            .into_response();
                    }
                    return (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"第一段。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                    )
                        .into_response();
                }
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"续完。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response()
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: a1a1a1a1, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: b1b1b1b1, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(continuation_text(&text), "第一段。续完。", "{text}");
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("native_stream_continuation_failover"), "{log}");
    let failover = log
        .lines()
        .find(|line| line.contains("\"event\":\"native_stream_continuation_failover\""))
        .expect("continuation failover trace");
    assert!(failover.contains("insufficient_quota"), "{failover}");
    assert!(failover.contains("upstream-auth-or-balance"), "{failover}");
    let seen = calls.lock().unwrap();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(seen.last().unwrap().contains("/b/"), "{seen:?}");
    task.abort();
}

#[tokio::test]
async fn no_visible_text_sibling_hops_are_bounded_by_the_round_budget() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            let text = if n == 0 {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"先思考。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n"
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"又只思考。\",\"refusal\":\"x\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            };
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let mut model_list = String::new();
    for i in 0..9 {
        model_list.push_str(&format!(
            " - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/r{i}}}\n   model_info: {{id: a6a6a6a{i}, order: {i}, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
        ));
    }
    let raw = format!("general_settings: {{master_key: client}}\nmodel_list:\n{model_list}");
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "n": "2",
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = match tokio::time::timeout(std::time::Duration::from_secs(3), response.text()).await
    {
        Ok(text) => text.unwrap(),
        Err(_) => {
            eprintln!(
                "TIMEOUT calls={} log={}",
                calls.load(Ordering::SeqCst),
                fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default()
            );
            panic!("timed out")
        }
    };
    assert!(text.contains("upstream_stream_incomplete"), "{text}");
    assert!(!text.contains("\"finish_reason\":\"stop\""), "{text}");
    assert!(calls.load(Ordering::SeqCst) >= 4 && calls.load(Ordering::SeqCst) <= 10);
    task.abort();
}

#[tokio::test]
async fn continuation_with_empty_tools_recovers_from_an_upstream_error_frame() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let route_calls = calls.clone();
    let upstream = Router::new().fallback(
        move |axum::extract::OriginalUri(uri): axum::extract::OriginalUri, Json(_body): Json<Value>| {
            let route_calls = route_calls.clone();
            async move {
                let segment = uri.path().trim_matches('/').split('/').next().unwrap_or("").to_owned();
                let n = {
                    let mut calls = route_calls.lock().unwrap();
                    calls.push(segment.clone());
                    calls.len() - 1
                };
                let text = if n == 0 {
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"开头。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n"
                } else if n == 1 {
                    "data: {\"error\":{\"message\":\"upstream overloaded\",\"type\":\"server_error\",\"code\":\"overloaded_error\"}}\n\n"
                } else {
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"另一条线路完成。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                };
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    text,
                )
                    .into_response()
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            " - model_name: Continue\n",
            "   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/first}}\n",
            "   model_info: {{id: e1111111, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            " - model_name: Continue\n",
            "   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/second}}\n",
            "   model_info: {{id: e2222222, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(8), response.text())
        .await
        .expect("continuation must finish")
        .unwrap();
    assert_eq!(continuation_text(&text), "开头。另一条线路完成。", "{text}");
    assert!(!text.contains("upstream overloaded"), "{text}");
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["first", "first", "second"],
        "{calls:?}"
    );
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("native_stream_continuation_start"), "{log}");
    task.abort();
}

#[tokio::test]
async fn a_continuation_recovery_poll_that_fails_midstream_does_not_restart_sibling_hops() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            if n < 4 {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"temporarily unavailable"}})),
                )
                    .into_response();
            }
            // The poll's attempt starts a body and dies before any terminal frame.
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"又断了。\"}}]}\n\n",
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: a5a5a5a5, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: b5b5b5b5, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "1".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.05".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS".into(),
            "0.5".into(),
        ),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model": "Continue",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true
            }))
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(10), response.text())
        .await
        .unwrap()
        .unwrap();
    assert!(text.contains("又断了。"), "{text}");
    assert!(text.contains("upstream_stream_incomplete"), "{text}");
    assert!(!text.contains("\"finish_reason\":\"length\""), "{text}");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("native_stream_continuation_recovery_poll_start"),
        "{log}"
    );
    assert!(
        log.contains("native_stream_continuation_recovery_poll_error"),
        "{log}"
    );
    task.abort();
}

#[tokio::test]
async fn continuation_recovery_delivers_cooldown_before_retry_and_clears_on_disconnect() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let upstream = Router::new().fallback(move || {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        async move {
            if n == 0 {
                return (
                    [("content-type", "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                ).into_response();
            }
            (axum::http::StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{"message":"temporarily unavailable"}}))).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: a5a5a5a5, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: b5b5b5b5, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start_with_env(
        &raw,
        &[
            ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "8".into()),
            (
                "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
                "0.05".into(),
            ),
            (
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
                "1".into(),
            ),
            (
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
                "6".into(),
            ),
            (
                "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
                "0".into(),
            ),
        ],
    );
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Continue", "messages":[{"role":"user", "content":"hi"}],
            "stream":true, "metadata":{"request_id":"continuation-disconnect"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let recovery_path = server
        .dir
        .path()
        .join(".litellm-runtime/route-recovery-state.json");
    let key = "request:continuation-disconnect";
    let mut chunks = response.bytes_stream();
    let mut text = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !text.contains(": young_router route_recovery phase=cooldown attempt=0\n\n") {
            let chunk = chunks
                .next()
                .await
                .expect("stream ended before cooldown")
                .unwrap();
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    })
    .await
    .expect("no cooldown frame received while the pool is parked");
    assert_eq!(continuation_text(&text), "first", "{text}");
    let cooldown_document = runtime_document(&recovery_path);
    assert_eq!(
        cooldown_document["recoveries"][key]["status"], "waiting",
        "{cooldown_document}"
    );
    let waiting = runtime_document(&recovery_path);
    assert!(
        waiting["recoveries"][key]["cooldown_deployments"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "{waiting}"
    );
    drop(chunks);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while runtime_document(&recovery_path)["recoveries"]
            .get(key)
            .is_some()
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("abandoned continuation still appears in the recovery pane");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    task.abort();
}

#[tokio::test]
async fn a_silent_continuation_recovery_poll_attempt_stops_after_its_start_deadline() {
    stalled_continuation_recovery(false).await;
}

#[tokio::test]
async fn continuation_recovery_stops_during_a_long_cooldown_before_the_first_attempt() {
    stalled_continuation_recovery(true).await;
}

async fn stalled_continuation_recovery(long_cooldown: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            if n < 3 {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"temporarily unavailable"}})),
                )
                    .into_response();
            }
            std::future::pending::<axum::response::Response>().await
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: a5a5a5a5, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: b5b5b5b5, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        (
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(),
            if long_cooldown { "0.2" } else { "2" }.into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            if long_cooldown { "3" } else { "0.05" }.into(),
        ),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS".into(),
            "0.08".into(),
        ),
        ("YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS".into(), "1".into()),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model": "Continue",
                "messages": [{"role":"user", "content":"hi"}],
                "metadata": {"request_id": "continuation-deadline"},
                "stream": true
            }))
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_millis(1500), response.text())
        .await
        .expect("continuation poll did not stop")
        .unwrap();
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("native_stream_continuation_recovery_poll_start"),
        "{log}"
    );
    assert!(
        log.contains("native_stream_continuation_recovery_poll_error"),
        "{log}"
    );
    assert!(text.contains("upstream_stream_incomplete"), "{text}");
    assert_eq!(continuation_text(&text), "前半句。", "{text}");
    if long_cooldown {
        assert!(
            log.contains("route_recovery_poll_waiting_for_cooldown"),
            "{log}"
        );
        assert!(
            log.contains("route_recovery_poll_max_duration_reached"),
            "{log}"
        );
        assert!(!log.contains("route_recovery_poll_attempt_start"), "{log}");
        assert_eq!(calls.load(Ordering::SeqCst), 3, "{log}");
    } else {
        assert_eq!(calls.load(Ordering::SeqCst), 4, "{log}");
    }
    let cleared = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/route-recovery-state.json"),
    );
    assert!(
        cleared["recoveries"]
            .get("request:continuation-deadline")
            .is_none(),
        "{cleared}"
    );
    task.abort();
}

#[tokio::test]
async fn a_network_recovery_poll_outlives_the_configured_recovery_deadline() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let first_calls = Arc::new(AtomicUsize::new(0));
    let first_counter = first_calls.clone();
    let first_upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let first_counter = first_counter.clone();
        async move {
            if first_counter.fetch_add(1, Ordering::SeqCst) > 0 {
                std::future::pending::<axum::response::Response>().await
            } else {
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
            )
                .into_response()
            }
        }
    });
    let first_task =
        tokio::spawn(async move { axum::serve(listener, first_upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: a6a6a6a6, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: b6b6b6b6, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "0.2".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.01".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.05".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut chunks = response.bytes_stream();
    let mut text = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !text.contains("前半句。") {
            let chunk = chunks
                .next()
                .await
                .unwrap_or_else(|| panic!("stream ended before the first answer: {text}"))
                .unwrap();
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    })
    .await
    .unwrap();
    first_task.abort();
    let _ = first_task.await;
    let outage_started = std::time::Instant::now();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !text.contains("phase=network") {
            let chunk = chunks.next().await.expect("stream ended").unwrap();
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    })
    .await
    .expect("network recovery never opened its stream");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let recovered = Router::new().fallback(|| async {
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"网络恢复。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )
            .into_response()
    });
    let recovered_task =
        tokio::spawn(async move { axum::serve(listener, recovered).await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !text.contains("网络恢复。") {
            let chunk = chunks.next().await.expect("stream ended").unwrap();
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    })
    .await
    .expect("the network recovery poll did not survive beyond the deadline");
    assert!(outage_started.elapsed() >= std::time::Duration::from_millis(200));
    assert_eq!(continuation_text(&text), "前半句。网络恢复。", "{text}");
    assert!(!text.contains("upstream_stream_incomplete"), "{text}");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("native_stream_continuation_recovery_poll_start"),
        "{log}"
    );
    assert!(
        !log.contains("route_recovery_poll_max_duration_reached"),
        "{log}"
    );
    recovered_task.abort();
}

#[tokio::test]
async fn continuation_resume_policy_error_does_not_open_a_recovery_poll() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let n = call_counter.fetch_add(1, Ordering::SeqCst);
        async move {
            let is_continuation = body["messages"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["content"].as_str().is_some_and(|text| text.contains("previous answer was cut off"))));
            if !is_continuation && n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"Invalid parameter: temperature must be at most 2","type":"invalid_request_error","param":"temperature"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: e4e4e4e4, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: f5f5f5f5, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "2".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_CONTINUATION_ENABLED".into(),
            "1".into(),
        ),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let started = std::time::Instant::now();
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(3), response.text())
        .await
        .expect("policy=error refusal must not poll for the whole window")
        .unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1800),
        "{:?}",
        started.elapsed()
    );
    assert!(text.contains("前半句"), "{text}");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        !log.contains("native_stream_continuation_recovery_poll_start"),
        "{log}"
    );
    assert!(log.contains("native_stream_continuation_error"), "{log}");
    task.abort();
}

#[tokio::test]
async fn a_single_route_continuation_dispatch_failure_opens_the_recovery_poll() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            if n < 3 {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"temporarily unavailable"}})),
                )
                    .into_response();
            }
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"单路恢复。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c7c7c7c7, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        // The real router enforces a one-second floor on a cooldown wait.
        // Leave enough poll budget for two refused rounds plus the recovered
        // attempt when the suite is running under parallel load.
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "8".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.05".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(12), response.text())
        .await
        .expect("single-route continuation recovery did not finish")
        .unwrap();
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert_eq!(
        continuation_text(&text),
        "前半句。单路恢复。",
        "{text}\nupstream calls: {}\n{log}",
        calls.load(Ordering::SeqCst)
    );
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    assert_eq!(calls.load(Ordering::SeqCst), 4, "{log}");
    assert!(
        log.contains("native_stream_continuation_recovery_poll_start"),
        "{log}"
    );
    task.abort();
}

#[tokio::test]
async fn a_single_route_continuation_empty_pool_stops_when_the_route_is_exhausted() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{"message":"no deployments available for selected model"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c8c8c8c8, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "5".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.05".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let started = std::time::Instant::now();
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(2), response.text())
        .await
        .expect("single-route empty pool did not stop at its budget")
        .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert!(text.contains("upstream_stream_incomplete"), "{text}");
    assert_eq!(continuation_text(&text), "前半句。", "{text}");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("route_recovery_poll_single_route_exhausted"),
        "{log}"
    );
    assert!(
        !log.contains("route_recovery_poll_single_route_cannot_progress"),
        "{log}"
    );
    let state = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/route-recovery-state.json"),
    );
    assert!(
        state["recoveries"]
            .as_object()
            .is_none_or(|rows| rows.is_empty()),
        "{state}"
    );
    task.abort();
}

#[tokio::test]
async fn a_single_route_continuation_router_cooldown_waits_are_bounded() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{"message":"no deployments available for selected model, try again in 1 seconds"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c9c9c9c9, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "4".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.01".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.05".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(6), response.text())
        .await
        .expect("router cooldown budget did not finish")
        .unwrap();
    assert!(text.contains("upstream_stream_incomplete"), "{text}");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert_eq!(
        log.matches("route_recovery_poll_router_cooldown_wait")
            .count(),
        2,
        "{log}"
    );
    assert!(
        log.contains("route_recovery_poll_router_cooldown_exhausted"),
        "{log}"
    );
    task.abort();
}

#[tokio::test]
async fn a_continuation_recovery_poll_cycles_orders_after_an_exhausted_pool() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let call_counter = calls.clone();
    let body_log = bodies.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let call_counter = call_counter.clone();
        let body_log = body_log.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            body_log.lock().unwrap().push(body);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            if n < 5 {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"No deployments available for selected model."}})),
                )
                    .into_response();
            }
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"按订单恢复。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/one}}\n   model_info: {{id: a1111111, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/two}}\n   model_info: {{id: b2222222, order: 2, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/three}}\n   model_info: {{id: c3333333, order: 3, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "3".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.05".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "_target_order": 3
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(4), response.text())
        .await
        .expect("exhausted-pool recovery did not finish")
        .unwrap();
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert_eq!(
        continuation_text(&text),
        "前半句。按订单恢复。",
        "{text}\n{log}"
    );
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    let seen = bodies.lock().unwrap();
    assert!(
        seen.iter()
            .all(|body| body.get("_route_recovery_forced_target_order").is_none()),
        "{seen:#?}"
    );
    let orders: Vec<f64> = log
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str::<Value>(payload).ok())
        .filter(|trace| trace["event"] == "route_recovery_poll_attempt_start")
        .filter_map(|trace| {
            trace["_target_order"]
                .as_f64()
                .or_else(|| trace["target_order"].as_f64())
        })
        .collect();
    assert_eq!(orders, vec![2.0, 3.0], "{log}");
    assert_eq!(
        log.matches("route_recovery_poll_attempt_start").count(),
        2,
        "the excluded sibling must be reopened by the pool refresh\n{log}"
    );
    assert_eq!(
        log.matches("route_recovery_poll_success").count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.matches("route_recovery_poll_route_pool_reset").count(),
        1,
        "{log}"
    );
    task.abort();
}

#[tokio::test]
async fn a_continuation_recovery_poll_stops_on_a_context_size_error() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            if n < 3 {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"temporarily unavailable"}})),
                )
                    .into_response();
            }
            (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"This model's maximum context length is 128000 tokens. However, you requested about 200000 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: cb10cb10, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "4".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.25".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let started = std::time::Instant::now();
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(4), response.text())
        .await
        .expect("context-size refusal must end the recovery poll")
        .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert!(text.contains("upstream_stream_incomplete"), "{text}");
    assert_eq!(continuation_text(&text), "前半句。", "{text}");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert_eq!(calls.load(Ordering::SeqCst), 4, "{log}");
    assert!(
        log.contains("route_recovery_poll_context_size_error"),
        "{log}"
    );
    // One poll receives the second 429. The next one reaches the upstream
    // context error directly, with no empty round spent on a cooling route.
    assert!(
        log.contains("route_recovery_poll_waiting_for_cooldown"),
        "{log}"
    );
    let attempts = log.matches("route_recovery_poll_attempt_start").count();
    assert_eq!(attempts, 2, "{log}");
    assert!(!log.contains("route_recovery_poll_terminal_error"), "{log}");
    task.abort();
}

#[tokio::test]
async fn a_thinking_replay_contract_refusal_excludes_its_route_in_the_recovery_poll() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let call_counter = calls.clone();
    let body_log = bodies.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let call_counter = call_counter.clone();
        let body_log = body_log.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            body_log.lock().unwrap().push(body);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            if n == 1 || n == 2 {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"temporarily unavailable"}})),
                )
                    .into_response();
            }
            if n == 3 {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"the reasoning_text in the thinking mode must be passed back to the api."}})),
                )
                    .into_response();
            }
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"换路恢复。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: c5c5c5c5, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: d6d6d6d6, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "4".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.25".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
        (
            "YOUNG_ROUTER_RECOVERY_POLICY_REQUEST_ERROR".into(),
            "".into(),
        ),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(4), response.text())
        .await
        .expect("thinking-replay exclusion should let the next poll attempt succeed")
        .unwrap();
    assert_eq!(continuation_text(&text), "前半句。换路恢复。", "{text}");
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("route_recovery_poll_route_excluded"), "{log}");
    assert!(
        log.contains("\"excluded_deployment_ids\":[\"c5c5c5c5\"]"),
        "{log}"
    );
    assert!(log.contains("\"deployment_id\":\"d6d6d6d6\""), "{log}");
    // Both routes cool down. The first poll must go upstream immediately
    // after the wait, and only its thinking refusal excludes that route.
    let poll = log
        .split_once("native_stream_continuation_recovery_poll_start")
        .unwrap()
        .1;
    assert!(
        poll.contains("route_recovery_poll_waiting_for_cooldown"),
        "{log}"
    );
    let selected: Vec<String> = poll
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, value)| serde_json::from_str::<Value>(value).ok())
        .filter(|event| event["event"] == "selected_deployment")
        .map(|event| event["deployment"]["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(selected, ["c5c5c5c5", "d6d6d6d6"], "{log}");
    assert_eq!(
        log.matches("route_recovery_poll_attempt_start").count(),
        2,
        "{log}"
    );
    assert_eq!(
        log.matches("route_recovery_poll_route_excluded").count(),
        1,
        "{log}"
    );
    assert!(!log.contains("route_recovery_poll_terminal_error"), "{log}");
    task.abort();
}

#[tokio::test]
async fn a_continuation_recovery_poll_attempt_empty_schedules_the_next_attempt() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            if n < 3 {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"temporarily unavailable"}})),
                )
                    .into_response();
            }
            if n == 3 {
                return axum::response::Response::builder()
                    .status(axum::http::StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from("data: [DONE]\n\n"))
                    .unwrap();
            }
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"空轮后恢复。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: ca10ca10, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: db20db20, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "4".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.05".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(4), response.text())
        .await
        .expect("an empty poll attempt must schedule the next attempt")
        .unwrap();
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert_eq!(
        continuation_text(&text),
        "前半句。空轮后恢复。",
        "{text}\n{log}"
    );
    assert_eq!(continuation_reasons(&text), vec!["stop"]);
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    assert!(log.contains("route_recovery_poll_attempt_empty"), "{log}");
    assert!(log.contains("route_recovery_poll_success"), "{log}");
    assert!(!log.contains("route_recovery_poll_terminal_error"), "{log}");
    task.abort();
}

#[tokio::test]
async fn a_continuation_recovery_poll_empty_attempt_applies_the_opening_thinking_replay_exclusion()
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            if n <= 2 {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"the reasoning_text in the thinking mode must be passed back to the api."}})),
                )
                    .into_response();
            }
            if n == 3 {
                return axum::response::Response::builder()
                    .status(axum::http::StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from("data: [DONE]\n\n"))
                    .unwrap();
            }
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"换路恢复。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: cc10cc10, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: dd20dd20, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "4".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "1".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS".into(),
            "0.05".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(4), response.text())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the opening thinking-replay exclusion must lead to a sibling: {}",
                fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default()
            )
        })
        .unwrap();
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert_eq!(
        continuation_text(&text),
        "前半句。换路恢复。",
        "{text}\n{log}"
    );
    assert!(log.contains("route_recovery_poll_attempt_empty"), "{log}");
    assert!(log.contains("route_recovery_poll_route_excluded"), "{log}");
    assert!(!log.contains("route_recovery_poll_terminal_error"), "{log}");
    task.abort();
}

#[tokio::test]
async fn a_concluded_structured_answer_declines_continuation_with_a_trace() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            assert_eq!(n, 0, "a concluded structure must not be continued");
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"<ul><li>一</li></ul>\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: ce10ce10, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("<ul><li>一</li></ul>"), "{text}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("native_stream_continuation_declined"), "{log}");
    assert!(!log.contains("native_stream_continuation_start"), "{log}");
    task.abort();
}

#[tokio::test]
async fn continuation_recovery_honors_the_server_policy_setting() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error":{"message":"upstream backend failed"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: ab11ab11, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: bc22bc22, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "2".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        ("YOUNG_ROUTER_RECOVERY_POLICY_SERVER".into(), "error".into()),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "0".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_CONTINUATION_ENABLED".into(),
            "1".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let started = std::time::Instant::now();
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(3), response.text())
        .await
        .expect("policy=error server refusal must not poll")
        .unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1500),
        "elapsed={:?} calls={}",
        started.elapsed(),
        calls.load(Ordering::SeqCst)
    );
    assert_eq!(continuation_text(&text), "前半句。", "{text}");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("native_stream_continuation_error"), "{log}");
    assert!(
        !log.contains("native_stream_continuation_recovery_poll_start"),
        "{log}"
    );
    task.abort();
}

#[tokio::test]
async fn continuation_recovery_excludes_the_sibling_that_failed_the_fallback_hop() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(
        move |axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
              Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response(),
                1 | 2 => (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"temporarily unavailable"}})),
                )
                    .into_response(),
                3 => (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    if uri.path().trim_matches('/').split('/').next() == Some("a") {
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"原路恢复。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                    } else {
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"错误换路。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                    },
                )
                    .into_response(),
                _ => (
                    axum::http::StatusCode::BAD_GATEWAY,
                    Json(json!({"error":{"message":"unexpected extra upstream attempt"}})),
                )
                    .into_response(),
            }
        }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{id: ac11ac11, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/b}}\n   model_info: {{id: bd22bd22, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "2".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "0".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(4), response.text())
        .await
        .expect("continuation recovery did not recover on the released route")
        .unwrap();
    assert_eq!(
        continuation_text(&text),
        "前半句。原路恢复。",
        "{text}\n{}",
        fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default()
    );
    assert!(!text.contains("错误换路"), "{text}");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("route_recovery_poll_route_pool_reset"),
        "{log}"
    );
    task.abort();
}

#[tokio::test]
async fn continuation_recovery_treats_a_context_error_frame_as_terminal_without_empty_trace() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let call_counter = calls.clone();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let call_counter = call_counter.clone();
        async move {
            let n = call_counter.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"前半句。\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response(),
                1 => (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"temporarily unavailable"}})),
                )
                    .into_response(),
                _ => (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"error\":{\"type\":\"invalid_request_error\",\"message\":\"maximum context length exceeded\"}}\n\n",
                )
                    .into_response(),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: cf11cf11, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let extra: Vec<(String, String)> = vec![
        ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "3".into()),
        (
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS".into(),
            "0.02".into(),
        ),
        (
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
            "0".into(),
        ),
        (
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS".into(),
            "0".into(),
        ),
        ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "0".into()),
    ];
    let server = Server::start_with_env(&raw, &extra);
    let started = std::time::Instant::now();
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Continue",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = tokio::time::timeout(std::time::Duration::from_secs(3), response.text())
        .await
        .expect("context error frame must end the recovery poll")
        .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(continuation_text(&text), "前半句。", "{text}");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert_eq!(
        log.matches("route_recovery_poll_context_size_error")
            .count(),
        1,
        "{log}"
    );
    assert!(!log.contains("route_recovery_poll_attempt_empty"), "{log}");
    assert!(!log.contains("route_recovery_poll_terminal_error"), "{log}");
    task.abort();
}
