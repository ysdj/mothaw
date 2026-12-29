use super::*;
use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, Uri},
    response::IntoResponse,
};
use std::sync::{Arc, Mutex};

async fn fixture(enabled: bool) -> (Server, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    fixture_orders(enabled, 0, 0).await
}

async fn fixture_orders(
    enabled: bool,
    first_order: usize,
    second_order: usize,
) -> (Server, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            |State(calls): State<Arc<Mutex<Vec<String>>>>, uri: Uri| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                calls.lock().unwrap().push(route.clone());
                Json(json!({
                    "id":"chat_1",
                    "choices":[{"index":0,"message":{"role":"assistant","content":route},"finish_reason":"stop"}]
                }))
                .into_response()
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/a/v1, order: {first_order}}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://{addr}/b/v1, order: {second_order}}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr,
        first_order = first_order,
        second_order = second_order,
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        format!(
            "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY={}\n",
            usize::from(enabled)
        ),
    )
    .unwrap();
    (Server::launch(dir), calls, task)
}

async fn ask(server: &Server, session: Option<&str>) -> Value {
    ask_body(
        server,
        session,
        json!({"model":"Probe","messages":[{"role":"user","content":"hi"}]}),
    )
    .await
}

async fn ask_body(server: &Server, session: Option<&str>, body: Value) -> Value {
    let mut request = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client");
    if let Some(session) = session {
        request = request.header("session_id", session);
    }
    request
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn prompt_cache_key_is_a_fallback_session_affinity_id() {
    let (server, calls, task) = fixture(true).await;
    let body = json!({
        "model":"Probe",
        "prompt_cache_key":"pi-thread-1",
        "messages":[{"role":"user","content":"hi"}]
    });
    assert_eq!(
        ask_body(&server, None, body.clone()).await["choices"][0]["message"]["content"],
        "a"
    );
    assert_eq!(
        ask_body(&server, None, body).await["choices"][0]["message"]["content"],
        "a"
    );
    assert_eq!(*calls.lock().unwrap(), vec!["a", "a"]);
    let file = server
        .dir
        .path()
        .join(".litellm-runtime/session-deployment-affinity.json");
    let stored = runtime_document(&file);
    assert_eq!(
        stored["session=pi-thread-1 model=Probe"]["deployment_id"],
        "a1b2c3d4"
    );
    task.abort();
}

#[tokio::test]
async fn cache_bound_replay_returns_to_the_lowest_order_route() {
    let (server, calls, task) = fixture_orders(true, 0, 1).await;
    let file = server
        .dir
        .path()
        .join(".litellm-runtime/session-deployment-affinity.json");
    let updated_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    runtime_store::update_document(&file, |document| {
        *document = json!({
            "session=pi-thread-1 model=Probe": {
                "deployment_id": "b1b2c3d4",
                "route_key": "b1b2c3d4",
                "unstable_deployments": ["a1b2c3d4"],
                "rejected_reasoning": ["rs_from_b"],
                "updated_at": updated_at
            }
        })
        .as_object()
        .unwrap()
        .clone();
    })
    .unwrap();
    let reply = ask_body(
        &server,
        None,
        json!({
            "model":"Probe",
            "prompt_cache_key":"pi-thread-1",
            "messages":[{"role":"user","content":"hi"}]
        }),
    )
    .await;
    assert_eq!(reply["choices"][0]["message"]["content"], "a");
    assert_eq!(*calls.lock().unwrap(), vec!["a"]);
    let stored = runtime_document(&file);
    let entry = &stored["session=pi-thread-1 model=Probe"];
    assert_eq!(entry["deployment_id"], "a1b2c3d4");
    assert!(entry.get("unstable_deployments").is_none());
    assert!(entry.get("rejected_reasoning").is_none());
    assert_eq!(
        entry["rejected_by_deployment"],
        json!({"b1b2c3d4": ["rs_from_b"]})
    );
    task.abort();
}

#[tokio::test]
async fn prompt_cache_key_disables_cross_deployment_hedging() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<String>>>>, uri: Uri| {
                let calls = calls.clone();
                async move {
                    let route = uri.path().split('/').nth(1).unwrap().to_owned();
                    calls.lock().unwrap().push(route.clone());
                    if route == "slow" {
                        tokio::time::sleep(std::time::Duration::from_millis(220)).await;
                    }
                    (
                        [("content-type", "text/event-stream")],
                        format!(
                            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{route}\"}}}}]}}\n\n\
                             data: [DONE]\n\n"
                        ),
                    )
                        .into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        format!(
            concat!(
                "general_settings: {{master_key: client}}\n",
                "model_list:\n",
                "  - model_name: Probe\n",
                "    litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/slow/v1, order: 0}}\n",
                "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
                "  - model_name: Probe\n",
                "    litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://{addr}/fast/v1, order: 1}}\n",
                "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            ),
            addr = addr
        ),
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
            "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.03\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=2\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=3\n",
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
            "prompt_cache_key":"pi-thread-hedge",
            "messages":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("slow"), "{body}");
    assert!(started.elapsed() >= std::time::Duration::from_millis(180));
    assert_eq!(*calls.lock().unwrap(), vec!["slow"]);
    task.abort();
}

#[tokio::test]
async fn a_session_stays_on_its_warm_route_and_disabling_restores_rotation() {
    let (server, calls, task) = fixture(true).await;
    assert_eq!(
        ask(&server, Some("session-1")).await["choices"][0]["message"]["content"],
        "a"
    );
    assert_eq!(
        ask(&server, Some("session-1")).await["choices"][0]["message"]["content"],
        "a"
    );
    assert_eq!(*calls.lock().unwrap(), vec!["a", "a"]);
    let file = server
        .dir
        .path()
        .join(".litellm-runtime/session-deployment-affinity.json");
    let stored = runtime_document(&file);
    assert_eq!(
        stored["session=session-1 model=Probe"]["deployment_id"],
        "a1b2c3d4"
    );
    task.abort();

    let (server, calls, task) = fixture(false).await;
    assert_eq!(
        ask(&server, Some("session-1")).await["choices"][0]["message"]["content"],
        "a"
    );
    assert_eq!(
        ask(&server, Some("session-1")).await["choices"][0]["message"]["content"],
        "b"
    );
    assert_eq!(*calls.lock().unwrap(), vec!["a", "b"]);
    task.abort();
}

#[tokio::test]
async fn stalled_codex_tool_cache_archives_only_the_stable_prefix_after_restart() {
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let captured = inputs.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let mut inputs = captured.lock().unwrap();
        inputs.push(body["input"].clone());
        let turn = inputs.len();
        async move {
            let cached = if (4..=8).contains(&turn) {8192} else {96000};
            let event = json!({"type":"response.completed","response":{
                "id":format!("resp_{turn}"),"status":"completed",
                "usage":{"input_tokens":100000+turn,"input_tokens_details":{"cached_tokens":cached}},
                "output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"ok"}]}]
            }});
            ([("content-type","text/event-stream")],format!("event: response.completed\ndata: {event}\n\n"))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let mut server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gpt-6\n   litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/v1}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    ));
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/session-deployment-affinity.json");
    let items:Vec<_> = (0..125).flat_map(|n| [
        json!({"type":"function_call","name":"read","call_id":n.to_string(),"arguments":format!(r#"{{"line":{n}}}"#)}),
        json!({"type":"function_call_output","call_id":n.to_string(),"output":"private output"})
    ]).collect();
    for (turn, count) in [100, 101, 102, 103, 103, 103, 104, 105, 106, 121, 125]
        .into_iter()
        .enumerate()
    {
        if count == 106 {
            let state = runtime_document(&path);
            assert!(!state.to_string().contains("private output"));
            assert_eq!(
                state["session=parent model=gpt-6"]["tool_replay"]["a1b2c3d4"]["thread"]["cutoff"],
                80,
                "{state}"
            );
            server = server.restart_with(|_| {});
        }
        let response = server.http.post(format!("{}/v1/responses",server.base))
            .bearer_auth("client").header("originator","codex_cli_rs").header("session-id","parent")
            .header("thread-id",if count==125 {"child"} else {"thread"})
            .json(&json!({"model":"gpt-6","stream":true,"prompt_cache_key":"thread","input":&items[..count*2]}))
            .send().await.unwrap();
        assert_eq!(response.status(), 200);
        let text = response.text().await.unwrap();
        assert!(text.contains("response.completed"), "{text}");
        let captured = inputs.lock().unwrap();
        let actual = captured[turn].as_array().unwrap();
        if matches!(count, 106 | 121) {
            assert_eq!(actual.len(), 2 * count - 80);
            let quoted = actual[0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .lines()
                .last()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Vec<Value>>(quoted).unwrap(),
                items[..2]
            );
            assert_eq!(actual[80..], items[160..2 * count]);
            if count == 121 {
                let previous = captured[turn - 1].as_array().unwrap();
                assert_eq!(&actual[..previous.len()], previous.as_slice());
            }
        } else {
            assert_eq!(actual.len(), count * 2);
        }
    }
    assert_eq!(
        super::responses_request::route_trace_records(&server)
            .iter()
            .filter(|e| e["event"] == "responses_stable_tool_replay" && e["count"] == 80)
            .count(),
        2
    );
    task.abort();
}

#[tokio::test]
async fn streaming_responses_reasoning_refusals_only_skip_rejected_items() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let captured = inputs.clone();
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<String>>>>, uri: Uri, Json(body): Json<Value>| {
                captured.lock().unwrap().push(body["input"].clone());
                let calls = calls.clone();
                async move {
                    let route = uri.path().split('/').nth(1).unwrap().to_owned();
                    let a_calls = {
                        let mut calls = calls.lock().unwrap();
                        calls.push(route.clone());
                        calls.iter().filter(|item| *item == "a").count()
                    };
                    let removed = if route == "a" && a_calls > 1 {
                        json!([{"type":"reasoning","action":"removed","reason":"organization_mismatch","id":format!("rs_{}", a_calls - 1)}])
                    } else {
                        json!([])
                    };
                    let terminal = json!({
                        "type":"response.completed",
                        "response":{
                            "id":format!("resp_{route}_{a_calls}"),
                            "status":"completed",
                            "input_transformations":removed,
                            "output":[
                                {"id":format!("rs_{a_calls}"),"type":"reasoning","encrypted_content":"signature","summary":[]},
                                {"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":route,"annotations":[]}]}
                            ]
                        }
                    });
                    ([("content-type", "text/event-stream")], format!("event: response.completed\ndata: {terminal}\n\n")).into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        format!(
            concat!(
                "general_settings: {{master_key: client}}\n",
                "model_list:\n",
                "  - model_name: Probe\n",
                "    litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/a/v1, order: 0}}\n",
                "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
                "  - model_name: Probe\n",
                "    litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://{addr}/b/v1, order: 0}}\n",
                "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            ),
            addr = addr
        ),
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY=1\n",
    )
    .unwrap();
    let server = Server::launch(dir);

    // Replay all history. Only the newly issued item should reach this peer.
    for turn in 0..4 {
        let mut input = Vec::new();
        for id in 1..=turn {
            input.push(json!({
                "id":format!("rs_{id}"),"type":"reasoning","encrypted_content":"signature","summary":[]
            }));
        }
        input.push(json!({"role":"user","content":"continue"}));
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("session_id", "stream-feedback")
            .json(&json!({
                "model":"Probe",
                "stream":true,
                "prompt_cache_key":"stream-feedback",
                "input":input
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let text = response.text().await.unwrap();
        assert!(text.contains("response.completed"), "{text}");
        let captured = inputs.lock().unwrap();
        let items = captured[turn].as_array().unwrap();
        assert_eq!(items.len(), if turn == 0 { 1 } else { 2 }, "{items:?}");
        assert_eq!(items.last().unwrap()["role"], "user");
        if turn != 0 {
            assert_eq!(items[0]["id"], format!("rs_{turn}"));
        }
    }

    assert_eq!(*calls.lock().unwrap(), vec!["a", "a", "a", "a"]);
    let file = server
        .dir
        .path()
        .join(".litellm-runtime/session-deployment-affinity.json");
    let stored = runtime_document(&file);
    assert_eq!(
        stored["session=stream-feedback model=Probe"]["rejected_by_deployment"],
        json!({"a1b2c3d4": ["rs_1", "rs_2", "rs_3"]})
    );
    assert!(
        stored["session=stream-feedback model=Probe"]
            .get("unstable_deployments")
            .is_none()
    );
    let traces = super::responses_request::route_trace_records(&server);
    assert_eq!(
        traces
            .iter()
            .filter(
                |record| record["event"] == "responses_reasoning_rejected" && record["count"] == 1
            )
            .count(),
        3
    );
    task.abort();
}

#[tokio::test]
async fn signed_reasoning_refusals_remain_deployment_specific_after_failure_and_restart() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let route = uri.path().split('/').nth(1).unwrap();
            let ids: Vec<_> = body["input"].as_array().unwrap().iter()
                .filter_map(|item| item["id"].as_str()).collect();
            let turn = {
                let mut seen = capture.lock().unwrap();
                seen.push(json!([route, ids]));
                seen.len()
            };
            if turn == 2 {
                return (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
            }
            let mut reply = json!({
                "id":"resp_ok", "object":"response", "status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
            });
            if turn == 1 || turn == 3 {
                let refused = if route == "a" { "one" } else { "two" };
                reply["input_transformations"] = json!([{"type":"reasoning","id":refused,"action":"removed","reason":"organization_mismatch"}]);
            }
            Json(reply).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n\
         - model_name: Probe\n  litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/a/v1, order: 1}}\n  model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n\
         - model_name: Probe\n  litellm_params: {{model: openai/actual, api_key: key-b, api_base: http://{addr}/b/v1, order: 2}}\n  model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    ));
    let post = |server: &Server, order: u8| {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("session-id", "replay")
            .json(&json!({
                "model":"Probe", "_target_order":order,
                "input":[
                    {"type":"reasoning","id":"one","encrypted_content":"first"},
                    {"type":"reasoning","id":"two","encrypted_content":"second"},
                    {"type":"reasoning","id":"new","encrypted_content":"third"},
                    {"type":"message","role":"user","content":"continue"}
                ]
            }))
            .send()
    };
    assert_eq!(post(&server, 1).await.unwrap().status(), StatusCode::OK);
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/session-deployment-affinity.json");
    let key = "session=replay model=Probe";
    let first = runtime_document(&path);
    assert_eq!(first[key]["deployment_id"], "a1b2c3d4");
    assert!(post(&server, 1).await.unwrap().status().is_server_error());
    let cleared = runtime_document(&path);
    assert_eq!(
        cleared[key],
        json!({"updated_at":first[key]["updated_at"], "rejected_by_deployment":{"a1b2c3d4":["one"]}})
    );
    assert_eq!(post(&server, 2).await.unwrap().status(), StatusCode::OK);
    let server = server.restart_with(|_| {});
    for order in [1, 2] {
        assert_eq!(post(&server, order).await.unwrap().status(), StatusCode::OK);
    }
    assert_eq!(
        runtime_document(&path)[key]["rejected_by_deployment"],
        json!({"a1b2c3d4":["one"], "b1b2c3d4":["two"]})
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [
            json!(["a", ["one", "two", "new"]]),
            json!(["a", ["two", "new"]]),
            json!(["b", ["one", "two", "new"]]),
            json!(["a", ["two", "new"]]),
            json!(["b", ["one", "new"]]),
        ]
    );
    task.abort();
}

#[tokio::test]
async fn a_failed_sticky_route_clears_affinity_and_still_reaches_its_peer() {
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
                    if route == "a" && count > 1 {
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
        "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY=1\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    assert_eq!(
        ask(&server, Some("stable-session")).await["choices"][0]["message"]["content"],
        "a"
    );
    // Once sticky, the selected order tier is narrowed to that deployment.
    // Its refusal stays within that tier rather than jumping to another one.
    let peer = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .header("session_id", "stable-session")
        .json(&json!({
            "model":"Probe",
            "messages":[{"role":"user","content":"hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert!(peer.status().is_client_error() || peer.status().is_server_error());
    assert_eq!(*calls.lock().unwrap(), vec!["a", "a"]);
    let stored = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/session-deployment-affinity.json"),
    );
    assert!(
        stored
            .get("session=stable-session model=Probe")
            .is_none_or(|entry| entry["deployment_id"] != "b1b2c3d4")
    );
    task.abort();
}

#[tokio::test]
async fn restart_keeps_prompt_cache_affinity_for_the_next_pi_turn() {
    let (mut server, calls, task) = fixture(true).await;
    let body = json!({
        "model":"Probe",
        "prompt_cache_key":"pi-thread-restart",
        "messages":[{"role":"user","content":"first turn"}]
    });
    assert_eq!(
        ask_body(&server, None, body.clone()).await["choices"][0]["message"]["content"],
        "a"
    );
    let file = server
        .dir
        .path()
        .join(".litellm-runtime/session-deployment-affinity.json");
    runtime_store::update_document(&file, |document| {
        document["session=pi-thread-restart model=Probe"]["deployment_id"] = "b1b2c3d4".into();
    })
    .unwrap();

    // A reload keeps the warm deployment identity rather than deleting the
    // affinity store and sending the next Pi turn to a cold account.
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let reopened = Server::launch(dir);
    assert_eq!(
        ask_body(&reopened, None, body).await["choices"][0]["message"]["content"],
        "b"
    );
    assert_eq!(*calls.lock().unwrap(), vec!["a", "b"]);
    let file = reopened
        .dir
        .path()
        .join(".litellm-runtime/session-deployment-affinity.json");
    assert!(runtime_store::has_document(&file).unwrap());
    task.abort();
}

async fn turn_limit_fixture(
    always_refuse: bool,
) -> (Server, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  headers: axum::http::HeaderMap,
                  Json(body): Json<Value>| async move {
                calls.lock().unwrap().push(json!({"body":body,"session":headers.get("session-id").and_then(|v|v.to_str().ok())}));
                if always_refuse || body["prompt_cache_key"] == "limited" {
                    return (StatusCode::BAD_REQUEST, Json(json!({"error":{
                        "type":"invalid_request_error","code":"invalid_request_error",
                        "message":"This session has reached its limit of 100 turns. Start a new session to continue. Completed turns are unaffected."
                    }}))).into_response();
                }
                let reply = json!({"id":"resp_ok","object":"response","status":"completed","output":[{
                    "id":"msg_ok","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"OK","annotations":[]}]
                }]});
                if body["stream"] == true {
                    let event = json!({"type":"response.completed","response":reply});
                    ([("content-type","text/event-stream")], format!("event: response.completed\ndata: {event}\n\n")).into_response()
                } else {
                    Json(reply).into_response()
                }
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), format!(concat!(
        "general_settings: {{master_key: client}}\n",
        "model_list:\n",
        "  - model_name: Probe\n",
        "    litellm_params: {{model: openai/actual, api_key: key-a, api_base: http://{addr}/v1, order: 0}}\n",
        "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
    ), addr=addr)).unwrap();
    (Server::launch(dir), calls, task)
}

#[tokio::test]
async fn responses_turn_limit_renews_only_the_upstream_cache_key_and_keeps_it_after_restart() {
    let (mut server, calls, task) = turn_limit_fixture(false).await;
    for path in ["/models", "/v1/models"] {
        let listing: Value = server
            .http
            .get(format!("{}{path}", server.base))
            .bearer_auth("client")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            listing["data"][0]["pi_compat"]["openai-responses"]["supportsMidConvoSystemMessages"],
            true
        );
    }
    let mut body = json!({
        "model":"Probe","prompt_cache_key":"limited","store":false,
        "input":[{"role":"user","content":"hi"}],
        "reasoning":{"effort":"high"},
        "tools":[{"type":"function","name":"read","parameters":{"type":"object","properties":{}}}]
    });
    for turn in 0..3 {
        if turn == 1 {
            let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
            drop(server);
            server = Server::launch(dir);
        }
        body["stream"] = (turn > 0).into();
        let reply = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("session-id", "pi-session")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 200, "{}", reply.text().await.unwrap());
        let text = reply.text().await.unwrap();
        if turn > 0 {
            assert!(text.contains("response.completed"), "{text}");
        } else {
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap()["status"],
                "completed"
            );
        }
    }
    let captured = calls.lock().unwrap();
    assert_eq!(captured.len(), 4);
    assert_eq!(captured[0]["body"]["prompt_cache_key"], "limited");
    let replacement = &captured[1]["body"]["prompt_cache_key"];
    assert_ne!(replacement, "limited");
    assert!(
        replacement
            .as_str()
            .is_some_and(|key| !key.is_empty() && key.len() <= 64)
    );
    for call in captured.iter().skip(1) {
        assert_eq!(&call["body"]["prompt_cache_key"], replacement);
        for field in ["input", "tools", "reasoning", "store", "model"] {
            assert_eq!(call["body"][field], captured[0]["body"][field]);
        }
        assert_eq!(call["session"], "pi-session");
    }
    let stored = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/session-deployment-affinity.json"),
    );
    assert_eq!(
        stored["session=pi-session model=Probe"]["deployment_id"],
        "a1b2c3d4"
    );
    task.abort();
}

#[tokio::test]
async fn responses_turn_limit_retries_once_and_leaves_stateful_requests_unchanged() {
    for stateful in [false, true] {
        let (server, calls, task) = turn_limit_fixture(true).await;
        let mut body = json!({"model":"Probe","prompt_cache_key":"limited","input":[{"role":"user","content":"hi"}]});
        if stateful {
            body["previous_response_id"] = "resp_previous".into();
        }
        let reply = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("session-id", "pi-session")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 400);
        let error = reply.text().await.unwrap();
        assert!(error.contains("100 turns"), "{error}");
        assert_eq!(calls.lock().unwrap().len(), if stateful { 1 } else { 2 });
        task.abort();
    }
}
