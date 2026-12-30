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
    fixture_order_config(
        enabled,
        Some(first_order as f64),
        Some(second_order as f64),
        |_| {},
    )
    .await
}

async fn fixture_order_config(
    enabled: bool,
    first_order: Option<f64>,
    second_order: Option<f64>,
    configure: impl FnOnce(&mut Value),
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
    let routes: Vec<_> = [("a", "a1b2c3d4", first_order), ("b", "b1b2c3d4", second_order)]
        .into_iter()
        .map(|(route, id, order)| {
            let mut entry = json!({
                "model_name":"Probe",
                "litellm_params":{"model":"openai/actual", "api_key":format!("key-{route}"),
                    "api_base":format!("http://{addr}/{route}/v1")},
                "model_info":{"id":id,"upstream_url_surface":"openai/chat","upstream_protocol_mode":"fixed"}
            });
            if let Some(order) = order {
                entry["litellm_params"]["order"] = json!(order);
            }
            entry
        })
        .collect();
    let mut config = json!({"general_settings":{"master_key":"client"},"model_list":routes});
    configure(&mut config);
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config.to_string()).unwrap();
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
async fn missing_order_affinity_uses_dispatch_default_not_retry_default() {
    warm_route_respects_actual_order(None, Some(0.5), 1., 0.5, |_| {}).await;
}

#[tokio::test]
async fn conflicting_order_affinity_uses_model_info_without_overriding_retry_constraints() {
    warm_route_respects_actual_order(Some(2.), Some(0.), 2., 0., |config| {
        config["model_list"][0]["model_info"]["order"] = json!(0);
        config["model_list"][1]["model_info"]["order"] = json!(1);
    })
    .await;
}

async fn warm_route_respects_actual_order(
    first_order: Option<f64>,
    second_order: Option<f64>,
    first_retry_order: f64,
    second_retry_order: f64,
    configure: impl FnOnce(&mut Value),
) {
    let (server, calls, task) =
        fixture_order_config(true, first_order, second_order, configure).await;
    let body = json!({"model":"Probe","messages":[{"role":"user","content":"hi"}]});
    let mut targeted = body.clone();
    targeted["_target_order"] = json!(second_retry_order);
    assert_eq!(
        ask_body(&server, Some("order-session"), targeted.clone()).await["choices"][0]["message"]["content"],
        "b"
    );
    assert_eq!(
        ask_body(&server, Some("order-session"), body.clone()).await["choices"][0]["message"]["content"],
        "a"
    );
    let filter = last_filter_trace(&server);
    assert_eq!(
        filter["session_affinity_deployment_id"], "b1b2c3d4",
        "{filter}"
    );
    assert_eq!(filter["session_affinity_applied"], false, "{filter}");
    assert_eq!(
        deployment_ids(&filter["selected_candidates"]),
        ["a1b2c3d4", "b1b2c3d4"]
    );
    assert_eq!(filter["selected_candidates"][0]["order"], json!(0.));
    assert_eq!(
        ask_body(&server, Some("order-session"), targeted.clone()).await["choices"][0]["message"]["content"],
        "b"
    );
    targeted["_target_order"] = json!(first_retry_order);
    assert_eq!(
        ask_body(&server, Some("order-session"), targeted.clone()).await["choices"][0]["message"]["content"],
        "a"
    );
    let mut excluded = body.clone();
    excluded["_excluded_deployment_ids"] = json!(["a1b2c3d4"]);
    assert_eq!(
        ask_body(&server, Some("order-session"), excluded).await["choices"][0]["message"]["content"],
        "b"
    );
    let mut verified = body;
    verified["_young_router_verified_fallback_deployment_ids"] = json!(["a1b2c3d4"]);
    assert_eq!(
        ask_body(&server, Some("order-session"), verified).await["choices"][0]["message"]["content"],
        "a"
    );
    targeted["_excluded_deployment_ids"] = json!(["a1b2c3d4"]);
    let denied = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .header("session_id", "order-session")
        .json(&targeted)
        .send()
        .await
        .unwrap();
    assert!(!denied.status().is_success());
    let _ = denied.bytes().await.unwrap();
    let filter = last_filter_trace(&server);
    assert!(
        deployment_ids(&filter["after_constraints"]).is_empty(),
        "{filter}"
    );
    assert_eq!(*calls.lock().unwrap(), ["b", "a", "b", "a", "b", "a"]);
    task.abort();
}

