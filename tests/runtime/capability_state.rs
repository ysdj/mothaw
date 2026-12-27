use super::*;
use axum::http::{StatusCode, Uri};
use axum::response::IntoResponse;
use axum::{Json, Router};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

fn route_trace_records(server: &Server) -> Vec<Value> {
    std::fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn chat_ok() -> Value {
    json!({
        "id":"chatcmpl-capability",
        "object":"chat.completion",
        "choices":[{
            "index":0,
            "message":{"role":"assistant","content":"ok"},
            "finish_reason":"stop"
        }],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
    })
}

#[tokio::test]
async fn cached_image_tool_rejection_skips_the_route_on_later_requests() {
    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri, Json(_body): Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.lock().unwrap().push(uri.path().to_owned());
            Json(chat_ok()).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/a/v1, order: 0}}\n   model_info: {{id: a1a1a1a1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://{addr}/b/v1, order: 1}}\n   model_info: {{id: b1b1b1b1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let s = Server::start(&raw);
    let path = s
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    runtime_store::state::record_image_tool_unsupported(
        &path,
        "id:a1a1a1a1",
        json!({"detected_at": now(), "expires_at": now() + 600.0}),
        now(),
    )
    .unwrap();

    let response = s
        .http
        .post(format!("{}/v1/chat/completions", s.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "messages":[{"role":"user","content":"draw"}],
            "tools":[{"type":"image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        hits.lock().unwrap().iter().all(|path| path.contains("/b/")),
        "{:?}",
        hits.lock().unwrap()
    );
    task.abort();
}

#[tokio::test]
async fn image_tool_rejection_is_recorded_and_falls_back() {
    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri, Json(_body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let path = uri.path().to_owned();
            seen.lock().unwrap().push(path.clone());
            if path.contains("/a/") {
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"error":{"message":"invalid_request_error: unsupported tool type image_generation"}})),
                )
                    .into_response()
            } else {
                Json(chat_ok()).into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/a/v1, order: 0}}\n   model_info: {{id: a1a1a1a2, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://{addr}/b/v1, order: 1}}\n   model_info: {{id: b1b1b1b2, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let s = Server::start(&raw);
    let body = json!({
        "model":"Probe",
        "messages":[{"role":"user","content":"draw"}],
        "tools":[{"type":"image_generation"}]
    });
    for _ in 0..3 {
        let response = s
            .http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    let seen = hits.lock().unwrap();
    assert_eq!(
        seen.iter().filter(|path| path.contains("/a/")).count(),
        1,
        "{seen:?}"
    );
    let document = runtime_document(
        &s.dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert!(
        document["image_tool_unsupported"]
            .get("id:a1a1a1a2")
            .is_some(),
        "{document}"
    );
    let traces = route_trace_records(&s);
    let recorded = traces
        .iter()
        .find(|row| row["event"] == "image_generation_tool_unsupported_recorded")
        .unwrap();
    assert_eq!(recorded["exception"]["failed_deployment_id"], "a1a1a1a2");
    assert_eq!(
        recorded["exception"]["failed_deployment_order"].as_f64(),
        Some(0.0)
    );
    assert_eq!(
        recorded["exception"]["failed_deployment_surface"],
        "openai/chat"
    );
    assert!(recorded["exception"]["recovery_policy"].is_string());
    assert_eq!(
        recorded["exception"]["reason"],
        "image-parameter-or-capability-bad-request"
    );
    task.abort();
}

#[tokio::test]
async fn cached_web_search_rejection_uses_chat_bridge_without_reprobing() {
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = paths.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri, Json(_body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let path = uri.path().to_owned();
            seen.lock().unwrap().push(path.clone());
            if path.ends_with("/responses") {
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"error":{"message":"invalid_request_error: unsupported web_search tool"}})),
                )
                    .into_response()
            } else {
                Json(chat_ok()).into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}/v1}}\n   model_info: {{id: c1c1c1c1, upstream_url_surface: openai/responses, upstream_protocol_mode: fallback}}\n"
    );
    let s = Server::start(&raw);
    let body = json!({"model":"Probe","input":"search it","tools":[{"type":"web_search"}]});
    let first = s
        .http
        .post(format!("{}/v1/responses", s.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    assert!(
        paths
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.ends_with("/responses"))
    );
    assert!(
        paths
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.ends_with("/chat/completions")),
        "{:?}",
        paths.lock().unwrap()
    );
    let document = runtime_document(
        &s.dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert!(
        document["web_search_tool_unsupported"]
            .as_object()
            .is_some_and(|states| states.len() == 1),
        "{document}"
    );
    let before = paths.lock().unwrap().len();
    let second = s
        .http
        .post(format!("{}/v1/responses", s.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    let after = paths.lock().unwrap();
    assert_eq!(after.len(), before + 1, "{after:?}");
    assert!(
        after
            .last()
            .is_some_and(|path| path.ends_with("/chat/completions")),
        "{after:?}"
    );
    task.abort();
}

#[tokio::test]
async fn web_search_cache_hit_trace_includes_request_summary() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri, Json(_body): Json<Value>| async move {
        if uri.path().ends_with("/responses") {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error":{"message":"invalid_request_error: unsupported web_search tool"}})),
            )
                .into_response()
        } else {
            Json(chat_ok()).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}/v1}}\n   model_info: {{id: c1c1c1c2, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, supported_upstream_url_surfaces: [openai/responses, openai/chat]}}\n"
    );
    let s = Server::start(&raw);
    let body = json!({"model":"Probe","input":"search it","tools":[{"type":"web_search"}]});
    for _ in 0..2 {
        let response = s
            .http
            .post(format!("{}/v1/responses", s.base))
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    let traces = route_trace_records(&s);
    let hit = traces
        .iter()
        .rev()
        .find(|row| row["event"] == "web_search_tool_unsupported_cache_hit")
        .unwrap_or_else(|| panic!("no cache-hit trace: {traces:#?}"));
    assert_eq!(hit["request"]["model_group"], "Probe");
    assert_eq!(hit["request"]["deployment_id"], "c1c1c1c2");
    assert_eq!(hit["request"]["target_order"].as_f64(), Some(0.0));
    assert_eq!(hit["request"]["interface"]["client_surface"], "responses");
    assert_eq!(
        hit["request"]["interface"]["effective_upstream_surface"],
        "openai/responses"
    );
    assert_eq!(hit["request"]["preview"]["latest_user"], "search it");
    assert_eq!(hit["request"]["tools"]["has_web_search_tool"], true);
    task.abort();
}

