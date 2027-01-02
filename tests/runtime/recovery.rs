use super::*;
use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use std::sync::{Arc, Mutex};

async fn fixture(settings: &str) -> (Server, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(calls): State<Arc<Mutex<Vec<String>>>>, uri: Uri| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                calls.lock().unwrap().push(route.clone());
                let response: Response = if route == "first" {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response()
                } else {
                    Json(json!({
                        "id":"chat_1",
                        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
                    }))
                    .into_response()
                };
                response
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/first/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/second/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(dir.path().join("runtime-settings.env"), settings).unwrap();
    (Server::launch(dir), calls, task)
}

async fn request(server: &Server) -> reqwest::Response {
    server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "messages":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn cooldown_threshold_and_window_follow_runtime_settings() {
    let (server, calls, task) = fixture(
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\nYOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.15\n",
    )
    .await;
    assert_eq!(request(&server).await.status(), 200);
    assert_eq!(*calls.lock().unwrap(), vec!["first", "second"]);
    assert_eq!(request(&server).await.status(), 200);
    assert_eq!(*calls.lock().unwrap(), vec!["first", "second", "second"]);
    tokio::time::sleep(std::time::Duration::from_millis(220)).await;
    assert_eq!(request(&server).await.status(), 200);
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["first", "second", "second", "first", "second"]
    );
    task.abort();
}

#[tokio::test]
async fn confirmed_network_failures_cool_sibling_routes_under_one_base_url() {
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead.local_addr().unwrap();
    drop(dead);
    let healthy_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let healthy_seen = healthy_calls.clone();
    let healthy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let healthy_addr = healthy.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(move |uri: Uri| {
            let healthy_seen = healthy_seen.clone();
            async move {
                healthy_seen.lock().unwrap().push(uri.path().to_owned());
                Json(json!({
                    "id":"chat_1",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
                }))
            }
        });
    let upstream_task = tokio::spawn(async move { axum::serve(healthy, upstream).await.unwrap() });
    let dead_base = format!("http://{dead_addr}/v1");
    let healthy_base = format!("http://{healthy_addr}/healthy/v1");
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-a, api_base: {dead}, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-b, api_base: {dead}, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-d, api_base: {dead}, order: 2}}\n",
            "    model_info: {{id: d1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-c, api_base: {healthy}, order: 3}}\n",
            "    model_info: {{id: c1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        dead = dead_base,
        healthy = healthy_base,
    );
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("router.yaml"), raw).unwrap();
    fs::write(
        directory.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=30\n",
        ),
    )
    .unwrap();
    let server = Server::launch(directory);

    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Probe",
            "messages": [{"role":"user","content":"hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(healthy_calls.lock().unwrap().len(), 1);

    let stored = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    let cooldowns = stored["cooldowns"].as_object().unwrap();
    assert_eq!(cooldowns.len(), 3, "{stored:?}");
    let (base_key, state) = cooldowns
        .iter()
        .find(|(key, _)| key.starts_with("base:"))
        .unwrap();
    assert_eq!(state["failures"], 2);
    assert_eq!(state["network_failure"], true);
    assert_eq!(state["cooldown_scope"], "base_url");
    assert!(state["cooldown_until"].as_f64().unwrap() > 0.0);
    for route_id in ["a1b2c3d4", "b1b2c3d4"] {
        let route_state = &cooldowns[&format!("id:{route_id}")];
        assert_eq!(route_state["failures"], 1);
        assert_eq!(route_state["cooldown_until"], 0.0);
        assert!(route_state.get("cooldown_scope").is_none());
    }
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains(base_key), "{log}");
    assert!(log.contains("\"cooldown_key\":\"base:"), "{log}");
    upstream_task.abort();
}

#[tokio::test]
async fn cache_anomaly_guard_prefers_a_known_warm_peer_after_cache_drop() {
    use std::collections::HashMap;

    let calls = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(
        move |State(calls): State<Arc<Mutex<HashMap<String, usize>>>>,
              uri: Uri,
              Json(_body): Json<Value>| async move {
            let route = uri.path().split('/').nth(1).unwrap_or_default().to_owned();
            let mut calls = calls.lock().unwrap();
            let count = calls.entry(route.clone()).or_default();
            *count += 1;
            let cached = if route == "bad" && *count == 3 {
                0
            } else {
                80_000
            };
            drop(calls);
            Json(json!({
                "id":"resp-cache-guard",
                "object":"response",
                "status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],
                "usage":{"input_tokens":100_000,"output_tokens":2,"input_tokens_details":{"cached_tokens":cached}}
            }))
        },
    ).with_state(seen);
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: CacheProbe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/bad/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: CacheProbe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/warm/v1, order: 0}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
        ),
        addr = addr,
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY=0\nYOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let request = || async {
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("x-thread-id", "cache-guard-session")
            .json(&json!({"model":"CacheProbe","input":"continue"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let raw = response.text().await.unwrap();
        assert!(raw.contains("ok"), "{raw}");
    };
    for _ in 0..5 {
        request().await;
    }
    assert_eq!(calls.lock().unwrap().get("bad"), Some(&3));
    assert_eq!(calls.lock().unwrap().get("warm"), Some(&2));
    request().await;
    assert_eq!(
        calls.lock().unwrap().get("warm"),
        Some(&3),
        "the next request should prefer the peer with known warm cache"
    );
    drop(server);
    upstream_task.abort();
}

#[tokio::test]
async fn recovery_and_error_policies_control_cooldown_and_failover() {
    let (error, calls, task) = fixture(
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\nYOUNG_ROUTER_RECOVERY_POLICY_SERVER=error\n",
    )
    .await;
    assert_eq!(request(&error).await.status(), 503);
    assert_eq!(*calls.lock().unwrap(), vec!["first"]);
    task.abort();

    let (recovery, calls, task) = fixture(
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\nYOUNG_ROUTER_RECOVERY_POLICY_SERVER=recovery\n",
    )
    .await;
    assert_eq!(request(&recovery).await.status(), 200);
    assert_eq!(request(&recovery).await.status(), 200);
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["first", "second", "first", "second"]
    );
    task.abort();
}

async fn stream_fixture(
    calls: Arc<Mutex<Vec<(String, String)>>>,
    routes: &[(&str, &str)],
    settings: &str,
) -> (Server, tokio::task::JoinHandle<()>) {
    let upstream_calls = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<(String, String)>>>>,
                  uri: Uri,
                  headers: HeaderMap| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                let authorization = headers["authorization"]
                    .to_str()
                    .unwrap_or_default()
                    .to_owned();
                calls.lock().unwrap().push((route.clone(), authorization));
                let route_call = calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(called, _)| *called == route)
                    .count();
                match route.as_str() {
                    "slow" | "silent" => std::future::pending::<Response>().await,
                    "headers" => Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from_stream(futures_util::stream::pending::<
                            Result<axum::body::Bytes, std::io::Error>,
                        >()))
                        .unwrap(),
                    "missing" => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response(),
                    "billing" => (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error":{"message":"insufficient_quota"}})),
                    )
                        .into_response(),
                    "quota_window" => (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error":{"message":"Rate limit. Quota resets soon. Retry-After: 2 minutes."}})),
                    )
                        .into_response(),
                    "queue_wait" => (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error":{"message":"Upstream queued. Retry-After-Seconds: 12.345678"}})),
                    )
                        .into_response(),
                    "queue_header" => Response::builder()
                        .status(StatusCode::TOO_MANY_REQUESTS)
                        .header("retry-after", "12.5")
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"error":{"message":"Upstream queued. isQueued: true"}}"#))
                        .unwrap(),
                    "quota_header" | "quota_short" | "quota_burst" | "quota_precedence" => {
                        let message = match route.as_str() {
                            "quota_short" => "Rate limit. Quota resets in 5 seconds.",
                            "quota_burst" => "Rate limit. Busy.",
                            "quota_precedence" => "Rate limit. Quota resets soon. Retry-After: 5.",
                            _ => "Rate limit. Quota resets soon.",
                        };
                        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "120.5")], Json(json!({"error":{"message": message}}))).into_response()
                    }
                    "capacity" if route_call == 1 => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response(),
                    "capacity" if route_call == 2 => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"Model concurrency limit reached"}})),
                    )
                        .into_response(),
                    "capacity" => std::future::pending::<Response>().await,
                    "chunk_billing" => {
                        if route_call == 1 {
                            (
                                StatusCode::TOO_MANY_REQUESTS,
                                Json(json!({"error":{"message":"temporarily unavailable"}})),
                            )
                                .into_response()
                        } else if route_call == 2 {
                            (
                                [("content-type", "text/event-stream")],
                                "data: {\"error\":{\"message\":\"insufficient_quota\",\"status_code\":429}}\n\n",
                            )
                                .into_response()
                        } else {
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            (
                                [("content-type", "text/event-stream")],
                                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"recovered\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                            )
                                .into_response()
                        }
                    }
                    "chunk_billing_after_503" => {
                        if route_call == 1 {
                            (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({"error":{"message":"temporarily unavailable"}})),
                            )
                                .into_response()
                        } else if route_call == 2 {
                            (
                                [("content-type", "text/event-stream")],
                                "data: {\"error\":{\"message\":\"insufficient_quota\",\"status_code\":429}}\n\n",
                            )
                                .into_response()
                        } else {
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            (
                                [("content-type", "text/event-stream")],
                                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"recovered\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                            )
                                .into_response()
                        }
                    }
                    "timeout" => StatusCode::REQUEST_TIMEOUT.into_response(),
                    _ => (
                        [("content-type", "text/event-stream")],
                        "data: {\"choices\":[{\"delta\":{\"content\":\"sibling\"}}]}\n\n\
                         data: [DONE]\n\n",
                    )
                        .into_response(),
                }
            },
        )
        .with_state(upstream_calls);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut raw = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for (order, (path, credential)) in routes.iter().enumerate() {
        let id = ["a1b2c3d4", "b1b2c3d4", "c1b2c3d4", "d1b2c3d4"][order];
        raw += &format!(
            concat!(
                "  - model_name: Probe\n",
                "    litellm_params: {{model: openai/actual, api_key: {credential}, api_base: http://{addr}/{path}/v1, order: {order}}}\n",
                "    model_info: {{id: {id}, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            ),
            credential = credential,
            addr = addr,
            path = path,
            order = order,
            id = id,
        );
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(dir.path().join("runtime-settings.env"), settings).unwrap();
    (Server::launch(dir), task)
}

async fn stream_request(server: &Server) -> reqwest::Response {
    server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "stream":true,
            "messages":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn stream_hedge_races_a_slow_primary_with_separate_credentials_and_charges_its_loss() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (server, task) = stream_fixture(
        calls.clone(),
        &[("slow", "sk-slow"), ("fast", "sk-fast")],
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
            "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.05\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=2\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=3\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
            "YOUNG_ROUTER_HEAD_HEDGE_ABANDONED_FAILURES=1\n",
        ),
    )
    .await;
    let started = std::time::Instant::now();
    let response = stream_request(&server).await;
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("sibling"), "{body}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            ("slow".into(), "Bearer sk-slow".into()),
            ("fast".into(), "Bearer sk-fast".into())
        ]
    );

    let again = stream_request(&server).await;
    assert_eq!(again.status(), 200);
    assert!(again.text().await.unwrap().contains("sibling"));
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            ("slow".into(), "Bearer sk-slow".into()),
            ("fast".into(), "Bearer sk-fast".into()),
            ("fast".into(), "Bearer sk-fast".into())
        ]
    );
    task.abort();
}