fn last_filter_trace(server: &Server) -> Value {
    super::responses_request::route_trace_records(server)
        .into_iter()
        .rev()
        .find(|record| record["event"] == "filter_deployments")
        .expect("request records candidate filtering")
}

fn deployment_ids(deployments: &Value) -> Vec<&str> {
    deployments
        .as_array()
        .unwrap()
        .iter()
        .map(|deployment| deployment["id"].as_str().unwrap())
        .collect()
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
    // A warm route must leave eligible peers available for this same request.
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
    assert_eq!(peer.status(), StatusCode::OK);
    assert_eq!(
        peer.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "b"
    );
    assert_eq!(*calls.lock().unwrap(), vec!["a", "a", "b"]);
    let stored = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/session-deployment-affinity.json"),
    );
    assert_eq!(
        stored["session=stable-session model=Probe"]["deployment_id"],
        "b1b2c3d4"
    );
    let records = super::logs::request_records(&server);
    assert!(
        records
            .iter()
            .any(|record| record["deployment_id"] == "a1b2c3d4"
                && record["status"] == "failure"
                && record["error"]["status_code"] == 503),
        "{records:?}"
    );
    task.abort();
}

#[tokio::test]
async fn xhigh_repair_failover_uses_the_peer_upstream_model() {
    xhigh_repair_owner_fallback("openai/chat", false).await;
}

#[tokio::test]
async fn xhigh_repair_failover_uses_the_peer_wire() {
    xhigh_repair_owner_fallback("openai/responses", false).await;
}

#[tokio::test]
async fn xhigh_repair_does_not_leak_into_same_deployment_protocol_fallback() {
    xhigh_repair_owner_fallback("openai/chat", true).await;
}

#[tokio::test]
async fn retry_state_xhigh_protocol_fallback_has_its_own_high_retry() {
    retry_state_xhigh_wire_fallback("protocol", false, false).await;
}

#[tokio::test]
async fn retry_state_xhigh_protocol_fallback_streams_its_high_retry() {
    retry_state_xhigh_wire_fallback("protocol", true, false).await;
}

#[tokio::test]
async fn retry_state_xhigh_chat_refuses_high_only_once() {
    retry_state_xhigh_wire_fallback("protocol", false, true).await;
}

#[tokio::test]
async fn retry_state_xhigh_schema_bridge_has_its_own_high_retry() {
    retry_state_xhigh_wire_fallback("schema", false, false).await;
}

#[tokio::test]
async fn retry_state_xhigh_web_search_bridge_has_its_own_high_retry() {
    retry_state_xhigh_wire_fallback("web_search", false, false).await;
}

