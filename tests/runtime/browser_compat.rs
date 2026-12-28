use super::*;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use std::sync::{Arc, Mutex};

const CLOUDFLARE_BLOCK: &str = "Cloudflare Error 1010: Access denied. The site owner has blocked access based on your browser's signature.";

fn browser_config(addr: std::net::SocketAddr) -> String {
    format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Browser\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    )
}

fn chat_answer() -> Response {
    Json(json!({
        "id": "chat_1",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
    }))
    .into_response()
}

#[tokio::test]
async fn cloudflare_browser_signature_block_retries_with_browser_headers() {
    let seen = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
    let captured = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            move |State(seen): State<Arc<Mutex<Vec<HeaderMap>>>>, headers: HeaderMap| async move {
                let first = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(headers);
                    seen.len() == 1
                };
                if first {
                    (
                        StatusCode::FORBIDDEN,
                        [(axum::http::header::CONTENT_TYPE, "text/plain")],
                        CLOUDFLARE_BLOCK,
                    )
                        .into_response()
                } else {
                    chat_answer()
                }
            },
        )
        .with_state(captured);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    // Exercise JSON negotiation even when non-streaming clients default to SSE upstream.
    let server = Server::start_with_env(
        &browser_config(addr),
        &[(
            "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING".into(),
            "false".into(),
        )],
    );
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .header("user-agent", "Python-urllib/3.9")
        .json(&json!({"model": "Browser", "messages": [{"role": "user", "content": "hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0]["user-agent"], "Python-urllib/3.9");
    assert!(
        seen[1]["user-agent"]
            .to_str()
            .unwrap()
            .starts_with("Mozilla/5.0"),
        "{:?}",
        seen[1]["user-agent"]
    );
    assert_eq!(seen[1]["accept"], "application/json, text/plain, */*");
    assert_eq!(seen[1]["accept-language"], "en-US,en;q=0.9");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("browser_compatible_headers_retry_start"),
        "{log}"
    );
    task.abort();
}

#[tokio::test]
async fn cloudflare_browser_signature_block_retries_only_once() {
    let seen = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
    let captured = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            move |State(seen): State<Arc<Mutex<Vec<HeaderMap>>>>, headers: HeaderMap| async move {
                seen.lock().unwrap().push(headers);
                (
                    StatusCode::FORBIDDEN,
                    [(axum::http::header::CONTENT_TYPE, "text/plain")],
                    CLOUDFLARE_BLOCK,
                )
                    .into_response()
            },
        )
        .with_state(captured);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server::start(&browser_config(addr));
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .header("user-agent", "codex-local/1.2.3")
        .json(&json!({"model": "Browser", "messages": [{"role": "user", "content": "hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0]["user-agent"], "codex-local/1.2.3");
    assert!(
        seen[1]["user-agent"]
            .to_str()
            .unwrap()
            .starts_with("Mozilla/5.0")
    );
    task.abort();
}