async fn messages_balance_fixture(
    settings: &str,
) -> (Server, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let route = uri.path().split('/').nth(1).unwrap();
            seen.lock().unwrap().push(route.to_owned());
            if route == "empty" && body["max_tokens"] == 3 {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            } else if route == "empty" && body["max_tokens"] == 5 {
                return (StatusCode::SERVICE_UNAVAILABLE, "No available accounts").into_response();
            } else if route == "empty" && body["max_tokens"] == 6 {
                return (StatusCode::GATEWAY_TIMEOUT, "Upstream stream timeout").into_response();
            } else if route == "empty" && body["max_tokens"] == 7 {
                return ([("content-type", "text/event-stream")], concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"type\":\"message\",\"content\":[]}}\n\n",
                )).into_response();
            } else if route == "empty" && body["max_tokens"] == 4 {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                return (StatusCode::BAD_REQUEST, Json(json!({"error":{
                    "type":"invalid_request_error", "message":"invalid request"
                }}))).into_response();
            } else if route == "empty" && body["max_tokens"] != 2 {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({"code":"INSUFFICIENT_BALANCE","message":"Insufficient account balance"})),
                ).into_response();
            }
            if body["max_tokens"] == 1 {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if body["messages"][1]["content"][0]["signature"] != "signed" {
                return StatusCode::BAD_REQUEST.into_response();
            }
            if body["stream"] == true {
                return ([("content-type", "text/event-stream")], concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"peer\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )).into_response();
            }
            Json(json!({"id":"peer","type":"message","role":"assistant",
                "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let routes: Vec<_> = [("empty", "a1b2c3d4"), ("peer", "b1b2c3d4")].into_iter()
        .enumerate().map(|(order, (route, id))| json!({
            "model_name":"claude-opus-5-6",
            "litellm_params":{"model":"anthropic/claude-opus-5-6","api_key":"k",
                "api_base":format!("http://{addr}/{route}"),"order":order},
            "model_info":{"id":id,"upstream_url_surface":"anthropic","upstream_protocol_mode":"fixed"}
        })).collect();
    fs::write(
        dir.path().join("router.yaml"),
        json!({
            "general_settings":{"master_key":"client"},"model_list":routes
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        format!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n\
             YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.6\n\
             YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n\
             YOUNG_ROUTER_RECOVERY_MAX_SECONDS=3\n{settings}"
        ),
    )
    .unwrap();
    (Server::launch(dir), calls, task)
}

fn signed_messages(stream: bool) -> Value {
    json!({"model":"claude-opus-5-6","max_tokens":32,"stream":stream,"messages":[
        {"role":"user","content":"hi"},
        {"role":"assistant","content":[{"type":"thinking","thinking":"test","signature":"signed"}]},
        {"role":"user","content":"continue"}
    ]})
}

async fn post_messages(server: &Server, body: Value) -> reqwest::Response {
    server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn messages_balance_403_advances_without_signature_replay() {
    let (server, calls, task) = messages_balance_fixture("").await;
    let response = post_messages(&server, signed_messages(false)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["id"], "peer");
    assert_eq!(*calls.lock().unwrap(), ["empty", "peer"]);
    let records = super::logs::request_records(&server);
    let failed = records
        .iter()
        .find(|row| row["status"] == "failure")
        .unwrap();
    assert_eq!(failed["deployment_id"], "a1b2c3d4");
    assert_eq!(failed["error"]["status_code"], 403);
    assert!(
        records
            .iter()
            .any(|row| row["request_id"] == failed["request_id"]
                && row["deployment_id"] == "b1b2c3d4"
                && row["status"] == "success")
    );
    task.abort();
}

#[tokio::test]
async fn messages_balance_403_releases_a_sticky_route_on_the_same_request() {
    let (server, calls, task) =
        messages_balance_fixture("YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY=1\n").await;
    let mut body = signed_messages(false);
    body["metadata"] = json!({"session_id":"balance-switch"});
    body["max_tokens"] = json!(2);
    assert_eq!(post_messages(&server, body.clone()).await.status(), 200);
    body["max_tokens"] = json!(32);
    assert_eq!(post_messages(&server, body).await.status(), 200);
    assert_eq!(*calls.lock().unwrap(), ["empty", "empty", "peer"]);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
    assert!(log.contains("\"session_affinity_applied\":true"));
    task.abort();
}

async fn cool_messages_peer(server: &Server) {
    let preflight = json!({"model":"claude-opus-5-6","max_tokens":1,
        "_excluded_deployment_ids":["a1b2c3d4"],"messages":[{"role":"user","content":"hi"}]});
    assert_eq!(post_messages(server, preflight).await.status(), 503);
}

#[tokio::test]
async fn messages_capacity_and_timeout_preserve_the_signed_cache_prefix() {
    for max_tokens in [5, 6] {
        let (server, calls, task) = messages_balance_fixture("").await;
        let mut request = signed_messages(false);
        request["max_tokens"] = json!(max_tokens);
        request["messages"][0]["content"] = json!([{
            "type":"text", "text":"history", "cache_control":{"type":"ephemeral"}
        }]);
        let response = post_messages(&server, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().await.unwrap()["id"], "peer");
        assert_eq!(*calls.lock().unwrap(), ["empty", "peer"]);
        task.abort();
    }
}

#[tokio::test]
async fn messages_interrupted_collection_preserves_the_signed_cache_prefix() {
    let (server, calls, task) =
        messages_balance_fixture("YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING=1\n").await;
    let mut request = signed_messages(false);
    request["max_tokens"] = json!(7);
    request["messages"][0]["content"] = json!([{
        "type":"text", "text":"history", "cache_control":{"type":"ephemeral"}
    }]);
    let response = post_messages(&server, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap()["id"], "peer");
    assert_eq!(*calls.lock().unwrap(), ["empty", "peer"]);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
    assert!(!log.contains("thinking_signature_replay_start"));
    task.abort();
}

#[tokio::test]
async fn messages_hedge_rechecks_a_peer_that_recovers_while_the_primary_is_pending() {
    for stream in [true, false] {
        let (server, calls, task) = messages_balance_fixture(concat!(
            "YOUNG_ROUTER_CACHE_AWARE_ROUTING=0\n",
            "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.05\n",
            "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES=64\n",
        ))
        .await;
        cool_messages_peer(&server).await;
        let mut request = signed_messages(stream);
        request["max_tokens"] = json!(3);
        let response = post_messages(&server, request).await;
        assert_eq!(response.status(), 200);
        if stream {
            let events = response.text().await.unwrap();
            assert_eq!(events.matches("event: message_start").count(), 1);
            assert_eq!(events.matches("event: message_stop").count(), 1);
            assert!(!events.contains("event: error"));
        } else {
            assert_eq!(
                response.json::<Value>().await.unwrap()["stop_reason"],
                "end_turn"
            );
        }
        assert_eq!(*calls.lock().unwrap(), ["peer", "empty", "peer"]);
        let rows = super::logs::request_records(&server);
        assert!(
            rows.iter()
                .any(|row| row["status"] == "success" && row["deployment_id"] == "b1b2c3d4")
        );
        assert!(
            rows.iter()
                .any(|row| row["status"] == "aborted" && row["deployment_id"] == "a1b2c3d4")
        );
        task.abort();
    }
}

#[tokio::test]
async fn messages_hedge_does_not_mask_a_refusal_while_waiting_for_cooldown() {
    let (server, calls, task) = messages_balance_fixture(concat!(
        "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.03\n",
        "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES=64\n",
    ))
    .await;
    cool_messages_peer(&server).await;
    let request = json!({"model":"claude-opus-5-6", "max_tokens":4, "stream":false,
        "messages":[{"role":"user","content":"x".repeat(128)}]});
    let response = post_messages(&server, request).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(*calls.lock().unwrap(), ["peer", "empty"]);
    task.abort();
}

#[tokio::test]
async fn claude_json_deadline_includes_the_wait_for_a_cooling_deployment() {
    let (server, calls, task) =
        messages_balance_fixture("YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=0.3\n").await;
    cool_messages_peer(&server).await;
    let mut request = signed_messages(false);
    request["_excluded_deployment_ids"] = json!(["a1b2c3d4"]);
    let send = |agent| {
        server
            .http
            .post(format!("{}/v1/messages", server.base))
            .bearer_auth("client")
            .header("user-agent", agent)
            .json(&request)
            .send()
    };
    let response = send("claude-cli/2.1").await.unwrap();
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    let envelope = response.json::<Value>().await.unwrap();
    assert_eq!(envelope["type"], "error");
    assert_eq!(envelope["error"]["code"], "messages_response_timeout");
    assert_eq!(*calls.lock().unwrap(), ["peer"]);
    assert_eq!(send("other").await.unwrap().status(), StatusCode::OK);
    assert_eq!(*calls.lock().unwrap(), ["peer", "peer"]);
    task.abort();
}

#[tokio::test]
async fn messages_balance_403_waits_for_an_untried_cooling_peer() {
    for stream in [false, true] {
        let (server, calls, task) = messages_balance_fixture("").await;
        cool_messages_peer(&server).await;
        let response = post_messages(&server, signed_messages(stream)).await;
        assert_eq!(response.status(), 200, "stream={stream}");
        if stream {
            let events = response.text().await.unwrap();
            assert!(events.contains("\"id\":\"peer\""));
            assert!(events.contains("event: message_stop"));
            assert!(!events.contains("event: error"));
        } else {
            let body = response.json::<Value>().await.unwrap();
            assert_eq!(body["id"], "peer");
            assert_eq!(body["stop_reason"], "end_turn");
        }
        assert_eq!(*calls.lock().unwrap(), ["peer", "empty", "peer"]);
        let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
        assert!(log.contains("route_recovery_poll_waiting_for_cooldown"));
        task.abort();
    }
}

#[tokio::test]
async fn messages_balance_403_respects_disabled_recovery_and_json_can_wait_out_a_cold_pool() {
    let (server, calls, task) = messages_balance_fixture("").await;
    cool_messages_peer(&server).await;
    let mut disabled = signed_messages(false);
    disabled["litellm_metadata"] = json!({"route_recovery_max_seconds":0});
    let response = post_messages(&server, disabled).await;
    assert_eq!(response.status(), 403);
    assert_eq!(
        response.json::<Value>().await.unwrap()["code"],
        "INSUFFICIENT_BALANCE"
    );
    assert_eq!(*calls.lock().unwrap(), ["peer", "empty"]);
    let mut body = signed_messages(false);
    body["_excluded_deployment_ids"] = json!(["a1b2c3d4"]);
    let response = post_messages(&server, body).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["id"], "peer");
    assert_eq!(*calls.lock().unwrap(), ["peer", "empty", "peer"]);
    task.abort();
}

#[tokio::test]
async fn messages_balance_403_preserves_the_refusal_without_an_eligible_peer() {
    for settings in ["", "YOUNG_ROUTER_RECOVERY_POLICY_BALANCE=error\n"] {
        let (server, calls, task) = messages_balance_fixture(settings).await;
        let mut body = signed_messages(false);
        if settings.is_empty() {
            body["_excluded_deployment_ids"] = json!(["b1b2c3d4"]);
        }
        let response = post_messages(&server, body).await;
        assert_eq!(response.status(), 403);
        assert_eq!(
            response.json::<Value>().await.unwrap()["code"],
            "INSUFFICIENT_BALANCE"
        );
        assert_eq!(*calls.lock().unwrap(), ["empty"]);
        task.abort();
    }
}

#[tokio::test]
async fn heavy_messages_hedge_waits_for_content_and_complete_json() {
    for auto_stream in [true, false] {
        verify_heavy_messages_hedge(auto_stream, false).await;
    }
}

#[tokio::test]
async fn cache_aware_routing_does_not_race_a_cold_claude_copy() {
    verify_heavy_messages_hedge(false, true).await;
}

#[tokio::test]
async fn messages_hedge_keeps_a_sibling_that_needs_over_sixty_seconds() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(|uri: Uri, Json(body): Json<Value>| async move {
        let route = uri.path().split('/').nth(1).unwrap().to_owned();
        assert_eq!(body["stream"], true);
        let events = async_stream::stream! {
            yield Ok::<_, std::convert::Infallible>(format!("event: message_start\ndata: {}\n\n", json!({
                "type":"message_start", "message":{"id":route,"type":"message","role":"assistant","content":[]}
            })));
            tokio::time::sleep(std::time::Duration::from_secs(if route == "slow" { 70 } else { 62 })).await;
            for event in [
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":route}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                json!({"type":"message_stop"}),
            ] {
                yield Ok(format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()));
            }
        };
        Response::builder().header("content-type", "text/event-stream")
            .body(Body::from_stream(events)).unwrap()
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), format!(concat!(
        "general_settings: {{master_key: client}}\nmodel_list:\n",
        "  - model_name: claude-opus-5-6\n",
        "    litellm_params: {{model: anthropic/claude-opus-5-6, api_key: a, api_base: http://{addr}/slow, order: 0}}\n",
        "    model_info: {{id: a1b2c3d4, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n",
        "  - model_name: claude-opus-5-6\n",
        "    litellm_params: {{model: anthropic/claude-opus-5-6, api_key: b, api_base: http://{addr}/fast, order: 1}}\n",
        "    model_info: {{id: b1b2c3d4, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n",
    ), addr=addr)).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_CACHE_AWARE_ROUTING=0\n",
            "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.05\n",
            "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES=64\n",
            "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS=90\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=90\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=90\n",
            "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(100))
        .build()
        .unwrap();
    futures_util::future::join_all([false, true].map(|stream| {
        let http = &http;
        let server = &server;
        async move {
            let response = http
                .post(format!("{}/v1/messages", server.base))
                .bearer_auth("client")
                .json(&json!({
                    "model":"claude-opus-5-6", "max_tokens":32, "stream":stream,
                    "messages":[{"role":"user","content":"x".repeat(128)}]
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let text = response.text().await.unwrap();
            if stream {
                assert!(text.contains("fast"), "{text}");
                assert!(!text.contains("slow"), "{text}");
                assert_eq!(text.matches("event: message_stop").count(), 1);
            } else {
                let body: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(body["id"], "fast");
                assert_eq!(body["stop_reason"], "end_turn");
            }
        }
    }))
    .await;
    task.abort();
}

async fn verify_heavy_messages_hedge(auto_stream: bool, cache_aware: bool) {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(calls): State<Arc<Mutex<Vec<String>>>>, uri: Uri, Json(body): Json<Value>| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                calls.lock().unwrap().push(route.clone());
                if body["stream"] == true {
                    let start = format!("event: message_start\ndata: {}\n\n", json!({
                        "type":"message_start", "message":{"type":"message","id":route,"role":"assistant","content":[]}
                    }));
                    let events = async_stream::stream! {
                        yield Ok::<_, std::convert::Infallible>(start);
                        yield Ok("event: ping\ndata: {\"type\":\"ping\"}\n\n".repeat(22));
                        yield Ok(": keepalive\n\n".repeat(22));
                        yield Ok(format!("event: content_block_start\ndata: {}\n\n", json!({
                            "type":"content_block_start","index":0,"content_block":{"type":"text","text":""}
                        })));
                        yield Ok(format!("event: content_block_delta\ndata: {}\n\n", json!({
                            "type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":""}
                        })));
                        if route == "slow" && matches!(body["max_tokens"].as_u64(), Some(106 | 107)) {
                            for _ in 0..10 {
                                yield Ok(format!("event: content_block_delta\ndata: {}\n\n", json!({
                                    "type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"."}
                                })));
                                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                            }
                            if body["max_tokens"] == 107 {
                                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            }
                        } else if route == "slow" {
                            let wait = if body["max_tokens"] == 100 { 2000 } else { 300 };
                            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                        } else if body["max_tokens"] == 101 {
                            return;
                        } else if body["max_tokens"] == 105 {
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                        for event in [
                            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":route}}),
                            json!({"type":"content_block_stop","index":0}),
                            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                            json!({"type":"message_stop"}),
                        ] {
                            yield Ok(format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()));
                        }
                    };
                    return Response::builder().header("content-type", "text/event-stream")
                        .body(Body::from_stream(events)).unwrap();
                }
                if route == "fast" && body["max_tokens"] == 101 {
                    return Json(json!({"type":"message","content":[]})).into_response();
                }
                let bytes = async_stream::stream! {
                    yield Ok::<_, std::convert::Infallible>(" ".to_owned());
                    if route == "slow" {
                        let wait = if body["max_tokens"] == 100 { 2000 } else { 300 };
                        tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                    }
                    yield Ok(json!({"type":"message", "role":"assistant", "id":route,
                        "content":[{"type":"text","text":route}], "stop_reason":"end_turn"}).to_string());
                };
                Response::builder().header("content-type", "application/json")
                    .body(Body::from_stream(bytes)).unwrap()
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), format!(
        concat!(
            "general_settings: {{master_key: client}}\nmodel_list:\n",
            "  - model_name: claude-opus-5-6\n",
            "    litellm_params: {{model: anthropic/claude-opus-5-6, api_key: a, api_base: http://{addr}/slow, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n",
            "  - model_name: claude-opus-5-6\n",
            "    litellm_params: {{model: anthropic/claude-opus-5-6, api_key: b, api_base: http://{addr}/fast, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n",
            "  - model_name: gpt-image-1\n",
            "    litellm_params: {{model: openai/gpt-image-1, api_key: c, api_base: http://{addr}/media}}\n",
            "    model_info: {{id: c1b2c3d4, mode: image_generation}}\n",
        ), addr=addr
    )).unwrap();
    let cache_setting = if cache_aware {
        ""
    } else {
        "YOUNG_ROUTER_CACHE_AWARE_ROUTING=0\n"
    };
    fs::write(
        dir.path().join("runtime-settings.env"),
        format!(
            concat!(
                "{}",
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES=8192\n",
                "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.08\n",
                "YOUNG_ROUTER_HEAD_HEDGE_ABANDONED_FAILURES=1\n",
                "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING={}\n",
            ),
            cache_setting, auto_stream
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cases = if cache_aware {
        vec![
            (false, 100, 16384, "slow", true),
            (false, 100, 16384, "slow", false),
        ]
    } else {
        vec![
            (false, 102, 5, "slow", false),
            (false, 103, 16384, "slow", false),
            (false, 104, 16384, "slow", false),
            (false, 101, 16384, "slow", false),
            (false, 100, 16384, "fast", false),
            (false, 106, 16384, "..........slow", false),
            (false, 107, 16384, "fast", false),
            (true, 105, 16384, "slow", false),
            (true, 100, 16384, "fast", false),
        ]
    };
    for (stream, max_tokens, size, winner, cache_marker) in cases {
        if !auto_stream && matches!(max_tokens, 106 | 107) {
            continue;
        }
        calls.lock().unwrap().clear();
        let started = std::time::Instant::now();
        let mut request = json!({
            "model":"claude-opus-5-6", "stream":stream, "max_tokens":max_tokens,
            "messages":[{"role":"user","content":"x".repeat(size)}]
        });
        if cache_marker {
            request["messages"][0]["content"] = json!([{
                "type":"text", "text":"x".repeat(size),
                "cache_control":{"type":"ephemeral"}
            }]);
        }
        if stream {
            request["litellm_metadata"] = json!({"stream_keepalive_interval_seconds":0.02});
        }
        if max_tokens == 103 {
            request["container"] = json!("cntr_test");
        } else if max_tokens == 104 {
            request["mcp_servers"] =
                json!([{"type":"url", "url":"http://127.0.0.1/fixture", "name":"test"}]);
        }
        let response = server
            .http
            .post(format!("{}/v1/messages", server.base))
            .bearer_auth("client")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        let rows = super::logs::request_records(&server);
        for pending in rows.iter().filter(|row| row["status"] == "pending") {
            assert!(
                rows.iter().any(|r| r["request_id"] == pending["request_id"]
                    && r["deployment_id"] == pending["deployment_id"]
                    && matches!(
                        r["status"].as_str(),
                        Some("success" | "failure" | "aborted")
                    )),
                "unfinished attempt for stream={stream}, auto_stream={auto_stream}"
            );
        }
        if cache_aware || size == 5 || matches!(max_tokens, 103 | 104 | 106) {
            assert_eq!(*calls.lock().unwrap(), ["slow"]);
        } else {
            assert_eq!(*calls.lock().unwrap(), ["slow", "fast"]);
        }
        assert!(
            started.elapsed()
                < std::time::Duration::from_millis(if cache_aware { 3000 } else { 1500 })
        );
        if stream {
            assert!(body.contains(": young_router keepalive"));
            let success = rows
                .iter()
                .rev()
                .find(|row| row["status"] == "success")
                .unwrap();
            let expected = if winner == "fast" {
                "b1b2c3d4"
            } else {
                "a1b2c3d4"
            };
            assert_eq!(success["deployment_id"], expected);
            assert_eq!(body.matches("event: message_start").count(), 1);
            assert_eq!(body.matches("event: ping").count(), 22);
            assert_eq!(body.matches("event: message_stop").count(), 1);
            assert!(body.contains(winner));
            assert!(!body.contains(if winner == "fast" { "slow" } else { "fast" }));
        } else {
            let value: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(value["content"][0]["text"], winner);
            assert_eq!(value["stop_reason"], "end_turn");
        }
        let cooldowns = runtime_document(
            &server
                .dir
                .path()
                .join(".litellm-runtime/deployment-cooldowns.json"),
        );
        assert!(
            cooldowns["cooldowns"]["id:a1b2c3d4"]["hedge_loss"].is_null(),
            "a primary that already sent headers must not receive a hedge-loss strike: stream={stream}, auto_stream={auto_stream}, max_tokens={max_tokens}, cooldowns={cooldowns}"
        );
    }
    task.abort();
}

#[tokio::test]
async fn a_sole_route_stream_start_timeout_is_not_parked() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (server, task) = stream_fixture(
        calls.clone(),
        &[("headers", "sk-only")],
        concat!(
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.08\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0.2\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
        ),
    )
    .await;

    let first = stream_request(&server).await;
    assert_eq!(first.status(), StatusCode::OK);
    let text = first.text().await.unwrap();
    assert!(text.contains("upstream_stream_start_timeout"), "{text}");
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    let stored = runtime_document(&path);
    assert_eq!(stored["cooldowns"], json!({}));
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("deployment_cooldown_declined"), "{log}");
    assert!(log.contains("only_route_of_model_group"), "{log}");

    // The poll reopens the sole route at the ordinary interval instead of
    // waiting out a router-declared pool delay.
    let attempts = calls.lock().unwrap().len();
    assert!(
        attempts >= 2,
        "the recovery poll must retry the route: {attempts}"
    );
    task.abort();
}

#[tokio::test]
async fn a_single_route_timeout_reopens_without_serving_a_router_delay() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let upstream_calls = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(move |State(calls): State<Arc<Mutex<Vec<String>>>>| {
            let calls = calls.clone();
            async move {
                let attempt = {
                    let mut calls = calls.lock().unwrap();
                    calls.push("only".into());
                    calls.len()
                };
                if attempt == 1 {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from_stream(futures_util::stream::pending::<
                            Result<axum::body::Bytes, std::io::Error>,
                        >()))
                        .unwrap()
                } else {
                    (
                        [("content-type", "text/event-stream")],
                        "data: {\"choices\":[{\"delta\":{\"content\":\"recovered after the reopen\"}}]}\n\n\
                         data: [DONE]\n\n",
                    )
                        .into_response()
                }
            }
        })
        .with_state(upstream_calls);
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.08\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=1\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("recovered after the reopen"), "{text}");
    assert!(calls.lock().unwrap().len() >= 2);
    upstream_task.abort();
}