async fn retry_state_xhigh_wire_fallback(
    trigger: &'static str,
    stream: bool,
    repeat_refusal: bool,
) {
    let calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            capture.lock().unwrap().push((path.clone(), body.clone()));
            let responses = path.ends_with("/responses");
            let effort = if responses {
                &body["reasoning"]["effort"]
            } else {
                &body["reasoning_effort"]
            };
            if path.starts_with("/a/") && (effort == "xhigh" || (!responses && repeat_refusal)) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":
                    "level xhigh not supported, valid levels: low, medium, high"}})),
                )
                    .into_response();
            }
            if path.starts_with("/a/") && responses {
                let (status, message) = match trigger {
                    "schema" => (
                        StatusCode::BAD_REQUEST,
                        "Invalid Responses API request: expected string, received array",
                    ),
                    "web_search" => (
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error: unknown tool web_search",
                    ),
                    _ => (StatusCode::NOT_FOUND, "Not Found"),
                };
                return (status, Json(json!({"error":{"message":message}}))).into_response();
            }
            super::reasoning_signature::retry_state_reply(
                responses,
                body["stream"] == true,
                if path.starts_with("/a/") {
                    "same deployment winner"
                } else {
                    "peer winner"
                },
            )
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = super::reasoning_signature::retry_state_server(
        json!({
        "general_settings":{"master_key":"client"}, "model_list":[
            {"model_name":"RetryState", "litellm_params":{"model":"openai/actual-a", "api_key":"synthetic-a",
                "api_base":format!("http://{addr}/a/v1"), "order":0},
                "model_info":{"id":"a1111111", "upstream_url_surface":if trigger == "protocol" {"openai/chat"} else {"openai/responses"},
                    "upstream_protocol_mode":if trigger == "protocol" {"fallback"} else {"fixed"},
                    "supported_upstream_url_surfaces":["openai/responses","openai/chat"]}},
            {"model_name":"RetryState", "litellm_params":{"model":"openai/actual-b", "api_key":"synthetic-b",
                "api_base":format!("http://{addr}/b/v1"), "order":1},
                "model_info":{"id":"b2222222", "upstream_url_surface":"openai/responses","upstream_protocol_mode":"fixed"}}
        ]}),
        &[],
    );
    let mut body = json!({"model":"RetryState", "stream":stream, "request_id":"synthetic-xhigh-wire",
        "reasoning":{"effort":"xhigh"}, "input":[
            {"role":"user","content":"synthetic start"},
            {"type":"function_call","call_id":"call_synthetic","name":"first","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_synthetic","output":"synthetic result"},
            {"role":"user","content":"synthetic continue"}],
        "tools":[{"type":"function","name":"first","parameters":{"type":"object","properties":{}}},
            {"type":"function","name":"second","parameters":{"type":"object","properties":{}}}]
    });
    if trigger == "web_search" {
        body["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"web_search"}));
    }
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    let observed = calls.lock().unwrap().clone();
    let expected_paths = vec![
        "/a/v1/responses",
        "/a/v1/responses",
        "/a/v1/chat/completions",
        "/a/v1/chat/completions",
    ];

    assert_eq!(
        observed
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        expected_paths,
        "each new wire is eligible for one compatibility retry, even on the same deployment"
    );
    for (index, (path, sent)) in observed.iter().enumerate() {
        let responses = path.ends_with("/responses");
        assert_eq!(
            sent["model"],
            if index == 4 { "actual-b" } else { "actual-a" }
        );
        assert_eq!(sent.get("input").is_some(), responses);
        assert_eq!(sent.get("messages").is_some(), !responses);
        assert_eq!(
            if responses {
                &sent["reasoning"]["effort"]
            } else {
                &sent["reasoning_effort"]
            },
            if index % 2 == 0 { "xhigh" } else { "high" }
        );
        let names: Vec<_> = sent["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool["type"] == "function")
            .map(|tool| {
                if responses {
                    tool["name"].as_str().unwrap()
                } else {
                    tool["function"]["name"].as_str().unwrap()
                }
            })
            .collect();
        assert_eq!(names, ["first", "second"]);
        let history = if responses {
            &sent["input"]
        } else {
            &sent["messages"]
        };
        assert_eq!(history.as_array().unwrap().len(), 4);
        assert_eq!(history[0]["role"], "user");
        assert_eq!(
            if responses {
                &history[1]["call_id"]
            } else {
                &history[1]["tool_calls"][0]["id"]
            },
            "call_synthetic"
        );
        assert_eq!(
            if responses {
                &history[2]["call_id"]
            } else {
                &history[2]["tool_call_id"]
            },
            "call_synthetic"
        );
        assert_eq!(history[3]["role"], "user");
        if !responses {
            assert!(
                sent["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|tool| tool["type"] == "function")
            );
        }
    }
    if repeat_refusal {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.json::<Value>().await.unwrap()["error"].is_object());
    } else {
        super::reasoning_signature::retry_state_assert_reply(
            response,
            stream,
            "same deployment winner",
        )
        .await;
    }
    super::reasoning_signature::retry_state_assert_attempts(
        &server,
        if repeat_refusal {
            &[("a1111111", "failure"), ("a1111111", "failure")]
        } else {
            &[("a1111111", "failure"), ("a1111111", "success")]
        },
        4,
        "a1111111",
        "chat",
    )
    .await;
    let traces = super::responses_request::route_trace_records(&server);
    let repairs: Vec<_> = traces
        .iter()
        .filter(|row| row["event"] == "xhigh_reasoning_compat_retry_start")
        .collect();
    assert_eq!(
        repairs.len(),
        2,
        "one high retry per rejecting wire, no retry loop"
    );
    assert!(
        repairs
            .iter()
            .all(|row| row["deployment_id"] == "a1111111" && row["to_effort"] == "high")
    );
    let bridge_event = match trigger {
        "schema" => "responses_chat_bridge_retry_start",
        "web_search" => "responses_chat_bridge_native_web_search_fallback_start",
        _ => "responses_chat_bridge_preemptive_start",
    };
    assert_eq!(
        traces
            .iter()
            .filter(|row| row["event"] == bridge_event)
            .count(),
        1
    );
    task.abort();
}

async fn xhigh_repair_owner_fallback(peer_surface: &str, protocol_fallback: bool) {
    let calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let captured = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let route = uri.path().split('/').nth(1).unwrap().to_owned();
        let attempt = {
            let mut calls = captured.lock().unwrap();
            calls.push((uri.path().to_owned(), body.clone()));
            calls.iter().filter(|(path, _)| path.starts_with("/a/")).count()
        };
        async move {
            let responses = uri.path().ends_with("/responses");
            let expected_model = if route == "a" { "actual-a" } else { "actual-b" };
            if body["model"] != expected_model {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"wrong deployment model"}})),
                )
                    .into_response();
            }
            if (responses && (body.get("input").is_none() || body.get("messages").is_some()))
                || (!responses && (body.get("messages").is_none() || body.get("input").is_some()))
            {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"wrong wire request shape"}})),
                )
                    .into_response();
            }
            if route == "a" && attempt == 2 {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"level xhigh not supported, valid levels: low, medium, high"}})),
                )
                    .into_response();
            }
            if route == "a" && attempt == 3 {
                return (
                    if protocol_fallback { StatusCode::NOT_FOUND } else { StatusCode::SERVICE_UNAVAILABLE },
                    Json(json!({"error":{"message":"synthetic repaired attempt unavailable"}})),
                )
                    .into_response();
            }
            if responses {
                Json(json!({
                    "id":"resp-ok", "object":"response", "status":"completed",
                    "output":[{"type":"message","role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":route}]}]
                }))
                .into_response()
            } else {
                Json(json!({
                    "id":"chat-ok",
                    "choices":[{"index":0,"message":{"role":"assistant","content":route},"finish_reason":"stop"}]
                }))
                .into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        json!({
            "general_settings":{"master_key":"client"},
            "model_list":[
                {"model_name":"Probe",
                    "litellm_params":{"model":"openai/actual-a","api_key":"key-a","api_base":format!("http://{addr}/a/v1"),"order":0},
                    "model_info":{"id":"a1b2c3d4","upstream_url_surface":"openai/chat",
                        "upstream_protocol_mode":if protocol_fallback { "fallback" } else { "fixed" }}},
                {"model_name":"Probe",
                    "litellm_params":{"model":"openai/actual-b","api_key":"key-b","api_base":format!("http://{addr}/b/v1"),"order":1},
                    "model_info":{"id":"b1b2c3d4","upstream_url_surface":peer_surface,"upstream_protocol_mode":"fixed"}}
            ]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY=1\n",
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
            "YOUNG_ROUTER_SAME_DEPLOYMENT_RETRIES=0\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let post = |body: Value| {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("session_id", "repair-owner")
            .json(&body)
            .send()
    };
    let warm = post(json!({"model":"Probe","input":"hi"})).await.unwrap();
    assert_eq!(warm.status(), StatusCode::OK);
    assert_eq!(
        warm.json::<Value>().await.unwrap()["output"][0]["content"][0]["text"],
        "a"
    );
    let affinity_file = server
        .dir
        .path()
        .join(".litellm-runtime/session-deployment-affinity.json");
    let affinity_key = "session=repair-owner model=Probe";
    assert_eq!(
        runtime_document(&affinity_file)[affinity_key]["deployment_id"],
        "a1b2c3d4"
    );

    let response = post(json!({"model":"Probe","input":"hi","reasoning":{"effort":"xhigh"}}))
        .await
        .unwrap();
    let status = response.status();
    let reply: Value = response.json().await.unwrap();
    let calls = calls.lock().unwrap().clone();
    let first_path = if protocol_fallback {
        "/a/v1/responses"
    } else {
        "/a/v1/chat/completions"
    };
    let last_path = if protocol_fallback {
        "/a/v1/chat/completions"
    } else if peer_surface == "openai/responses" {
        "/b/v1/responses"
    } else {
        "/b/v1/chat/completions"
    };
    assert_eq!(
        calls
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [first_path, first_path, first_path, last_path]
    );
    for (_, body) in &calls[..3] {
        assert_eq!(body["model"], "actual-a");
    }
    let first_effort = if protocol_fallback {
        &calls[1].1["reasoning"]["effort"]
    } else {
        &calls[1].1["reasoning_effort"]
    };
    let repaired_effort = if protocol_fallback {
        &calls[2].1["reasoning"]["effort"]
    } else {
        &calls[2].1["reasoning_effort"]
    };
    assert_eq!(first_effort, "xhigh");
    assert_eq!(
        repaired_effort, "high",
        "the compatibility retry must stay on A"
    );
    let last = &calls[3].1;
    assert_eq!(
        last["model"],
        if protocol_fallback {
            "actual-a"
        } else {
            "actual-b"
        },
        "fallback must translate the selected deployment's model"
    );
    if last_path.ends_with("/responses") {
        assert!(
            last.get("input").is_some(),
            "Responses fallback must have input"
        );
        assert!(
            last.get("messages").is_none(),
            "Chat shape must not leak into Responses"
        );
        assert_eq!(last["reasoning"]["effort"], "xhigh");
    } else {
        assert!(
            last.get("messages").is_some(),
            "Chat fallback must have messages"
        );
        assert!(
            last.get("input").is_none(),
            "Responses shape must not leak into Chat"
        );
        assert_eq!(last["reasoning_effort"], "xhigh");
    }
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["status"], "completed", "{reply}");
    assert_eq!(
        reply["output"][0]["content"][0]["text"],
        if protocol_fallback { "a" } else { "b" }
    );
    let filter = last_filter_trace(&server);
    assert_eq!(filter["session_affinity_deployment_id"], "a1b2c3d4");
    assert_eq!(
        deployment_ids(&filter["selected_candidates"]),
        ["a1b2c3d4", "b1b2c3d4"]
    );
    assert_eq!(
        runtime_document(&affinity_file)[affinity_key]["deployment_id"],
        if protocol_fallback {
            "a1b2c3d4"
        } else {
            "b1b2c3d4"
        }
    );
    let traces = super::responses_request::route_trace_records(&server);
    assert_eq!(
        traces
            .iter()
            .filter(
                |record| record["event"] == "xhigh_reasoning_compat_retry_start"
                    && record["deployment_id"] == "a1b2c3d4"
                    && record["to_effort"] == "high"
            )
            .count(),
        1
    );
    if !protocol_fallback {
        assert_eq!(
            traces
                .iter()
                .filter(|record| record["event"] == "deployment_failover_marked"
                    && record["deployment_id"] == "a1b2c3d4"
                    && record["exception"]["status_code"] == 503)
                .count(),
            1
        );
    }
    task.abort();
}

