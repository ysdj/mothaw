use super::*;
use axum::{
    Json, Router,
    body::Body,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn pre_output_stream_idle_timeout_retries_the_next_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let first_hits = Arc::new(AtomicUsize::new(0));
    let second_hits = Arc::new(AtomicUsize::new(0));
    let first_counter = first_hits.clone();
    let second_counter = second_hits.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let first_counter = first_counter.clone();
        let second_counter = second_counter.clone();
        async move {
            let model = body["model"].as_str().unwrap_or_default();
            if model.contains("upstream-one") {
                first_counter.fetch_add(1, Ordering::SeqCst);
                // Pass the gateway's first-frame gate without delivering an
                // opening, reasoning or answer event, then go silent so the
                // stream idle timeout fires inside the delivery loop.
                let probe: Result<axum::body::Bytes, std::io::Error> =
                    Ok(axum::body::Bytes::from_static(b"data: {\"type\":\"probe\"}\n\n"));
                let stream = futures_util::stream::once(std::future::ready(probe)).chain(
                    futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>(),
                );
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap();
            }
            second_counter.fetch_add(1, Ordering::SeqCst);
            let completed = json!({
                "type":"response.completed",
                "response":{
                    "id":"resp-fallback",
                    "object":"response",
                    "status":"completed",
                    "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"recovered"}]}]
                }
            });
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], format!("data: {completed}\n\n")).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Fallback\n   litellm_params: {{model: openai/upstream-one, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1111111, order: 1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: Fallback\n   litellm_params: {{model: openai/upstream-two, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b2222222, order: 2, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let send = || {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model":"Fallback",
                "input":"hello",
                "stream":true,
                "stream_idle_timeout_seconds":0.05
            }))
            .send()
    };
    let key = "YOUNG_ROUTER_RECOVERY_POLICY_STREAM_IDLE_TIMEOUT";
    server.apply_runtime_setting(key, "error").await;
    let stopped = send().await.unwrap().text().await.unwrap();
    assert!(stopped.contains("stream_idle_timeout"));
    assert_eq!(second_hits.load(Ordering::SeqCst), 0);
    server.apply_runtime_setting(key, "recovery").await;
    let response = send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("recovered"), "{text}");
    assert!(text.contains("\"type\":\"response.created\""), "{text}");
    assert!(!text.contains("resp-fallback"), "{text}");
    assert_eq!(first_hits.load(Ordering::SeqCst), 2);
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("streaming_error_fallback_start"), "{log}");
    assert!(log.contains("\"method\":\"aresponses\""), "{log}");
    assert!(log.contains("\"target_order\":1.0"), "{log}");
    assert!(
        log.contains("\"excluded_deployment_ids\":[\"a1111111\"]"),
        "{log}"
    );
    assert!(log.contains("\"request\":{"), "{log}");
    server
        .apply_runtime_setting("YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES", "1")
        .await;
    server.apply_runtime_setting(key, "recovery_cooldown").await;
    for _ in 0..2 {
        assert!(
            send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
                .contains("recovered")
        );
    }
    assert_eq!(first_hits.load(Ordering::SeqCst), 3);
    assert_eq!(second_hits.load(Ordering::SeqCst), 3);
    task.abort();
}