#[tokio::test]
async fn a_stream_start_timeout_still_parks_a_route_with_a_configured_sibling() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (server, task) = stream_fixture(
        calls.clone(),
        &[("headers", "sk-primary"), ("healthy", "sk-sibling")],
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.08\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0.2\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
        ),
    )
    .await;

    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.text().await.unwrap().contains("sibling"));
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(route, _)| route.as_str())
            .collect::<Vec<_>>(),
        vec!["headers", "healthy"]
    );
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    let stored = runtime_document(&path);
    let parked = &stored["cooldowns"]["id:a1b2c3d4"];
    assert_eq!(parked["deployment_id"], "a1b2c3d4");
    assert_eq!(parked["failures"], 1);
    assert!(parked["cooldown_until"].as_f64().unwrap() > 0.0);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("deployment_cooldown_started"), "{log}");
    assert!(log.contains("failure_threshold"), "{log}");
    task.abort();
}

#[tokio::test]
async fn cooldown_trace_records_cleared_after_a_success() {
    #[derive(Clone)]
    struct Upstream {
        calls: Arc<Mutex<Vec<String>>>,
        fail_a_once: Arc<std::sync::atomic::AtomicBool>,
    }
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let state = Upstream {
        calls: calls.clone(),
        fail_a_once: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(|State(state): State<Upstream>, uri: Uri| async move {
            let route = uri.path().split('/').nth(1).unwrap().to_owned();
            state.calls.lock().unwrap().push(route.clone());
            if route == "a"
                && state
                    .fail_a_once
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
            }
            Json(json!({
                "id":"chat_1",
                "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
            }))
            .into_response()
        })
        .with_state(state);
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/a/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://{addr}/b/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\nYOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=30\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    for _ in 0..2 {
        let response = server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Probe","messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    assert_eq!(*calls.lock().unwrap(), vec!["a", "b", "a"]);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("deployment_cooldown_cleared"), "{log}");
    assert!(log.contains("cooldown_keys"), "{log}");
    upstream_task.abort();
}