#[tokio::test]
async fn messages_affinity_returns_to_lower_order_after_cooldown() {
    messages_affinity_lifecycle(1).await;
}

#[tokio::test]
async fn messages_affinity_keeps_same_order_peer_warm_after_cooldown() {
    messages_affinity_lifecycle(0).await;
}

async fn messages_affinity_lifecycle(second_order: usize) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let failing = Arc::new(AtomicBool::new(false));
    let captured = calls.clone();
    let fail = failing.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri| {
        let calls = captured.clone();
        let failing = fail.clone();
        async move {
            let route = uri.path().split('/').nth(1).unwrap().to_owned();
            calls.lock().unwrap().push(route.clone());
            if route == "a" && failing.load(Ordering::SeqCst) {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error": {
                        "type":"overloaded_error", "message":"synthetic upstream unavailable"
                    }})),
                )
                    .into_response();
            }
            messages_reply(&route, false)
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = session_messages_server(addr, second_order, "5");
    for expected in ["a", "b", "b"] {
        if expected == "b" && calls.lock().unwrap().len() == 1 {
            failing.store(true, Ordering::SeqCst);
        }
        let reply = session_messages_request(&server, "messages-lifecycle", false, 32)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        let body: Value = reply.json().await.unwrap();
        assert_eq!(body["content"][0]["text"], expected, "{body}");
        assert_eq!(body["stop_reason"], "end_turn");
        if calls.lock().unwrap().len() == 3 {
            let filter = last_filter_trace(&server);
            assert_eq!(filter["session_affinity_applied"], true, "{filter}");
            assert_eq!(
                deployment_ids(&filter["selected_candidates"]),
                ["a1b2c3d4", "b1b2c3d4"]
            );
            let affinity = runtime_document(
                &server
                    .dir
                    .path()
                    .join(".litellm-runtime/session-deployment-affinity.json"),
            );
            assert_eq!(
                affinity["session=messages-lifecycle model=Probe"]["deployment_id"],
                "b1b2c3d4"
            );
            // A is already healthy again; only its recorded cooldown can skip it.
            failing.store(false, Ordering::SeqCst);
        }
    }
    assert_eq!(*calls.lock().unwrap(), ["a", "a", "b", "b"]);
    let cooling = last_filter_trace(&server);
    assert_eq!(
        deployment_ids(&cooling["deployment_cooldown_deployments"]),
        ["a1b2c3d4"]
    );
    assert_eq!(
        deployment_ids(&cooling["selected_candidates"]),
        ["b1b2c3d4"]
    );
    let cooldowns = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    let until = cooldowns["cooldowns"]["id:a1b2c3d4"]["cooldown_until"]
        .as_f64()
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert!(
        until > now,
        "cooldown must still be active for the preceding turn: {cooldowns}"
    );
    // Follow the persisted deadline instead of assuming a tiny sleep expires it.
    tokio::time::sleep(std::time::Duration::from_secs_f64(until - now + 0.05)).await;
    let reply = session_messages_request(&server, "messages-lifecycle", false, 32)
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let reply: Value = reply.json().await.unwrap();
    let expected = if second_order == 0 { "b" } else { "a" };
    assert_eq!(reply["content"][0]["text"], expected, "{reply}");
    let filter = last_filter_trace(&server);
    assert_eq!(filter["deployment_cooldown_filtered"], false, "{filter}");
    assert_eq!(
        filter["session_affinity_applied"],
        second_order == 0,
        "{filter}"
    );
    assert_eq!(filter["selected_candidates"].as_array().unwrap().len(), 2);
    assert_eq!(calls.lock().unwrap().last().unwrap(), expected);
    let records = super::logs::request_records(&server);
    assert!(
        records
            .iter()
            .any(|record| record["deployment_id"] == "a1b2c3d4"
                && record["status"] == "failure"
                && record["error"]["status_code"] == 503),
        "{records:?}"
    );
    task.abort();
}