fn fallback_config(addr: std::net::SocketAddr) -> String {
    format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Fallback\n   litellm_params: {{model: openai/upstream-one, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1111111, order: 1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: Fallback\n   litellm_params: {{model: openai/upstream-two, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b2222222, order: 2, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    )
}

#[tokio::test]
async fn opaque_upstream_400_tries_a_sibling_without_cooling_request_errors() {
    for (message, expected_status, first_count, second_count) in [
        ("Upstream error: 400", StatusCode::OK, 2, 2),
        ("max_tokens is required", StatusCode::BAD_REQUEST, 2, 0),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let first_hits = Arc::new(AtomicUsize::new(0));
        let second_hits = Arc::new(AtomicUsize::new(0));
        let first_counter = first_hits.clone();
        let second_counter = second_hits.clone();
        let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
            let first_counter = first_counter.clone();
            let second_counter = second_counter.clone();
            async move {
                if body["model"] == "upstream-one" {
                    first_counter.fetch_add(1, Ordering::SeqCst);
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"type":"error","error":{"type":"invalid_request_error","message":message}})),
                    ).into_response();
                }
                second_counter.fetch_add(1, Ordering::SeqCst);
                completed_response("resp-recovered")
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let server = Server::start(&fallback_config(addr));
        server
            .apply_runtime_setting("YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES", "1")
            .await;
        for _ in 0..2 {
            let response = server.http.post(format!("{}/v1/messages", server.base))
                .bearer_auth("client")
                .json(&json!({"model":"Fallback","max_tokens":64,"messages":[{"role":"user","content":"hello"}],"stream":true}))
                .send().await.unwrap();
            assert_eq!(response.status(), expected_status);
            let text = response.text().await.unwrap();
            if expected_status == StatusCode::OK {
                assert!(text.contains("recovered"), "{text}");
                assert!(text.contains("message_stop"), "{text}");
            }
        }
        assert_eq!(first_hits.load(Ordering::SeqCst), first_count);
        assert_eq!(second_hits.load(Ordering::SeqCst), second_count);
        task.abort();
    }
}

#[tokio::test]
async fn temporary_400_refusal_cools_the_failed_deployment() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let first_hits = Arc::new(AtomicUsize::new(0));
    let second_hits = Arc::new(AtomicUsize::new(0));
    let first_counter = first_hits.clone();
    let second_counter = second_hits.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let first_counter = first_counter.clone();
        let second_counter = second_counter.clone();
        async move {
            if body["model"] == "upstream-one" {
                first_counter.fetch_add(1, Ordering::SeqCst);
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"code":"invalid_request","type":"invalid_request_error","message":"Service temporarily unavailable"}})),
                ).into_response();
            }
            second_counter.fetch_add(1, Ordering::SeqCst);
            completed_response("resp-recovered")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&fallback_config(addr));
    server
        .apply_runtime_setting("YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES", "1")
        .await;
    for _ in 0..2 {
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Fallback","input":"hello","stream":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let text = response.text().await.unwrap();
        assert!(text.contains("response.completed"), "{text}");
        assert!(text.contains("recovered"), "{text}");
    }
    assert_eq!(first_hits.load(Ordering::SeqCst), 1);
    assert_eq!(second_hits.load(Ordering::SeqCst), 2);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
    assert!(log.contains("deployment_cooldown_started"), "{log}");
    task.abort();
}

#[tokio::test]
async fn bridged_stream_failure_preserves_partial_output_and_cools_for_the_next_request() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let first_hits = Arc::new(AtomicUsize::new(0));
    let second_hits = Arc::new(AtomicUsize::new(0));
    let first_counter = first_hits.clone();
    let second_counter = second_hits.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let first_counter = first_counter.clone();
        let second_counter = second_counter.clone();
        async move {
            if body["model"] == "upstream-one" {
                if first_counter.fetch_add(1, Ordering::SeqCst) == 1 {
                    return completed_response("resp-healthy-between-failures");
                }
                let events = [
                    json!({"type":"response.created","response":{"id":"resp-partial","object":"response","status":"in_progress","output":[]}}),
                    json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-partial","type":"message","role":"assistant","status":"in_progress","content":[]}}),
                    json!({"type":"response.content_part.added","item_id":"msg-partial","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
                    json!({"type":"response.output_text.delta","item_id":"msg-partial","output_index":0,"content_index":0,"delta":"partial answer"}),
                    json!({"type":"response.failed","response":{"id":"resp-partial","status":"failed","error":{"code":"upstream_error","message":"Upstream request failed"}}}),
                ];
                let text = events.iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect::<String>();
                return ([("content-type", "text/event-stream")], text).into_response();
            }
            second_counter.fetch_add(1, Ordering::SeqCst);
            completed_response("resp-recovered")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&fallback_config(addr));
    server
        .apply_runtime_setting("YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES", "2")
        .await;
    let send = || {
        server.http.post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Fallback","max_tokens":64,"messages":[{"role":"user","content":"hello"}],"stream":true}))
        .send()
    };
    for index in 0..3 {
        let first = send().await.unwrap().text().await.unwrap();
        assert!(first.contains("partial answer"), "{first}");
        assert!(first.contains("Upstream request failed"), "{first}");
        assert!(!first.contains("recovered"), "{first}");
        assert_eq!(second_hits.load(Ordering::SeqCst), 0);
        if index == 0 {
            let healthy = send().await.unwrap().text().await.unwrap();
            assert!(healthy.contains("recovered"), "{healthy}");
            assert!(healthy.contains("message_stop"), "{healthy}");
            assert_eq!(second_hits.load(Ordering::SeqCst), 0);
        }
    }
    let second = send().await.unwrap().text().await.unwrap();
    assert!(second.contains("recovered"), "{second}");
    assert!(second.contains("message_stop"), "{second}");
    assert_eq!(first_hits.load(Ordering::SeqCst), 4);
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);
    task.abort();
}