#[tokio::test]
async fn stream_hedge_walks_through_refusing_siblings_while_the_primary_stays_silent() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (server, task) = stream_fixture(
        calls.clone(),
        &[
            ("missing", "sk-missing"),
            ("silent", "sk-silent"),
            ("timeout", "sk-timeout"),
            ("healthy", "sk-healthy"),
        ],
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
            "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.03\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=2\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=3\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=0\n",
        ),
    )
    .await;
    let response = stream_request(&server).await;
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("sibling"));
    let mut attempted_routes: Vec<_> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|(route, _)| route.clone())
        .collect();
    attempted_routes.sort_unstable();
    assert_eq!(
        attempted_routes,
        ["healthy", "missing", "silent", "timeout"]
    );
    task.abort();
}

#[tokio::test]
async fn responses_wait_through_an_all_route_network_outage_and_resume_on_the_same_stream() {
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: sk-primary, api_base: http://{addr}/primary/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: sk-peer, api_base: http://{addr}/peer/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.5\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0.05\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let send = || {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Probe","input":"test","stream":true}))
            .send()
    };
    let first = send().await.unwrap();
    assert_eq!(first.status(), 200);
    assert_eq!(
        first.headers()["content-type"].to_str().unwrap(),
        "text/event-stream"
    );
    drop(first);

    let fresh = send().await.unwrap();
    assert_eq!(fresh.status(), 200);
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let upstream = Router::new().fallback(|| async {
        (
            [("content-type", "text/event-stream")],
            concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"back online\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-probe\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":2,\"total_tokens\":3}}}\n\n",
            ),
        )
            .into_response()
    });
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let mut chunks = fresh.bytes_stream();
    let mut text = String::new();
    let mut saw_network = false;
    let mut saw_cooldown = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    while std::time::Instant::now() < deadline {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(2), chunks.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        text.push_str(std::str::from_utf8(&chunk).unwrap());
        saw_network |= text.contains("\"phase\":\"network\"");
        saw_cooldown |= text.contains("\"phase\":\"cooldown\"");
        if text.contains("response.completed") {
            break;
        }
    }
    assert!(saw_network, "{text}");
    assert!(saw_cooldown, "{text}");
    assert!(text.contains("back online"), "{text}");
    assert!(text.contains("response.completed"), "{text}");
    upstream_task.abort();
}

#[tokio::test]
async fn a_rate_limit_poll_opens_with_cooldown_and_a_fresh_request_does_not_recontact_the_parked_route()
 {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let upstream_calls = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(move |State(calls): State<Arc<Mutex<Vec<String>>>>| {
            let calls = calls.clone();
            async move {
                calls.lock().unwrap().push("only".into());
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"upstream quota exceeded"}})),
                )
                    .into_response()
            }
        })
        .with_state(upstream_calls);
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    for _ in 0..2 {
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Probe","input":"test","stream":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let opening = response.bytes_stream().next().await.unwrap().unwrap();
        let opening = std::str::from_utf8(&opening).unwrap();
        assert!(opening.contains("\"phase\":\"cooldown\""), "{opening}");
    }
    assert_eq!(*calls.lock().unwrap(), vec!["only"]);
    upstream_task.abort();
}