fn session_messages_server(
    addr: std::net::SocketAddr,
    second_order: usize,
    cooldown: &str,
) -> Server {
    let routes: Vec<_> = [("a", "a1b2c3d4", 0), ("b", "b1b2c3d4", second_order)]
        .into_iter()
        .map(|(route, id, order)| {
            json!({
                "model_name":"Probe",
                "litellm_params":{"model":"anthropic/actual", "api_key":format!("key-{route}"),
                    "api_base":format!("http://{addr}/{route}"), "order":order},
                "model_info":{"id":id, "upstream_url_surface":"anthropic",
                    "upstream_protocol_mode":"fixed", "max_concurrency":1}
            })
        })
        .collect();
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        json!({
            "general_settings":{"master_key":"client"}, "model_list":routes
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        format!(
            concat!(
                "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY=1\n",
                "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS={}\n",
                "YOUNG_ROUTER_SAME_DEPLOYMENT_RETRIES=0\n",
                "YOUNG_ROUTER_FIRST_FRAME_TIMEOUT_SECONDS=10\n",
                "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=15\n",
                "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=20\n",
            ),
            cooldown
        ),
    )
    .unwrap();
    Server::launch(dir)
}

fn session_messages_request(
    server: &Server,
    session: &str,
    stream: bool,
    max_tokens: u64,
) -> reqwest::RequestBuilder {
    server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .header("session_id", session)
        .json(
            &json!({"model":"Probe", "max_tokens":max_tokens, "stream":stream,
            "messages":[{"role":"user", "content":"hi"}]}),
        )
}

fn messages_reply(route: &str, stream: bool) -> axum::response::Response {
    let message = json!({"id":format!("msg_{route}"), "type":"message", "role":"assistant",
        "model":"actual", "content":[{"type":"text","text":route}], "stop_reason":"end_turn",
        "usage":{"input_tokens":1, "output_tokens":1}});
    if !stream {
        return Json(message).into_response();
    }
    let start = json!({"type":"message_start", "message":{
        "id":format!("msg_{route}"), "type":"message", "role":"assistant", "model":"actual",
        "content":[], "usage":{"input_tokens":1, "output_tokens":0}}});
    let delta = json!({"type":"content_block_delta", "index":0, "delta":{"type":"text_delta","text":route}});
    ([ ("content-type", "text/event-stream") ], format!(concat!(
        "event: message_start\ndata: {}\n\n",
        "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
        "event: content_block_delta\ndata: {}\n\n",
        "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
        "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":1}}}}\n\n",
        "event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    ), start, delta)).into_response()
}