fn completed_response(id: &str) -> Response {
    let completed = json!({
        "type":"response.completed",
        "response":{
            "id":id,
            "object":"response",
            "status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"recovered"}]}]
        }
    });
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {completed}\n\n"),
    )
        .into_response()
}

#[tokio::test]
async fn non_stream_synthetic_timeout_and_tool_markup_fail_over() {
    for bad_answer in [
        json!({"id":"chatcmpl-timeout-guard","choices":[{"message":{"role":"assistant","content":"[req_demo] **Request exceeded 4 min limit** Recommended tools: CLI"}}]}),
        json!({"id":"chatcmpl-leak","choices":[{"message":{"role":"assistant","content":"<|DSLM|>secret</| DSLM | calls>"}}]}),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let first_hits = Arc::new(AtomicUsize::new(0));
        let second_hits = Arc::new(AtomicUsize::new(0));
        let first_counter = first_hits.clone();
        let second_counter = second_hits.clone();
        let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
            let first_counter = first_counter.clone();
            let second_counter = second_counter.clone();
            let bad_answer = bad_answer.clone();
            async move {
                if body["model"].as_str().unwrap_or_default().contains("upstream-one") {
                    first_counter.fetch_add(1, Ordering::SeqCst);
                    return Json(bad_answer).into_response();
                }
                second_counter.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "id":"resp-recovered",
                    "object":"response",
                    "status":"completed",
                    "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"recovered"}]}]
                })).into_response()
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let server = Server::start(&fallback_config(addr));
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Fallback","input":"hello"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value: Value = response.json().await.unwrap();
        assert!(value.to_string().contains("recovered"), "{value}");
        assert!(!value.to_string().contains("timeout-guard"), "{value}");
        assert!(!value.to_string().contains("DSLM"), "{value}");
        assert_eq!(first_hits.load(Ordering::SeqCst), 1);
        assert_eq!(second_hits.load(Ordering::SeqCst), 1);
        task.abort();
    }
}

#[tokio::test]
async fn clean_eof_before_a_terminal_retries_the_next_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| async move {
        if body["model"]
            .as_str()
            .unwrap_or_default()
            .contains("upstream-one")
        {
            let probe: Result<axum::body::Bytes, std::io::Error> = Ok(
                axum::body::Bytes::from_static(b"data: {\"type\":\"probe\"}\n\n"),
            );
            return Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(futures_util::stream::once(
                    std::future::ready(probe),
                )))
                .unwrap();
        }
        completed_response("resp-eof-fallback")
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&fallback_config(addr));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Fallback","input":"hello","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("\"type\":\"response.created\""), "{text}");
    assert!(!text.contains("resp-eof-fallback"), "{text}");
    assert!(text.contains("recovered"), "{text}");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("streaming_error_fallback_start"), "{log}");
    task.abort();
}