#[tokio::test]
async fn an_all_cooling_pool_waits_and_reopens_on_the_connection() {
    #[derive(Clone)]
    struct Upstream {
        online: Arc<std::sync::atomic::AtomicBool>,
        calls: Arc<Mutex<Vec<String>>>,
    }
    let upstream_state = Upstream {
        online: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(state): State<Upstream>, uri: Uri| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                state.calls.lock().unwrap().push(route);
                if !state.online.load(std::sync::atomic::Ordering::SeqCst) {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error":{"message":"pool busy"}})),
                    )
                        .into_response();
                }
                (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"served\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-reopened\"}}\n\n",
                    ),
                )
                    .into_response()
            },
        )
        .with_state(upstream_state.clone());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: sk-primary, api_base: http://{addr}/primary/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: sk-peer, api_base: http://{addr}/peer/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.3\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=5\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let send = || {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Probe","input":"test","stream":true}))
            .send()
    };
    let parked = send().await.unwrap();
    assert_eq!(parked.status(), 200);
    drop(parked);
    assert_eq!(upstream_state.calls.lock().unwrap().len(), 2);

    upstream_state
        .online
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let response = send().await.unwrap();
    assert_eq!(response.status(), 200);
    let mut chunks = response.bytes_stream();
    let mut text = String::new();
    while let Some(chunk) = tokio::time::timeout(std::time::Duration::from_secs(3), chunks.next())
        .await
        .unwrap()
    {
        text.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
        if text.contains("served") {
            break;
        }
    }
    assert!(text.contains("\"phase\":\"cooldown\""), "{text}");
    assert!(!text.contains("\"phase\":\"network\""), "{text}");
    assert!(text.contains("served"), "{text}");
    assert_eq!(upstream_state.calls.lock().unwrap().len(), 3);
    upstream_task.abort();
}

#[tokio::test]
async fn a_cooled_route_is_cleared_by_a_new_core_like_the_original() {
    #[derive(Clone)]
    struct Upstream {
        calls: Arc<Mutex<Vec<String>>>,
        fail_a_once: Arc<std::sync::atomic::AtomicBool>,
    }
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let state = Upstream {
        calls: calls.clone(),
        fail_a_once: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            |State(state): State<Upstream>, uri: Uri| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                state.calls.lock().unwrap().push(route.clone());
                if route == "a"
                    && state
                        .fail_a_once
                        .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
                }
                Json(json!({
                    "id":"chat_1",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
                }))
                .into_response()
            },
        )
        .with_state(state);
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/a/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://{addr}/b/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=30\n",
        ),
    )
    .unwrap();
    let persisted = dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    let mut server = Server::launch(dir);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(*calls.lock().unwrap(), vec!["a", "b"]);
    let stored = runtime_document(&persisted);
    let parked = &stored["cooldowns"]["id:a1b2c3d4"];
    assert_eq!(parked["deployment_id"], "a1b2c3d4");
    assert!(parked["failures"].as_u64().unwrap() >= 1);
    assert!(parked["cooldown_until"].as_f64().unwrap() > 0.0);

    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let server = Server::launch(dir);
    calls.lock().unwrap().clear();
    assert!(
        runtime_document(&persisted)
            .get("cooldowns")
            .and_then(Value::as_object)
            .is_none_or(|cooldowns| cooldowns.is_empty()),
        "a new Core process must reset transient routing state"
    );
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(*calls.lock().unwrap(), vec!["a"]);
    upstream_task.abort();
}