#[tokio::test]
async fn cached_compaction_unsupported_rejects_without_contacting_the_route() {
    let hits = Arc::new(Mutex::new(0usize));
    let seen = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |_uri: Uri, Json(_body): Json<Value>| {
        let seen = seen.clone();
        async move {
            *seen.lock().unwrap() += 1;
            Json(json!({"id":"resp","object":"response","status":"completed","output":[]}))
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}/v1}}\n   model_info: {{id: d1d1d1d1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let s = Server::start(&raw);
    let path = s
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    runtime_store::state::record_compaction_capability(
        &path,
        "id:d1d1d1d1|surface:openai/responses",
        Some("d1d1d1d1"),
        None,
        "unsupported",
        None,
        now(),
        600.0,
    )
    .unwrap();
    let response = s
        .http
        .post(format!("{}/v1/responses", s.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","input":[{"type":"compaction_trigger"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 422);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "upstream_compaction_unsupported");
    assert_eq!(*hits.lock().unwrap(), 0);
    task.abort();
}

#[tokio::test]
async fn successful_structured_compaction_records_supported_capability() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |_uri: Uri, Json(body): Json<Value>| async move {
        if body["input"][0]["id"] == "young-router-compaction-capability-probe" {
            let event = json!({
                "type":"response.completed",
                "response":{
                    "id":"resp-probe",
                    "status":"completed",
                    "output":[{"type":"compaction","encrypted_content":"opaque-probe-result"}]
                }
            });
            return (
                [("content-type", "text/event-stream")],
                format!("data: {event}\n\n"),
            )
                .into_response();
        }
        Json(json!({
            "id":"resp-cap-ok",
            "object":"response",
            "status":"completed",
            "output":[{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
        }))
        .into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}/v1}}\n   model_info: {{id: d1d1d1d2, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let s = Server::start(&raw);
    let response = s
        .http
        .post(format!("{}/v1/responses", s.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","input":[{"type":"compaction_trigger"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let document = runtime_document(
        &s.dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert_eq!(
        document["codex_compaction_capabilities"]["id:d1d1d1d2|surface:openai/responses"]["status"],
        "supported",
        "{document}"
    );
    task.abort();
}

#[tokio::test]
async fn concurrent_compaction_requests_share_one_capability_probe() {
    let probe_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = probe_hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |_uri: Uri, Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            if body["input"][0]["id"] == "young-router-compaction-capability-probe" {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                let event = json!({
                    "type":"response.completed",
                    "response":{
                        "id":"resp-probe",
                        "status":"completed",
                        "output":[{"type":"compaction","encrypted_content":"opaque-probe-result"}]
                    }
                });
                return (
                    [("content-type", "text/event-stream")],
                    format!("data: {event}\n\n"),
                )
                    .into_response();
            }
            Json(json!({
                "id":"resp-cap-ok",
                "object":"response",
                "status":"completed",
                "output":[{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}/v1}}\n   model_info: {{id: d1d1d1d3, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let s = Server::start(&raw);
    let body = json!({"model":"Probe","input":[{"type":"compaction_trigger"}]});
    let first = s
        .http
        .post(format!("{}/v1/responses", s.base))
        .bearer_auth("client")
        .json(&body)
        .send();
    let second = async {
        while probe_hits.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        s.http
            .post(format!("{}/v1/responses", s.base))
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap()
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first.unwrap().status(), 200);
    assert_eq!(second.status(), 200);
    assert_eq!(
        probe_hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "concurrent requests must share one capability probe"
    );
    let document = runtime_document(
        &s.dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert_eq!(
        document["codex_compaction_capabilities"]["id:d1d1d1d3|surface:openai/responses"]["status"],
        "supported",
        "{document}"
    );
    task.abort();
}

#[tokio::test]
async fn compaction_probe_response_failed_422_marks_the_route_unsupported() {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |_uri: Uri, Json(_body): Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let event = json!({
                "type":"response.failed",
                "response":{"error":{"status_code":422,"code":"invalid_request_error","message":"compaction is unsupported"}}
            });
            (
                [("content-type", "text/event-stream")],
                format!("data: {event}\n\n"),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}/v1}}\n   model_info: {{id: d1d1d1d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let s = Server::start(&raw);
    let response = s
        .http
        .post(format!("{}/v1/responses", s.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","input":[{"type":"compaction_trigger"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 422);
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let document = runtime_document(
        &s.dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert_eq!(
        document["codex_compaction_capabilities"]["id:d1d1d1d4|surface:openai/responses"]["status"],
        "unsupported",
        "{document}"
    );
    task.abort();
}

#[tokio::test]
async fn expired_compaction_probe_lease_is_taken_over_after_waiting() {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |_uri: Uri, Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            if body["input"][0]["id"] == "young-router-compaction-capability-probe" {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let event = json!({
                    "type":"response.completed",
                    "response":{
                        "id":"resp-probe",
                        "status":"completed",
                        "output":[{"type":"compaction","encrypted_content":"opaque-probe-result"}]
                    }
                });
                return (
                    [("content-type", "text/event-stream")],
                    format!("data: {event}\n\n"),
                )
                    .into_response();
            }
            Json(json!({
                "id":"resp-cap-ok",
                "object":"response",
                "status":"completed",
                "output":[{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: key, api_base: http://{addr}/v1}}\n   model_info: {{id: d1d1d1d5, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let s = Server::start(&raw);
    let path = s
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    let key = "id:d1d1d1d5|surface:openai/responses";
    let seeded = now() - (runtime_store::state::COMPACTION_PROBE_LEASE_SECONDS - 0.25);
    assert_eq!(
        runtime_store::state::claim_compaction_probe(
            &path,
            key,
            Some("d1d1d1d5"),
            None,
            "lease-old",
            seeded,
        )
        .unwrap(),
        runtime_store::state::CompactionProbe::Probe("lease-old".into())
    );
    let started = std::time::Instant::now();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        s.http
            .post(format!("{}/v1/responses", s.base))
            .bearer_auth("client")
            .json(&json!({"model":"Probe","input":[{"type":"compaction_trigger"}]}))
            .send(),
    )
    .await
    .expect("expired lease must not keep waiters blocked")
    .unwrap();
    assert_eq!(response.status(), 200);
    assert!(started.elapsed() >= std::time::Duration::from_millis(100));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let document = runtime_document(&path);
    assert_eq!(
        document["codex_compaction_capabilities"][key]["status"],
        "supported"
    );
    assert!(
        !runtime_store::state::record_compaction_capability(
            &path,
            key,
            Some("d1d1d1d5"),
            None,
            "unsupported",
            Some("lease-old"),
            now(),
            600.0,
        )
        .unwrap()
    );
    task.abort();
}