#[tokio::test]
async fn body_read_error_before_a_terminal_retries_the_next_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| async move {
        if body["model"]
            .as_str()
            .unwrap_or_default()
            .contains("upstream-one")
        {
            let chunks: Vec<Result<axum::body::Bytes, std::io::Error>> = vec![
                Ok(axum::body::Bytes::from_static(
                    b"data: {\"type\":\"probe\"}\n\n",
                )),
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "connection reset by peer",
                )),
            ];
            return Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(futures_util::stream::iter(chunks)))
                .unwrap();
        }
        completed_response("resp-read-fallback")
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&fallback_config(addr));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Fallback","input":"hello","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("\"type\":\"response.created\""), "{text}");
    assert!(!text.contains("resp-read-fallback"), "{text}");
    assert!(text.contains("recovered"), "{text}");
    task.abort();
}

#[tokio::test]
async fn repeated_pre_output_timeouts_advance_through_each_excluded_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hit_counter = hits.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let hits = hit_counter.clone();
        async move {
            let model = body["model"].as_str().unwrap_or_default();
            if model.contains("upstream-one") || model.contains("upstream-two") {
                hits.fetch_add(1, Ordering::SeqCst);
                let probe: Result<axum::body::Bytes, std::io::Error> = Ok(
                    axum::body::Bytes::from_static(b"data: {\"type\":\"probe\"}\n\n"),
                );
                let stream =
                    futures_util::stream::once(std::future::ready(probe))
                        .chain(futures_util::stream::pending::<
                            Result<axum::body::Bytes, std::io::Error>,
                        >());
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap();
            }
            completed_response("resp-third")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Fallback\n   litellm_params: {{model: openai/upstream-one, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1111111, order: 1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: Fallback\n   litellm_params: {{model: openai/upstream-two, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b2222222, order: 2, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: Fallback\n   litellm_params: {{model: openai/upstream-three, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c3333333, order: 3, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Fallback","input":"hello","stream":true,"stream_idle_timeout_seconds":0.05}))
        .send()
        .await
        .unwrap();
    let text = response.text().await.unwrap();
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(text.contains("response.completed"), "{text}\n{log}");
    assert!(!text.contains("resp-third"), "{text}\n{log}");
    assert_eq!(hits.load(Ordering::SeqCst), 2, "{text}");
    assert_eq!(
        log.matches("streaming_error_fallback_start").count(),
        2,
        "{log}"
    );
    task.abort();
}

#[tokio::test]
async fn no_deployments_400_response_retries_the_next_stream_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| async move {
        if body["model"]
            .as_str()
            .unwrap_or_default()
            .contains("upstream-one")
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"No deployments available for selected model"}})),
            )
                .into_response();
        }
        completed_response("resp-eligible")
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&fallback_config(addr));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Fallback","input":"hello","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("response.completed"), "{text}");
    assert!(!text.contains("resp-eligible"), "{text}");
    assert!(text.contains("recovered"), "{text}");
    task.abort();
}

#[tokio::test]
async fn mid_stream_sse_error_frame_before_output_retries_the_next_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let first_hits = Arc::new(AtomicUsize::new(0));
    let second_hits = Arc::new(AtomicUsize::new(0));
    let first_counter = first_hits.clone();
    let second_counter = second_hits.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let first_counter = first_counter.clone();
        let second_counter = second_counter.clone();
        async move {
            if body["model"]
                .as_str()
                .unwrap_or_default()
                .contains("upstream-one")
            {
                first_counter.fetch_add(1, Ordering::SeqCst);
                return (
                    [("content-type", "text/event-stream")],
                    "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"upstream_error\",\"message\":\"Upstream access forbidden, please contact administrator\"}}\n\n",
                )
                    .into_response();
            }
            second_counter.fetch_add(1, Ordering::SeqCst);
            completed_response("resp-midstream-error-fallback")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&fallback_config(addr));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Fallback","input":"hello","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("response.completed"), "{text}");
    assert!(!text.contains("resp-midstream-error-fallback"), "{text}");
    assert!(text.contains("recovered"), "{text}");
    assert_eq!(first_hits.load(Ordering::SeqCst), 1);
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("streaming_error_fallback_start"), "{log}");
    assert!(log.contains("upstream-channel-refused"), "{log}");
    task.abort();
}