#[tokio::test]
async fn same_deployment_retries_run_before_a_peer_and_zero_advances_immediately() {
    async fn run(retries: usize) -> (Vec<String>, reqwest::StatusCode) {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let upstream_calls = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let upstream = Router::new()
            .fallback(
                move |State(calls): State<Arc<Mutex<Vec<String>>>>, uri: Uri| {
                    let calls = calls.clone();
                    async move {
                        let route = uri.path().split('/').nth(1).unwrap().to_owned();
                        let count = {
                            let mut calls = calls.lock().unwrap();
                            calls.push(route.clone());
                            calls.iter().filter(|item| *item == "a").count()
                        };
                        if route == "a" && count <= 2 {
                            return (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
                        }
                        Json(json!({
                            "id":"chat_1",
                            "choices":[{"index":0,"message":{"role":"assistant","content":route},"finish_reason":"stop"}]
                        }))
                        .into_response()
                    }
                },
            )
            .with_state(upstream_calls);
        let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let raw = format!(
            concat!(
                "general_settings: {{master_key: client}}\n",
                "model_list:\n",
                "  - model_name: Probe\n",
                "    litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/a/v1, order: 0}}\n",
                "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
                "  - model_name: Probe\n",
                "    litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://{addr}/b/v1, order: 1}}\n",
                "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            ),
            addr = addr
        );
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("router.yaml"), raw).unwrap();
        fs::write(
            dir.path().join("runtime-settings.env"),
            format!(
                "YOUNG_ROUTER_SAME_DEPLOYMENT_RETRIES={retries}\nYOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=0\n"
            ),
        )
        .unwrap();
        let server = Server::launch(dir);
        let response = server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Probe","messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        task.abort();
        (calls.lock().unwrap().clone(), status)
    }

    assert_eq!(
        run(2).await,
        (
            vec!["a".to_string(), "a".to_string(), "a".to_string()],
            StatusCode::OK
        )
    );
    assert_eq!(
        run(0).await,
        (vec!["a".to_string(), "b".to_string()], StatusCode::OK)
    );
}

#[tokio::test]
async fn route_recovery_state_is_published_while_waiting_and_cleared_on_terminal() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (server, task) = stream_fixture(
        calls,
        &[("missing", "sk-only")],
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.2\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0.1\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .await;
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/route-recovery-state.json");
    let mut chunks = response.bytes_stream();
    let first = tokio::time::timeout(std::time::Duration::from_secs(1), chunks.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let mut text = String::from_utf8_lossy(&first).into_owned();
    assert!(text.contains("cooldown"), "{text}");

    let document = runtime_document(&path);
    let recoveries = document["recoveries"].as_object().unwrap();
    assert_eq!(recoveries.len(), 1, "{document}");
    let record = recoveries.values().next().unwrap();
    assert_eq!(record["status"], "waiting");
    assert_eq!(record["model_group"], "Probe");
    assert_eq!(record["attempt"], 0);
    assert_eq!(record["deployment_id"], "a1b2c3d4");
    assert!(record["attempt_timeout_seconds"].as_f64().is_some());
    assert!(record["cooldown_remaining_seconds"].as_f64().is_some());
    assert!(record["elapsed_seconds"].as_f64().is_some(), "{record}");
    assert!(
        record["remaining_poll_seconds"].as_f64().is_some(),
        "{record}"
    );
    assert_eq!(record["diagnostic"]["kind"], "unknown");
    assert_eq!(
        record["diagnostic"]["title"],
        "Upstream service unavailable"
    );
    assert_eq!(
        record["diagnostic"]["detail"],
        "The upstream returned a temporary server error."
    );
    assert_eq!(record["diagnostic"]["status_code"], 503);
    let cooldown_deployments = record["cooldown_deployments"]
        .as_array()
        .unwrap_or_else(|| panic!("waiting state must name its cooling deployments: {record}"));
    assert_eq!(cooldown_deployments.len(), 1, "{record}");
    assert_eq!(cooldown_deployments[0]["id"], "a1b2c3d4");
    assert_eq!(cooldown_deployments[0]["cooldown_key"], "id:a1b2c3d4");
    assert_eq!(cooldown_deployments[0]["cooldown_failures"], 1);
    assert!(
        cooldown_deployments[0]["cooldown_remaining_seconds"]
            .as_f64()
            .is_some_and(|seconds| seconds > 0.0),
        "{record}"
    );
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("cooldown_deployments"), "{log}");
    assert_eq!(record["request"]["preview"]["latest_user"], "hello");
    assert_eq!(record["request"]["interface"]["client_surface"], "chat");

    while let Some(chunk) = tokio::time::timeout(std::time::Duration::from_secs(2), chunks.next())
        .await
        .unwrap()
    {
        text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
        if text.contains("route_recovery_timeout") {
            break;
        }
    }
    assert!(text.contains("route_recovery_timeout"), "{text}");
    let cleared = runtime_document(&path);
    assert!(
        cleared
            .get("recoveries")
            .and_then(Value::as_object)
            .is_none_or(|entries| entries.is_empty()),
        "{cleared}"
    );
    task.abort();
}

#[tokio::test]
async fn route_recovery_diagnostic_uses_the_billing_refusal_body() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (server, task) = stream_fixture(
        calls,
        &[("billing", "sk-only")],
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.2\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0.1\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .await;
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/route-recovery-state.json");
    let mut chunks = response.bytes_stream();
    let first = tokio::time::timeout(std::time::Duration::from_secs(1), chunks.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("cooldown"));

    let document = runtime_document(&path);
    let record = document["recoveries"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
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
    assert_eq!(record["exception"]["failed_deployment_id"], "a1b2c3d4");
    assert!(
        record["exception"]["text"]
            .as_str()
            .unwrap()
            .contains("insufficient_quota"),
        "{record}"
    );
    task.abort();
}

#[tokio::test]
async fn route_recovery_diagnostic_distinguishes_queue_delay_quota_window_and_capacity() {
    for (route, kind) in [
        ("quota_window", "rate_limit_window"),
        ("queue_wait", "upstream_queued"),
        ("queue_header", "upstream_queued"),
        ("quota_header", "rate_limit_window"),
        ("capacity", "local_capacity"),
    ] {
        let (server, task) = stream_fixture(
            Arc::new(Mutex::new(Vec::new())),
            &[(route, "sk-only")],
            concat!(
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.2\n",
                "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=2\n",
                "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.05\n",
                "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
            ),
        )
        .await;
        let mut response = stream_request(&server).await;
        assert_eq!(response.status(), StatusCode::OK, "{route}");
        let first = response.chunk().await.unwrap().unwrap();
        assert!(
            String::from_utf8_lossy(&first).contains("cooldown"),
            "{route}: {first:?}"
        );
        let path = server
            .dir
            .path()
            .join(".litellm-runtime/route-recovery-state.json");
        let record = loop {
            let document = runtime_document(&path);
            if let Some(record) = document["recoveries"]
                .as_object()
                .and_then(|items| items.values().next())
                && (route != "capacity" || record["diagnostic"]["kind"] == kind)
            {
                break record.clone();
            }
            tokio::select! {
                chunk = response.chunk() => assert!(chunk.unwrap().is_some(), "{route}: {document}"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
            }
        };
        assert_eq!(record["diagnostic"]["kind"], kind, "{record}");
        if route == "capacity" {
            assert!(
                record["diagnostic"].get("status_code").is_none(),
                "{record}"
            );
            task.abort();
            continue;
        }
        assert_eq!(record["diagnostic"]["status_code"], 429);
        if route == "queue_wait" {
            assert_eq!(
                record["exception"]["retry_after_seconds"], 12.345678,
                "{record}"
            );
            assert!(
                record["diagnostic"]["detail"]
                    .as_str()
                    .unwrap()
                    .contains("a 12.3457 s wait"),
                "{record}"
            );
        } else if route == "queue_header" {
            assert!(
                record["exception"].get("retry_after_seconds").is_none(),
                "{record}"
            );
            assert!(
                !record["exception"]["text"]
                    .as_str()
                    .unwrap()
                    .contains("12.5")
            );
            assert!(
                record["diagnostic"]["detail"]
                    .as_str()
                    .unwrap()
                    .contains("stated no wait"),
                "{record}"
            );
        } else {
            assert_eq!(record["exception"]["recovery_policy"], "recovery_cooldown");
        }
        task.abort();
    }
}

#[tokio::test]
async fn quota_headers_affect_route_selection_only_for_closed_reset_windows() {
    for (route, horizon, policy, expected_policy) in [
        ("quota_header", 60, "recovery", "recovery_cooldown"),
        ("quota_header", 180, "recovery", "recovery"),
        ("quota_burst", 60, "recovery", "recovery"),
        ("quota_short", 60, "recovery", "recovery"),
        ("quota_precedence", 60, "recovery", "recovery_cooldown"),
        ("quota_header", 60, "error", "error"),
    ] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let settings = format!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\nYOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\nYOUNG_ROUTER_QUOTA_RESET_COOLDOWN_HORIZON_SECONDS={horizon}\nYOUNG_ROUTER_RECOVERY_POLICY_RATE_LIMIT={policy}\nYOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n"
        );
        let (server, task) = stream_fixture(
            calls.clone(),
            &[(route, "sk-a"), ("fast", "sk-b")],
            &settings,
        )
        .await;
        for _ in 0..2 {
            let response = stream_request(&server).await;
            if policy == "error" {
                assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
                assert_eq!(response.headers()["retry-after"], "120.5");
            } else {
                assert_eq!(response.status(), StatusCode::OK);
                assert!(response.text().await.unwrap().contains("sibling"));
            }
        }
        let called: Vec<_> = calls
            .lock()
            .unwrap()
            .iter()
            .map(|row| row.0.clone())
            .collect();
        let expected = match expected_policy {
            "error" => vec![route, route],
            "recovery" => vec![route, "fast", route, "fast"],
            _ => vec![route, "fast", "fast"],
        };
        assert_eq!(called, expected, "{route} {horizon} {policy}");
        if policy != "error" {
            let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
            let event = log
                .lines()
                .filter_map(|line| line.split_once("litellm_route_trace "))
                .filter_map(|(_, text)| serde_json::from_str::<Value>(text).ok())
                .find(|row| row["event"] == "deployment_failover_marked")
                .unwrap();
            assert_eq!(
                event["exception"]["recovery_policy"], expected_policy,
                "{event}"
            );
            assert!(
                !event["exception"]["text"]
                    .as_str()
                    .unwrap()
                    .contains("120.5")
            );
        }
        task.abort();
    }
}

#[tokio::test]
async fn route_recovery_diagnostic_uses_the_chunk_error_body() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (server, task) = stream_fixture(
        calls,
        &[("chunk_billing", "sk-only")],
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.05\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=3\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.05\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .await;
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/route-recovery-state.json");
    let mut chunks = response.bytes_stream();
    let mut text = String::new();
    let mut observed = None;
    let mut seen = None;
    while observed.is_none() {
        tokio::select! {
            chunk = chunks.next() => {
                let Some(chunk) = chunk else { break };
                text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                let document = runtime_document(&path);
                if let Some(record) = document["recoveries"]
                    .as_object()
                    .and_then(|records| records.values().next())
                {
                    seen = Some(record.clone());
                    if record["diagnostic"]["kind"] == "billing" {
                        observed = Some(record.clone());
                    }
                }
            }
        }
    }
    let record = observed.unwrap_or_else(|| {
        panic!(
            "the chunk error must be reflected in the recovery diagnostic; text={text:?} seen={seen:?}"
        )
    });
    assert_eq!(record["diagnostic"]["kind"], "billing", "{record}");
    assert_eq!(record["diagnostic"]["status_code"], 429, "{record}");
    assert_eq!(record["exception"]["status_code"], 429, "{record}");
    assert_eq!(
        record["exception"]["reason"], "upstream-auth-or-balance",
        "{record}"
    );
    assert_eq!(
        record["exception"]["recovery_policy"], "recovery_cooldown",
        "{record}"
    );
    assert!(
        record["exception"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("insufficient_quota")),
        "{record}"
    );
    assert_eq!(record["exception"]["failed_deployment_id"], "a1b2c3d4");
    while let Some(chunk) = chunks.next().await {
        text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
    }
    assert!(text.contains("recovered"), "{text}");
    task.abort();
}

#[tokio::test]
async fn chunk_error_replaces_the_opening_http_status_in_recovery_state() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (server, task) = stream_fixture(
        calls,
        &[("chunk_billing_after_503", "sk-only")],
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.05\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=3\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.05\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .await;
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/route-recovery-state.json");
    let mut chunks = response.bytes_stream();
    let mut text = String::new();
    let mut observed = None;
    let mut seen = None;
    while observed.is_none() {
        tokio::select! {
            chunk = chunks.next() => {
                let Some(chunk) = chunk else { break };
                text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                let document = runtime_document(&path);
                if let Some(record) = document["recoveries"]
                    .as_object()
                    .and_then(|records| records.values().next())
                {
                    seen = Some(record.clone());
                    if record["diagnostic"]["kind"] == "billing" {
                        observed = Some(record.clone());
                    }
                }
            }
        }
    }
    let record = observed.unwrap_or_else(|| {
        panic!("the chunk error must be reflected in recovery state; text={text:?} seen={seen:?}")
    });
    assert_eq!(record["diagnostic"]["status_code"], 429, "{record}");
    assert_eq!(record["exception"]["status_code"], 429, "{record}");
    assert_eq!(
        record["exception"]["recovery_policy"], "recovery_cooldown",
        "{record}"
    );
    task.abort();
}

#[tokio::test]
async fn filter_deployments_trace_carries_cooldown_deployment_fields() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (server, task) = stream_fixture(
        calls,
        &[("missing", "sk-only")],
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=30\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0.1\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .await;
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut chunks = response.bytes_stream();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), chunks.next()).await;
    drop(chunks);

    let _ = stream_request(&server).await;
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    let filtered = log
        .lines()
        .filter_map(|line| {
            line.split_once("litellm_route_trace ")
                .map(|(_, rest)| rest)
        })
        .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
        .find(|value| {
            value["event"] == "filter_deployments" && value["deployment_cooldown_filtered"] == true
        })
        .unwrap_or_else(|| panic!("no filtered filter_deployments trace:\n{log}"));
    let cooled = filtered["deployment_cooldown_deployments"]
        .as_array()
        .unwrap_or_else(|| panic!("{filtered}"));
    assert_eq!(cooled.len(), 1, "{filtered}");
    assert_eq!(cooled[0]["cooldown_key"], "id:a1b2c3d4");
    assert_eq!(cooled[0]["cooldown_failures"], 1);
    assert_eq!(cooled[0]["network_failure"], false);
    assert!(
        cooled[0]["cooldown_remaining_seconds"]
            .as_f64()
            .is_some_and(|seconds| seconds > 0.0),
        "{filtered}"
    );
    assert!(cooled[0]["cooldown_until"].as_f64().is_some(), "{filtered}");
    task.abort();
}

#[tokio::test]
async fn item_cap_after_delivered_output_records_item_cap_strike_and_cooldown() {
    let calls = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(calls): State<Arc<Mutex<u32>>>| async move {
            *calls.lock().unwrap() += 1;
            (
                [("content-type", "text/event-stream")],
                concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-cap-loop\"}}\n\n",
                    "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp-cap-loop\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_messages\"},\"output\":[{\"type\":\"reasoning\",\"id\":\"rs-loop\"}]}}\n\n",
                ),
            )
                .into_response()
        })
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\nYOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let input = json!([
        {"type": "message", "role": "user", "content": "continue"},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "progress one"}]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "progress two"}]}
    ]);
    let send = |call_id: &'static str| {
        let server = &server;
        let input = input.clone();
        async move {
            server
                .http
                .post(format!("{}/v1/responses", server.base))
                .bearer_auth("client")
                .json(&json!({
                    "model": "Probe",
                    "input": input,
                    "stream": true,
                    "litellm_call_id": call_id,
                    "client_metadata": {"thread_id": "item-cap-thread"},
                }))
                .send()
                .await
                .unwrap()
        }
    };
    let response = send("item-cap-1").await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("response.failed"), "{text}");
    let cooldowns = server
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    let document = runtime_document(&cooldowns);
    let state = &document["cooldowns"]["id:a1b2c3d4"];
    assert_eq!(state["item_cap_cut"], true, "{document}");
    assert_eq!(
        state["item_cap_strikes"].as_array().unwrap().len(),
        1,
        "{document}"
    );
    assert_eq!(state["failures"], 1, "{document}");
    assert_eq!(state["cooldown_until"].as_f64(), Some(0.0), "{document}");

    let response = send("item-cap-2").await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("response.failed"), "{text}");
    let document = runtime_document(&cooldowns);
    let state = &document["cooldowns"]["id:a1b2c3d4"];
    assert_eq!(
        state["item_cap_strikes"].as_array().unwrap().len(),
        2,
        "{document}"
    );
    assert_eq!(state["failures"], 2, "{document}");
    assert!(
        state["cooldown_until"]
            .as_f64()
            .is_some_and(|until| until > 0.0),
        "{document}"
    );

    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    let started = log
        .lines()
        .filter_map(|line| {
            line.split_once("litellm_route_trace ")
                .map(|(_, rest)| rest)
        })
        .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
        .find(|value| value["event"] == "deployment_cooldown_started")
        .unwrap_or_else(|| panic!("no deployment_cooldown_started trace:\n{log}"));
    assert_eq!(started["deployment_id"], "a1b2c3d4");
    assert_eq!(started["cooldown_key"], "id:a1b2c3d4");
    assert_eq!(started["failures"], 2);
    assert_eq!(started["failure_threshold"], 2);
    assert_eq!(started["request_id"], "item-cap-2");
    assert_eq!(
        started["exception"]["reason"],
        "upstream-incomplete-terminal"
    );
    assert_eq!(started["exception"]["recovery_policy"], "recovery_cooldown");
    task.abort();
}