#[tokio::test]
async fn saturated_sticky_route_keeps_non_streaming_peer_and_rechecks_cooldown_after_wait() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let (release_a, _) = tokio::sync::watch::channel(false);
    let (release_b, _) = tokio::sync::watch::channel(false);
    let state = (calls.clone(), release_a.clone(), release_b.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let (calls, release_a, release_b) = state.clone();
        async move {
            let route = uri.path().split('/').nth(1).unwrap().to_owned();
            let marker = body["max_tokens"].as_u64().unwrap();
            calls.lock().unwrap().push(format!("{route}:{marker}"));
            if marker == 2 || marker == 3 {
                let mut release = if marker == 2 {
                    release_a.subscribe()
                } else {
                    release_b.subscribe()
                };
                release.wait_for(|released| *released).await.unwrap();
                if marker == 2 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "synthetic upstream unavailable",
                    )
                        .into_response();
                }
            }
            messages_reply(&route, body["stream"] == true)
        }
    });
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = session_messages_server(addr, 1, "30");
    let warm = session_messages_request(&server, "saturated-session", false, 1)
        .send()
        .await
        .unwrap();
    assert_eq!(
        warm.json::<Value>().await.unwrap()["content"][0]["text"],
        "a"
    );
    let holder_a = tokio::spawn(session_messages_request(&server, "hold-a", false, 2).send());
    wait_for_session_state("A occupies its slot", || {
        calls.lock().unwrap().contains(&"a:2".to_owned())
    })
    .await;
    let peer = session_messages_request(&server, "saturated-session", false, 4)
        .send()
        .await
        .unwrap();
    assert_eq!(peer.status(), StatusCode::OK);
    assert_eq!(
        peer.json::<Value>().await.unwrap()["content"][0]["text"],
        "b"
    );
    let holder_b = tokio::spawn(session_messages_request(&server, "hold-b", false, 3).send());
    wait_for_session_state("B occupies its slot", || {
        calls.lock().unwrap().contains(&"b:3".to_owned())
    })
    .await;
    let waiting = tokio::spawn(
        async {
            let request = session_messages_request(&server, "saturated-session", true, 5);
            async move {
                let response = request.send().await.unwrap();
                let status = response.status();
                (status, response.text().await.unwrap())
            }
        }
        .await,
    );
    let concurrency_file = server
        .dir
        .path()
        .join(".litellm-runtime/deployment-concurrency.json");
    wait_for_session_state("stream waits for both saturated deployments", || {
        let document = runtime_document(&concurrency_file);
        ["id:a1b2c3d4", "id:b1b2c3d4"].iter().all(|id| {
            document["waiters"]
                .as_object()
                .is_some_and(|waiters| waiters.values().any(|waiter| waiter["deployment"] == *id))
        })
    })
    .await;
    release_a.send(true).unwrap();
    let failed = holder_a.await.unwrap().unwrap();
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    let _ = failed.bytes().await.unwrap();
    let only_b_waiting = || {
        let document = runtime_document(&concurrency_file);
        let waiters = document["waiters"].as_object().unwrap();
        waiters.len() == 1
            && waiters
                .values()
                .all(|waiter| waiter["deployment"] == "id:b1b2c3d4")
            && document["leases"]
                .as_object()
                .unwrap()
                .values()
                .all(|lease| lease["deployment"] != "id:a1b2c3d4")
    };
    wait_for_session_state(
        "cooled A releases its waited slot and only B stays queued",
        || waiting.is_finished() || only_b_waiting(),
    )
    .await;
    assert!(
        !waiting.is_finished(),
        "waiting request must not send to cooling A"
    );
    assert!(only_b_waiting());
    assert_eq!(*calls.lock().unwrap(), ["a:1", "a:2", "b:4", "b:3"]);
    release_b.send(true).unwrap();
    let held = holder_b.await.unwrap().unwrap();
    assert_eq!(held.status(), StatusCode::OK);
    let _ = held.bytes().await.unwrap();
    let (status, stream) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{stream}");
    assert!(stream.contains("message_stop"), "{stream}");
    assert!(stream.contains("\"text\":\"b\""), "{stream}");
    assert!(!stream.contains("\"text\":\"a\""), "{stream}");
    assert_eq!(*calls.lock().unwrap(), ["a:1", "a:2", "b:4", "b:3", "b:5"]);
    upstream_task.abort();
}

async fn wait_for_session_state(description: &str, mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect(description);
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