#[tokio::test]
async fn messages_generic_processing_failure_tries_remaining_responses_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = calls.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let model = body["model"].as_str().unwrap();
            seen.lock().unwrap().push(model.to_owned());
            match model {
                "upstream-one" => StatusCode::BAD_GATEWAY.into_response(),
                "upstream-two" => (StatusCode::BAD_REQUEST, Json(json!({"error":{
                    "type":"invalid_request_error",
                    "message":"The request could not be processed. Please review your input and try again."
                }}))).into_response(),
                _ => completed_response("resp-third"),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = fallback_config(addr)
        + &format!(
            " - model_name: Fallback\n   litellm_params: {{model: openai/third, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c3333333, order: 3, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
        );
    let server = Server::start(&config);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Fallback","max_tokens":64,"stream":true,
            "messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert_eq!(text.matches("event: message_stop").count(), 1);
    assert_eq!(
        *calls.lock().unwrap(),
        ["upstream-one", "upstream-two", "third"]
    );
    task.abort();
}

#[tokio::test]
async fn sticky_messages_http_403_before_stream_retries_the_next_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let first_hits = Arc::new(AtomicUsize::new(0));
    let second_hits = Arc::new(AtomicUsize::new(0));
    let first_counter = first_hits.clone();
    let second_counter = second_hits.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let first_counter = first_counter.clone();
        let second_counter = second_counter.clone();
        async move {
            if body["model"].as_str().unwrap_or_default().contains("upstream-one") {
                match first_counter.fetch_add(1, Ordering::SeqCst) {
                    0 | 2 => return completed_response("resp-first"),
                    1 => return (StatusCode::FORBIDDEN, "content policy violation").into_response(),
                    _ => {}
                }
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({"error":{"message":"Request rejected by upstream policy","type":"permission_error"}})),
                )
                    .into_response();
            }
            second_counter.fetch_add(1, Ordering::SeqCst);
            completed_response("resp-http-403-fallback")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start_with_env(
        &fallback_config(addr),
        &[(
            "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY".into(),
            "1".into(),
        )],
    );
    let send = || {
        server
            .http
            .post(format!("{}/v1/messages", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model":"Fallback", "messages":[{"role":"user","content":"hi"}],
                "metadata":{"session_id":"sticky-403"}, "max_tokens":64, "stream":true
            }))
            .send()
    };
    let first = send().await.unwrap().text().await.unwrap();
    assert!(first.contains("event: message_stop"));
    assert_eq!(send().await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(first_hits.load(Ordering::SeqCst), 2);
    assert_eq!(second_hits.load(Ordering::SeqCst), 0);
    // The terminal error cleared affinity. Establish it again before the retryable 403.
    assert!(
        send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("event: message_stop")
    );
    let response = send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert_eq!(text.matches("event: message_stop").count(), 1);
    assert_eq!(first_hits.load(Ordering::SeqCst), 4);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
    assert_eq!(log.matches("\"session_affinity_applied\":true").count(), 2);
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn mid_stream_sse_request_error_frame_stops_while_context_refusal_retries_same_route() {
    for message in [
        "This model's maximum context length is 128000 tokens.",
        "invalid_request_error: unknown parameter 'foo'",
    ] {
        let expect_context_retry = message.contains("maximum context length");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        let expected_message = message.to_owned();
        let upstream_message = expected_message.clone();
        let upstream = Router::new().fallback(move |_body: Json<Value>| {
            let seen = seen.clone();
            let message = upstream_message.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                let frame = json!({"type":"error","error":{"type":"invalid_request_error","message":message}});
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {frame}\n\n"),
                )
                    .into_response()
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let server = Server::start(&fallback_config(addr));
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Fallback","input":"hello","stream":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let text = response.text().await.unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            if expect_context_retry { 2 } else { 1 },
            "{expected_message}: {text}"
        );
        let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
        assert_eq!(
            log.contains("responses_context_truncation_fallback_start"),
            expect_context_retry,
            "{expected_message}: {log}"
        );
        assert!(
            !log.contains("streaming_error_fallback_start"),
            "{expected_message}: {log}"
        );
        task.abort();
    }
}