#[tokio::test]
async fn route_recovery_keepalives_use_attempt_fields_and_attempt_phase() {
    #[derive(Clone)]
    struct UpstreamCalls(Arc<Mutex<u32>>);
    let calls = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(state): State<UpstreamCalls>| {
            let state = state.clone();
            async move {
                let attempt = {
                    let mut calls = state.0.lock().unwrap();
                    *calls += 1;
                    *calls
                };
                if attempt == 1 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response();
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"recovered\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-attempt-keepalive\",\"status\":\"completed\",\"output\":[]}}\n\n",
                    ),
                )
                    .into_response()
            }
        })
        .with_state(UpstreamCalls(calls.clone()));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.05\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=2\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch_with(
        dir,
        "300",
        &[(
            "YOUNG_ROUTER_ROUTE_RECOVERY_SSE_KEEPALIVE_SECONDS".into(),
            "0.03".into(),
        )],
    );
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","input":"hi","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut chunks = response.bytes_stream();
    let mut text = String::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    while std::time::Instant::now() < deadline {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(2), chunks.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        text.push_str(std::str::from_utf8(&chunk).unwrap());
        if text.contains("response.completed") {
            break;
        }
    }
    assert!(text.contains("\"phase\":\"cooldown\""), "{text}");
    assert!(text.contains("\"attempt\":0"), "{text}");
    assert!(text.contains("\"phase\":\"attempt\""), "{text}");
    assert!(text.contains("\"attempt\":1"), "{text}");
    assert!(
        text.matches("\"phase\":\"attempt\"").count() >= 2,
        "the in-flight probe must keep the client stream alive: {text}"
    );
    assert!(!text.contains("\"sequence\""), "{text}");
    assert!(text.contains("recovered"), "{text}");
    assert!(text.contains("response.completed"), "{text}");
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_keeps_going_after_a_no_deployments_answer_then_recovers() {
    #[derive(Clone)]
    struct UpstreamCalls(Arc<Mutex<u32>>);
    let calls = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(state): State<UpstreamCalls>| {
            let state = state.clone();
            async move {
                let attempt = {
                    let mut calls = state.0.lock().unwrap();
                    *calls += 1;
                    *calls
                };
                if attempt == 1 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response();
                }
                if attempt == 2 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":"No deployments available for selected model."}})),
                    )
                        .into_response();
                }
                (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"recovered after pool answer\"}}]}\n\n",
                        "data: [DONE]\n\n",
                    ),
                )
                    .into_response()
            }
        })
        .with_state(UpstreamCalls(calls.clone()));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.05\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=2\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("recovered after pool answer"), "{text}");
    assert!(!text.contains("route_recovery_refused"), "{text}");
    assert!(
        *calls.lock().unwrap() >= 3,
        "calls: {}",
        *calls.lock().unwrap()
    );
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    let traces: Vec<Value> = log
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect();
    assert!(
        traces
            .iter()
            .any(|row| row["event"] == "route_recovery_poll_start"),
        "{traces:#?}"
    );
    assert!(
        traces
            .iter()
            .any(|row| row["event"] == "route_recovery_poll_next_attempt_scheduled"),
        "{traces:#?}"
    );
    assert!(
        traces
            .iter()
            .filter(|row| row["event"] == "route_recovery_poll_attempt_start")
            .count()
            >= 2,
        "{traces:#?}"
    );
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_waits_for_a_single_route_router_stated_cooldown() {
    #[derive(Clone)]
    struct UpstreamCalls(Arc<Mutex<u32>>);
    let calls = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(state): State<UpstreamCalls>| {
            let state = state.clone();
            async move {
                let attempt = {
                    let mut calls = state.0.lock().unwrap();
                    *calls += 1;
                    *calls
                };
                if attempt == 1 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response();
                }
                if attempt == 2 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":"No deployments available for selected model, Try again in 0.05 seconds."}})),
                    )
                        .into_response();
                }
                (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"recovered after stated cooldown\"}}]}\n\n",
                        "data: [DONE]\n\n",
                    ),
                )
                    .into_response()
            }
        })
        .with_state(UpstreamCalls(calls.clone()));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.05\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=5\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let started = std::time::Instant::now();
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "stream":true,
            "messages":[{"role":"user","content":"hello"}],
            "_target_order":0.0,
            "_excluded_deployment_ids":["deadbeef"],
            "litellm_metadata":{"excluded_deployment_ids":["deadbeef"]}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("recovered after stated cooldown"), "{text}");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "the stated cooldown must be served out: {:?}",
        started.elapsed()
    );
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_stops_after_two_single_route_empty_pool_rounds() {
    #[derive(Clone)]
    struct UpstreamCalls(Arc<Mutex<u32>>);
    let calls = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(state): State<UpstreamCalls>| {
            let state = state.clone();
            async move {
                let attempt = {
                    let mut calls = state.0.lock().unwrap();
                    *calls += 1;
                    *calls
                };
                if attempt == 1 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response();
                }
                (
                    StatusCode::BAD_REQUEST,
                    Json(
                        json!({"error":{"message":"No deployments available for selected model."}}),
                    ),
                )
                    .into_response()
            }
        })
        .with_state(UpstreamCalls(calls.clone()));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.05\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=5\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let started = std::time::Instant::now();
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("route_recovery_timeout"), "{text}");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(*calls.lock().unwrap(), 3);
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_refreshes_order_and_clears_exclusions_after_no_deployments() {
    #[derive(Clone)]
    struct Upstream {
        calls: Arc<Mutex<Vec<String>>>,
    }
    let calls = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(|State(state): State<Upstream>, uri: Uri| async move {
            let route = uri.path().split('/').nth(1).unwrap().to_owned();
            state.calls.lock().unwrap().push(route.clone());
            if route == "second" {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error":{"message":"temporarily unavailable"}})),
                )
                    .into_response();
            }
            (
                [("content-type", "text/event-stream")],
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"recovered on order 1\"}}]}\n\n",
                    "data: [DONE]\n\n",
                ),
            )
                .into_response()
        })
        .with_state(Upstream {
            calls: calls.clone(),
        });
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/first/v1, order: 1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://{addr}/second/v1, order: 2}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=1\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=1\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "stream":true,
            "messages":[{"role":"user","content":"hello"}],
            "_target_order":2,
            "_excluded_deployment_ids":["a1b2c3d4"],
            "litellm_metadata":{"excluded_deployment_ids":["a1b2c3d4"],"request_id":"poll-refresh-order"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("recovered on order 1"), "{text}");
    assert!(!text.contains("route_recovery_timeout"), "{text}");
    assert_eq!(*calls.lock().unwrap(), vec!["second", "first"]);
    let traces: Vec<Value> = fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect();
    let reset = traces
        .iter()
        .find(|row| row["event"] == "route_recovery_poll_route_pool_reset")
        .unwrap_or_else(|| panic!("{traces:#?}"));
    assert_eq!(reset["poll_attempt"], 2);
    assert_eq!(reset["next_target_order"], 1.0);
    assert_eq!(reset["excluded_deployment_ids"], json!(["a1b2c3d4"]));
    assert_eq!(reset["request_id"], "poll-refresh-order");
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_bounds_a_single_route_channel_refusal() {
    #[derive(Clone)]
    struct UpstreamCalls(Arc<Mutex<u32>>);
    let calls = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(state): State<UpstreamCalls>| {
            let state = state.clone();
            async move {
                *state.0.lock().unwrap() += 1;
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error":{"message":"upstream access forbidden, please contact administrator"}})),
                )
                    .into_response()
            }
        })
        .with_state(UpstreamCalls(calls.clone()));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=5\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=1\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let started = std::time::Instant::now();
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(
        text.contains("upstream_route_failure"),
        "the channel-refused stop names its cause: {text}"
    );
    assert!(
        text.contains("station behind this route refused"),
        "the terminal is the original channel-refused sentence: {text}"
    );
    assert!(
        text.contains("no other route"),
        "a single-route group says so: {text}"
    );
    assert!(!text.contains("route_recovery_refused"), "{text}");
    assert_eq!(
        *calls.lock().unwrap(),
        1 + 3,
        "one opening attempt plus three bounded poll rounds"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "the bound ends the poll instead of holding the window: {:?}",
        started.elapsed()
    );
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("route_recovery_poll_channel_refused_exhausted"),
        "{log}"
    );
    let traces: Vec<Value> = log
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect();
    let attempts: Vec<&Value> = traces
        .iter()
        .filter(|row| row["event"] == "route_recovery_poll_attempt_start")
        .collect();
    assert_eq!(attempts.len(), 3, "{traces:#?}");
    assert!(
        attempts.iter().all(|row| row["target_order"].is_null()),
        "each poll round clears this request's target order: {attempts:#?}"
    );
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_stops_after_the_first_single_route_body_refusal() {
    #[derive(Clone)]
    struct UpstreamCalls(Arc<Mutex<u32>>);
    let calls = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(state): State<UpstreamCalls>| {
            let state = state.clone();
            async move {
                *state.0.lock().unwrap() += 1;
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"extra_body: extra inputs are not permitted"}})),
                )
                    .into_response()
            }
        })
        .with_state(UpstreamCalls(calls.clone()));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=30\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=1\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let started = std::time::Instant::now();
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(
        text.contains("invalid_prompt"),
        "the body refusal is the original invalid_prompt terminal: {text}"
    );
    assert!(
        text.contains("field layout"),
        "the terminal names the refused body: {text}"
    );
    assert!(!text.contains("route_recovery_refused"), "{text}");
    assert!(
        text.contains("\"error\""),
        "the turn ends terminally: {text}"
    );
    assert_eq!(
        *calls.lock().unwrap(),
        1 + 1,
        "the single-route body refusal is retried exactly once"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "the poll stops instead of holding the window: {:?}",
        started.elapsed()
    );
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_traces_context_size_error_and_stops() {
    #[derive(Clone)]
    struct UpstreamCalls(Arc<Mutex<u32>>);
    let calls = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(state): State<UpstreamCalls>| {
            let state = state.clone();
            async move {
                let attempt = {
                    let mut calls = state.0.lock().unwrap();
                    *calls += 1;
                    *calls
                };
                if attempt == 1 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response();
                }
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"This model's maximum context length is 128000 tokens. Please reduce the length of the input."}})),
                )
                    .into_response()
            }
        })
        .with_state(UpstreamCalls(calls.clone()));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.05\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=5\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=1\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("context_length_exceeded"), "{text}");
    assert_eq!(*calls.lock().unwrap(), 2);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("route_recovery_poll_context_size_error"),
        "{log}"
    );
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_excludes_a_thinking_replay_contract_route_and_recovers_on_a_sibling() {
    #[derive(Clone)]
    struct UpstreamCalls(Arc<Mutex<Vec<String>>>);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(|State(state): State<UpstreamCalls>, uri: Uri| async move {
            let route = uri.path().split('/').nth(1).unwrap().to_owned();
            let hits = {
                let mut calls = state.0.lock().unwrap();
                calls.push(route.clone());
                calls.iter().filter(|item| **item == route).count()
            };
            if hits == 1 {
                if route == "first" {
                    // Keep the two cooldowns apart so the poll attempt only
                    // reopens the refused deployment.
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error":{"message":"temporarily unavailable"}})),
                )
                    .into_response();
            }
            if route == "first" {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"the `reasoning_text` in the thinking mode must be passed back to the api."}})),
                )
                    .into_response();
            }
            (
                [("content-type", "text/event-stream")],
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"recovered after route excluded\"}}]}\n\n",
                    "data: [DONE]\n\n",
                ),
            )
                .into_response()
        })
        .with_state(UpstreamCalls(calls.clone()));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/first/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/second/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.5\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=5\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=1\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("recovered after route excluded"), "{text}");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    let trace: Vec<Value> = log.lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str::<Value>(payload).ok())
        .map(|row| json!({"event":row["event"],"attempt":row["attempt"],"status":row["status"],"status_code":row["status_code"],"deployment":row["deployment_id"],"reason":row["reason"],"exception_reason":row["exception"]["reason"]}))
        .collect();
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            "first".to_string(),
            "second".to_string(),
            "first".to_string(),
            "second".to_string()
        ],
        "{trace:?}"
    );
    assert!(log.contains("route_recovery_poll_route_excluded"), "{log}");
    assert!(log.contains("route_recovery_poll_success"), "{log}");
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_strips_encrypted_replay_on_a_decrypt_refusal() {
    #[derive(Clone)]
    struct UpstreamCalls(Arc<Mutex<u32>>);
    let calls = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(state): State<UpstreamCalls>| {
            let state = state.clone();
            async move {
                let attempt = {
                    let mut calls = state.0.lock().unwrap();
                    *calls += 1;
                    *calls
                };
                if attempt == 1 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response();
                }
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"Encrypted function output content could not be decrypted or decoded."}})),
                )
                    .into_response()
            }
        })
        .with_state(UpstreamCalls(calls.clone()));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.05\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=5\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=1\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "stream":true,
            "input":[
                {"role":"user","content":"hello"},
                {"type":"reasoning","encrypted_content":"gAAAA-signed"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("encrypted_replay_unreadable"), "{text}");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("route_recovery_poll_encrypted_replay_stripped"),
        "{log}"
    );
    assert!(log.contains("\"dropped_items\":1"), "{log}");
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_traces_not_actionable_instead_of_holding_the_stream() {
    let calls = Arc::new(Mutex::new(0u32));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move || {
        let seen = seen.clone();
        async move {
            *seen.lock().unwrap() += 1;
            (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{"message":"content policy violation"}})),
            )
                .into_response()
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=5\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = stream_request(&server).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let _ = response.text().await.unwrap();
    assert_eq!(*calls.lock().unwrap(), 1);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("route_recovery_poll_not_actionable"), "{log}");
    upstream.abort();
}

#[tokio::test]
async fn route_recovery_poll_traces_body_size_rejected_and_returns_the_original_503() {
    let calls = Arc::new(Mutex::new(0u32));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move || {
        let seen = seen.clone();
        async move {
            *seen.lock().unwrap() += 1;
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error":{"message":"temporarily unavailable"}})),
            )
                .into_response()
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=5\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "stream":true,
            "messages":[{"role":"user","content":"hello"}],
            "litellm_metadata":{"request_body_size_rejected":true}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let _ = response.text().await.unwrap();
    assert_eq!(*calls.lock().unwrap(), 1);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        log.contains("route_recovery_poll_body_size_rejected"),
        "{log}"
    );
    upstream.abort();
}

#[tokio::test]
async fn messages_recovery_streams_before_stop_and_never_replays_delivered_content() {
    for ending in ["stop", "error", "eof"] {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = (calls.clone(), release.clone());
        let app = Router::new().fallback(move || {
            let (calls, release) = state.clone();
            async move {
                if calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let events = async_stream::stream! {
                    yield Ok::<_, std::convert::Infallible>(concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_recovered\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"first\"}}\n\n",
                    ));
                    release.notified().await;
                    if ending == "stop" {
                        yield Ok(concat!(
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                        ));
                    } else if ending == "error" {
                        yield Ok("event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"fixture_busy\"}}\n\n");
                    }
                };
                ([("content-type", "text/event-stream")], Body::from_stream(events)).into_response()
            }
        });
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("router.yaml"), format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: claude-opus-5-6\n    litellm_params: {{model: anthropic/claude-opus-5-6, api_key: k, api_base: http://{addr}}}\n    model_info: {{id: a1b2c3d4, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
        )).unwrap();
        fs::write(
            dir.path().join("runtime-settings.env"),
            concat!(
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.1\n",
                "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=4\n",
                "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
                "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0.03\n",
            ),
        )
        .unwrap();
        let server = Server::launch(dir);
        let request = json!({"model":"claude-opus-5-6","stream":true,"max_tokens":32,
            "messages":[{"role":"user","content":"hi"}]});
        let mut response = post_messages(&server, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !String::from_utf8_lossy(&body).contains("text_delta") {
                body.extend_from_slice(&response.chunk().await.unwrap().unwrap());
            }
        })
        .await
        .expect("recovery held the first delta until message_stop");
        release.notify_one();
        body.extend_from_slice(&response.bytes().await.unwrap());
        let events = std::str::from_utf8(&body).unwrap();
        assert_eq!(events.matches("event: message_start").count(), 1);
        assert_eq!(events.matches("event: content_block_delta").count(), 1);
        assert_eq!(
            events.matches("event: message_stop").count(),
            usize::from(ending == "stop")
        );
        assert_eq!(
            events.matches("event: error").count(),
            usize::from(ending != "stop")
        );
        if ending == "error" {
            assert!(events.contains("fixture_busy"));
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
        let outcomes: Vec<_> = super::logs::request_records(&server)
            .into_iter()
            .filter_map(|row| match row["status"].as_str()? {
                "success" | "failure" | "aborted" => Some(row["status"].clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                "failure",
                if ending == "stop" {
                    "success"
                } else {
                    "failure"
                }
            ]
        );
        upstream.abort();
    }
}

#[tokio::test]
async fn route_recovery_poll_attempt_before_delivery_buffers_a_non_deliverable_attempt() {
    #[derive(Clone)]
    struct UpstreamCalls(Arc<Mutex<u32>>);
    let calls = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(state): State<UpstreamCalls>| {
            let state = state.clone();
            async move {
                let attempt = {
                    let mut calls = state.0.lock().unwrap();
                    *calls += 1;
                    *calls
                };
                if attempt == 1 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response();
                }
                if attempt == 2 {
                    return (
                        [("content-type", "text/event-stream")],
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-attempt-empty\",\"status\":\"in_progress\"}}\n\n",
                    )
                        .into_response();
                }
                (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"recovered after empty attempt\"}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-after-empty\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"recovered after empty attempt\"}]}]}}\n\n",
                    ),
                )
                    .into_response()
            }
        })
        .with_state(UpstreamCalls(calls.clone()));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.05\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=2\n",
            "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.02\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=1\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=1\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","input":"hello","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("recovered after empty attempt"), "{text}");
    assert!(!text.contains("resp-attempt-empty"), "{text}");
    assert_eq!(*calls.lock().unwrap(), 3);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("route_recovery_poll_attempt_empty"), "{log}");
    upstream.abort();
}

#[tokio::test]
async fn transport_cut_across_hosts_clears_the_first_cooldown() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut request = [0u8; 16 * 1024];
                let _ = socket.read(&mut request).await;
                let response = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n40\r\n{\"choices\":[{\"delta\":{\"content\":\"x";
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://localhost:{port}/a/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://127.0.0.1:{port}/b/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        port = addr.port()
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\nYOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\nYOUNG_ROUTER_DEPLOYMENT_COOLDOWN_ORDINARY_ENABLED=1\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .bearer_auth("client")
            .json(
                &json!({"model":"Probe","stream":true,"messages":[{"role":"user","content":"hi"}]}),
            )
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), response.text()).await;
    let stored = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    let cooldowns = &stored["cooldowns"];
    let first = &cooldowns["id:a1b2c3d4"];
    assert_eq!(first["failures"], 0);
    assert_eq!(first["cooldown_until"], 0.0);
    assert_eq!(first["correlated_transport_cut"], true);
    assert_eq!(first["correlated_with"], "127.0.0.1");
    assert!(!first["stream_cut_strikes"].as_array().unwrap().is_empty());
    let second = &cooldowns["id:b1b2c3d4"];
    assert_eq!(second["failures"], 0);
    assert_eq!(second["cooldown_until"], 0.0);
    assert_eq!(second["correlated_transport_cut"], true);
    assert_eq!(second["correlated_with"], "localhost");
    assert!(!second["stream_cut_strikes"].as_array().unwrap().is_empty());
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("deployment_cooldown_started"), "{log}");
    assert!(
        log.matches("deployment_cooldown_cleared").count() >= 1,
        "{log}"
    );
    assert!(
        log.contains("\"reason\":\"correlated_transport_cut\""),
        "{log}"
    );
    assert!(log.contains("correlated_transport_cut:localhost"), "{log}");
    task.abort();
}
