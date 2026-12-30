use super::*;
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    response::{IntoResponse, Response},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

async fn fixture(settings: &str, routes: &[&str]) -> (Server, Calls, tokio::task::JoinHandle<()>) {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(move |State(calls): State<Calls>, request: Request| {
            async move {
                let uri = request.uri().clone();
                let route = uri.path().split('/').nth(1).unwrap_or_default().to_owned();
                let bytes = axum::body::to_bytes(request.into_body(), 4 * 1024 * 1024)
                    .await
                    .unwrap();
                let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                calls.lock().unwrap().push((route.clone(), body));
                if route == "unavailable" {
                    return (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        axum::Json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                        .into_response();
                }
                let frames = async_stream::stream! {
                    let chunk = |delta: Value, reason: Option<&str>| {
                        format!(
                            "data: {}\n\n",
                            json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]})
                        )
                    };
                    match route.as_str() {
                        "recovered" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"reasoning_content":"preparing the edit"}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({"content":"Recovered answer."}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({}), Some("stop")));
                            yield Ok::<_, std::io::Error>("data: [DONE]\n\n".to_owned());
                        }
                        "prose" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"content":"An ordinary answer."}), None));
                            std::future::pending::<()>().await;
                        }
                        "role_silent" | "role_silent2" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"role":"assistant"}), None));
                            std::future::pending::<()>().await;
                        }
                        "empty_burst" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"role":"assistant"}), None));
                            for _ in 0..24 {
                                yield Ok::<_, std::io::Error>(chunk(json!({"content":" "}), None));
                            }
                            std::future::pending::<()>().await;
                        }
                        "whitespace_stall" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"role":"assistant"}), None));
                            loop {
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                yield Ok::<_, std::io::Error>(chunk(json!({"content":" "}), None));
                            }
                        }
                        "slow_tool" => {
                            for _ in 0..5 {
                                tokio::time::sleep(Duration::from_millis(30)).await;
                                yield Ok::<_, std::io::Error>(chunk(json!({"reasoning_content":"working"}), None));
                            }
                            yield Ok::<_, std::io::Error>(chunk(json!({"tool_calls":[{"index":0,"id":"save_slow","type":"function","function":{"name":"save","arguments":"{}"}}]}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({}), Some("tool_calls")));
                            yield Ok::<_, std::io::Error>("data: [DONE]\n\n".to_owned());
                        }
                        "split" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"reasoning_content":"planning"}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({"content":"["}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({"content":"example](link)"}), None));
                            std::future::pending::<()>().await;
                        }
                        "follow_partial" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"reasoning_content":"Planning a file edit."}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({"content":"I will start writing now."}), None));
                            std::future::pending::<()>().await;
                        }
                        "tool_good" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"tool_calls":[{"index":0,"id":"save_1","type":"function","function":{"name":"save","arguments":"{\"text\":\"draft\"}"}}]}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({}), Some("tool_calls")));
                            yield Ok::<_, std::io::Error>("data: [DONE]\n\n".to_owned());
                        }
                        "plain_stop" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"content":"# Unsaved draft"}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({}), Some("stop")));
                            yield Ok::<_, std::io::Error>("data: [DONE]\n\n".to_owned());
                        }
                        "silent_stop" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"role":"assistant"}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({}), Some("stop")));
                            yield Ok::<_, std::io::Error>("data: [DONE]\n\n".to_owned());
                        }
                        "zero_stop" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"role":"assistant"}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({"content":"\u{200b}"}), Some("stop")));
                            yield Ok::<_, std::io::Error>("data: [DONE]\n\n".to_owned());
                        }
                        "reasoning_zero_stop" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"reasoning_content":"thinking"}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({"content":"\u{200b}"}), Some("stop")));
                            yield Ok::<_, std::io::Error>("data: [DONE]\n\n".to_owned());
                        }
                        "length_stop" => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"role":"assistant"}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({}), Some("length")));
                            yield Ok::<_, std::io::Error>("data: [DONE]\n\n".to_owned());
                        }
                        _ => {
                            yield Ok::<_, std::io::Error>(chunk(json!({"content":"fallback"}), None));
                            yield Ok::<_, std::io::Error>(chunk(json!({}), Some("stop")));
                            yield Ok::<_, std::io::Error>("data: [DONE]\n\n".to_owned());
                        }
                    }
                };
                (
                    [("content-type", "text/event-stream")],
                    Body::from_stream(frames),
                )
                    .into_response() as Response
            }
        })
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut raw = "general_settings: {master_key: client}\nmodel_list:\n".to_owned();
    for (order, route) in routes.iter().enumerate() {
        let id = ["a1b2c3d4", "b1b2c3d4", "c1b2c3d4", "d1b2c3d4"][order];
        raw += &format!(
            " - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/{route}/v1, order: {order}}}\n   model_info: {{id: {id}, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
        );
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(dir.path().join("runtime-settings.env"), settings).unwrap();
    (Server::launch(dir), calls, task)
}

fn bridge_request() -> Value {
    json!({
        "model":"Probe",
        "stream":true,
        "messages":[{"role":"user","content":"Edit the article."}],
        "tools":[{"type":"function","function":{"name":"save","parameters":{"type":"object"}}}]
    })
}

fn followup_request() -> Value {
    json!({
        "model":"Probe",
        "stream":true,
        "messages":[
            {"role":"user","content":"Save the fixture result."},
            {"role":"assistant","tool_calls":[{"id":"read_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"read_1","content":"fixture result"}
        ],
        "tools":[{"type":"function","function":{"name":"save"}}]
    })
}

async fn send(server: &Server, body: Value, headers: &[(&str, &str)]) -> reqwest::Response {
    let mut request = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&body);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.send().await.unwrap()
}

const SETTINGS: &str = concat!(
    "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
    "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=2\n",
    "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.08\n",
    "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=3\n",
    "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
);

#[tokio::test]
async fn silent_bridge_attempt_is_hedged_before_committing_a_frame() {
    let settings = concat!(
        "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
        "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.03\n",
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.5\n",
        "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=2\n",
        "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
    );
    let (server, calls, task) = fixture(settings, &["role_silent", "tool_good"]).await;
    let mut body = bridge_request();
    body["tool_choice"] = "required".into();
    let response = tokio::time::timeout(
        Duration::from_secs(1),
        send(&server, body, &[("x-young-router-client", "antigravity")]),
    )
    .await
    .expect("the silent bridge attempt must be hedged before its start timeout");
    assert_eq!(response.status(), 200);
    let raw = tokio::time::timeout(Duration::from_secs(1), response.text())
        .await
        .unwrap()
        .unwrap();
    assert!(raw.contains("save_1"), "{raw}");
    assert!(!raw.contains("\"role\":\"assistant\""), "{raw}");
    let cooldowns = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert_eq!(cooldowns["cooldowns"]["id:a1b2c3d4"]["hedge_loss"], true);
    let mut attempted_routes: Vec<_> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|(route, _)| route.clone())
        .collect();
    attempted_routes.sort_unstable();
    assert_eq!(attempted_routes, ["role_silent", "tool_good"]);
    task.abort();
}

#[tokio::test]
async fn ordinary_chat_role_only_does_not_defeat_the_hedge() {
    let settings = concat!(
        "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
        "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.03\n",
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.5\n",
        "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=2\n",
        "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
    );
    let (server, calls, task) = fixture(settings, &["role_silent", "tool_good"]).await;
    let response = tokio::time::timeout(
        Duration::from_secs(1),
        send(&server, followup_request(), &[]),
    )
    .await
    .expect("a role-only opening must not let the primary beat the hedge");
    assert_eq!(response.status(), 200);
    let raw = response.text().await.unwrap();
    assert!(raw.contains("save_1"), "{raw}");
    assert_hedge_routes(&server, &calls, ["role_silent", "tool_good"]);
    task.abort();
}

#[tokio::test]
async fn empty_chat_frame_bursts_do_not_defeat_the_hedge() {
    let settings = concat!(
        "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
        "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.03\n",
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.5\n",
        "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.1\n",
        "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
    );
    for headers in [
        vec![("x-young-router-client", "antigravity")],
        vec![("user-agent", "antigravity/2.43.0")],
        vec![],
    ] {
        let (server, calls, task) = fixture(settings, &["empty_burst", "tool_good"]).await;
        let response = send(
            &server,
            json!({"model":"Probe","stream":true,"messages":[{"role":"user","content":"Run the fixture."}]}),
            &headers,
        )
        .await;
        assert_eq!(response.status(), 200);
        let raw = tokio::time::timeout(Duration::from_secs(1), response.text())
            .await
            .unwrap()
            .unwrap();
        assert!(raw.contains("save_1"), "{headers:?}: {raw}");
        assert!(!raw.contains("\"role\":\"assistant\""), "{raw}");
        assert_eq!(raw.matches("data: [DONE]").count(), 1, "{raw}");
        assert_hedge_routes(&server, &calls, ["empty_burst", "tool_good"]);
        let cooldowns = runtime_document(
            &server
                .dir
                .path()
                .join(".litellm-runtime/deployment-cooldowns.json"),
        );
        assert_eq!(cooldowns["cooldowns"]["id:a1b2c3d4"]["hedge_loss"], true);
        task.abort();
    }
}

#[tokio::test]
async fn repeated_silent_openings_cool_only_the_losing_primary() {
    let settings = concat!(
        "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
        "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.03\n",
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.5\n",
        "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=2\n",
        "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
        "YOUNG_ROUTER_HEAD_HEDGE_ABANDONED_FAILURES=2\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
    );
    for headers in [
        vec![("x-young-router-client", "antigravity")],
        vec![("user-agent", "antigravity/2.43.0")],
        vec![],
    ] {
        let (server, calls, task) = fixture(settings, &["role_silent", "tool_good"]).await;
        for turn in 1..=3 {
            let mut body = followup_request();
            body["metadata"] = json!({"request_id":format!("silent-opening-{turn}")});
            let response = send(&server, body, &headers).await;
            assert_eq!(response.status(), 200);
            let raw = tokio::time::timeout(Duration::from_secs(1), response.text())
                .await
                .unwrap()
                .unwrap();
            assert!(raw.contains("save_1"), "{raw}");
            assert_eq!(raw.matches("data: [DONE]").count(), 1, "{raw}");
            assert!(!raw.contains("\"role\":\"assistant\""), "{raw}");
            let cooldowns = runtime_document(
                &server
                    .dir
                    .path()
                    .join(".litellm-runtime/deployment-cooldowns.json"),
            );
            let primary = &cooldowns["cooldowns"]["id:a1b2c3d4"];
            assert_eq!(primary["hedge_loss"], true, "{headers:?}, turn={turn}");
            assert_eq!(primary["failures"], turn.min(2));
            let until = primary["cooldown_until"].as_f64().unwrap();
            assert_eq!(until > 0.0, turn >= 2);
            assert!(cooldowns["cooldowns"]["id:b1b2c3d4"].is_null());
        }
        let routes: Vec<_> = calls
            .lock()
            .unwrap()
            .iter()
            .map(|(route, _)| route.clone())
            .collect();
        assert_eq!(
            routes
                .iter()
                .filter(|route| *route == "role_silent")
                .count(),
            2
        );
        assert_eq!(
            routes.iter().filter(|route| *route == "tool_good").count(),
            3
        );
        let rows = super::logs::request_records(&server);
        let cancelled: Vec<_> = rows
            .iter()
            .filter(|row| row["status"] == "aborted")
            .collect();
        assert_eq!(cancelled.len(), 2);
        assert!(
            cancelled
                .iter()
                .all(|row| row["deployment_id"] == "a1b2c3d4")
        );
        task.abort();
    }
}

fn assert_hedge_routes(server: &Server, calls: &Calls, mut routes: [&str; 2]) {
    // Concurrent connections can reach the listener in either order.
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
    let selected: Vec<String> = log
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, data)| serde_json::from_str::<Value>(data).ok())
        .filter(|event| event["event"] == "selected_deployment")
        .map(|event| event["deployment"]["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(selected, ["a1b2c3d4", "b1b2c3d4"]);
    let calls = calls.lock().unwrap();
    let mut received: Vec<_> = calls.iter().map(|(route, _)| route.as_str()).collect();
    received.sort_unstable();
    routes.sort_unstable();
    assert_eq!(received, routes);
}

#[tokio::test]
async fn antigravity_fallback_streams_before_terminal_and_stops_after_delivery() {
    let settings = concat!(
        "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=2\n",
        "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.08\n",
        "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=3\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
    );
    let (server, calls, task) = fixture(settings, &["unavailable", "prose", "tool_good"]).await;
    let response = tokio::time::timeout(
        Duration::from_secs(1),
        send(
            &server,
            json!({
                "model":"Probe",
                "stream":true,
                "messages":[{"role":"user","content":"Explain the fixture."}]
            }),
            &[("user-agent", "antigravity/2.43.0")],
        ),
    )
    .await
    .expect("the antigravity fallback must stream its first text before the terminal");
    assert_eq!(response.status(), 200);
    let raw = tokio::time::timeout(Duration::from_secs(1), response.text())
        .await
        .unwrap()
        .unwrap();
    assert!(raw.contains("An ordinary answer."), "{raw}");
    assert!(raw.contains("stream_idle_timeout"), "{raw}");
    assert!(!raw.contains("save_1"), "{raw}");
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(route, _)| route.as_str())
            .collect::<Vec<_>>(),
        ["unavailable", "prose"]
    );
    task.abort();
}

#[tokio::test]
async fn stalled_primary_keeps_the_valid_tool_call_already_in_flight() {
    let settings = concat!(
        "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
        "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.01\n",
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.15\n",
        "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.10\n",
        "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
    );
    let (server, calls, task) = fixture(settings, &["whitespace_stall", "slow_tool"]).await;
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        send(
            &server,
            followup_request(),
            &[("x-young-router-client", "antigravity")],
        ),
    )
    .await
    .expect("the in-flight hedge must win before the stalled primary start timeout");
    assert_eq!(response.status(), 200);
    let raw = tokio::time::timeout(Duration::from_secs(2), response.text())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(raw.matches("working").count(), 5, "{raw}");
    assert!(raw.contains("save_slow"), "{raw}");
    assert!(!raw.contains("upstream_stream_idle_timeout"), "{raw}");
    let cooldowns = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert_eq!(cooldowns["cooldowns"]["id:a1b2c3d4"]["hedge_loss"], true);
    assert_hedge_routes(&server, &calls, ["whitespace_stall", "slow_tool"]);
    task.abort();
}

#[tokio::test]
async fn two_stalled_bridge_attempts_terminate_with_their_own_route_ids() {
    let settings = concat!(
        "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
        "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.02\n",
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.4\n",
        "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.08\n",
        "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\n",
        "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
    );
    let (server, calls, task) = fixture(settings, &["role_silent", "role_silent2"]).await;
    let started = std::time::Instant::now();
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        send(
            &server,
            followup_request(),
            &[("x-young-router-client", "antigravity")],
        ),
    )
    .await
    .expect("both stalled attempts must terminate within their budgets");
    let status = response.status();
    let raw = response.text().await.unwrap();
    assert_eq!(status, 504, "{raw}");
    assert!(raw.contains("stream_idle_timeout"), "{raw}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    let mut attempted_routes: Vec<_> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|(route, _)| route.clone())
        .collect();
    attempted_routes.sort_unstable();
    assert_eq!(attempted_routes, ["role_silent", "role_silent2"]);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    let traces: Vec<Value> = log
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect();
    for order in [0.0, 1.0] {
        assert!(
            traces.iter().any(|row| row["order"].as_f64() == Some(order)
                && row["status"] == 504
                && row["reason"] == "stream_idle_timeout"),
            "{log}"
        );
    }
    task.abort();
}

#[tokio::test]
async fn forwarded_bridge_new_turn_streams_prose_before_any_fallback() {
    for with_tools in [true, false] {
        let (server, calls, task) = fixture(SETTINGS, &["prose", "recovered"]).await;
        let mut body = bridge_request();
        if !with_tools {
            body.as_object_mut().unwrap().remove("tools");
        }
        let mut response = send(&server, body, &[("x-young-router-client", "antigravity")]).await;
        assert_eq!(response.status(), 200);
        let mut raw = String::new();
        tokio::time::timeout(Duration::from_millis(600), async {
            while let Some(chunk) = response.chunk().await.unwrap() {
                raw.push_str(&String::from_utf8_lossy(&chunk));
                if raw.contains("An ordinary answer.") {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(raw.contains("An ordinary answer."), "{raw}");
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .map(|(route, _)| route.as_str())
                .collect::<Vec<_>>(),
            ["prose"]
        );
        drop(response);
        task.abort();
    }
}

#[tokio::test]
async fn forwarded_bridge_followup_keeps_streamed_output_after_idle_timeout() {
    let (server, calls, task) = fixture(SETTINGS, &["follow_partial", "tool_good"]).await;
    let headers = [("x-young-router-client", "antigravity")];
    let first = send(&server, followup_request(), &headers).await;
    assert_eq!(first.status(), 200);
    let body = first.text().await.unwrap();
    assert!(body.contains("Planning a file edit."), "{body}");
    assert!(body.contains("I will start writing now."), "{body}");
    assert!(body.contains("upstream_stream_idle_timeout"), "{body}");
    assert!(!body.contains("save_1"), "{body}");
    // A delivered partial turn is never replayed on its sibling route.
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(route, _)| route.as_str())
            .collect::<Vec<_>>(),
        ["follow_partial"]
    );
    task.abort();
}

#[tokio::test]
async fn antigravity_tool_turn_streams_before_upstream_terminal() {
    let settings = "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\nYOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=2\nYOUNG_ROUTER_STALL_TIMEOUT_SECONDS=2\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n";
    let (server, calls, task) = fixture(settings, &["follow_partial"]).await;
    let mut response = send(
        &server,
        followup_request(),
        &[("user-agent", "antigravity/2.43.0")],
    )
    .await;
    assert_eq!(response.status(), 200);
    let mut raw = String::new();
    tokio::time::timeout(Duration::from_millis(500), async {
        while let Some(chunk) = response.chunk().await.unwrap() {
            raw.push_str(&String::from_utf8_lossy(&chunk));
            if raw.contains("I will start writing now.") {
                break;
            }
        }
    })
    .await
    .expect("the first tool-turn output must not wait for the terminal frame");
    assert!(raw.contains("Planning a file edit."), "{raw}");
    assert!(raw.contains("I will start writing now."), "{raw}");
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(route, _)| route.as_str())
            .collect::<Vec<_>>(),
        ["follow_partial"]
    );
    drop(response);
    task.abort();
}

#[tokio::test]
async fn direct_antigravity_new_turn_streams_prose_and_split_links_before_terminal() {
    for route in ["prose", "split"] {
        let (server, _calls, task) = fixture(SETTINGS, &[route]).await;
        let response = send(
            &server,
            bridge_request(),
            &[("user-agent", "antigravity/2.43.0")],
        )
        .await;
        assert_eq!(response.status(), 200);
        let mut response = response;
        let mut raw = String::new();
        tokio::time::timeout(Duration::from_millis(600), async {
            while let Some(chunk) = response.chunk().await.unwrap() {
                raw.push_str(&String::from_utf8_lossy(&chunk));
                if (route == "prose" && raw.contains("An ordinary answer."))
                    || (route == "split"
                        && raw.contains("\"content\":\"[\"")
                        && raw.contains("example](link)"))
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            if route == "prose" {
                raw.contains("An ordinary answer.")
            } else {
                raw.contains("\"content\":\"[\"") && raw.contains("example](link)")
            },
            "{raw}"
        );
        drop(response);
        task.abort();
    }
}

#[tokio::test]
async fn direct_antigravity_tool_followup_streams_before_idle_timeout() {
    let (server, calls, task) = fixture(SETTINGS, &["follow_partial", "tool_good"]).await;
    let response = send(
        &server,
        followup_request(),
        &[("user-agent", "antigravity/2.43.0")],
    )
    .await;
    assert_eq!(response.status(), 200);
    let raw = response.text().await.unwrap();
    assert!(raw.contains("Planning a file edit."), "{raw}");
    assert!(raw.contains("I will start writing now."), "{raw}");
    assert!(raw.contains("upstream_stream_idle_timeout"), "{raw}");
    assert!(!raw.contains("save_1"), "{raw}");
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(route, _)| route.as_str())
            .collect::<Vec<_>>(),
        ["follow_partial"]
    );
    task.abort();
}

#[tokio::test]
async fn direct_antigravity_followup_without_sibling_keeps_delivered_output() {
    let (server, _calls, task) = fixture(SETTINGS, &["follow_partial"]).await;
    let response = send(
        &server,
        followup_request(),
        &[("user-agent", "antigravity/2.43.0")],
    )
    .await;
    assert_eq!(response.status(), 200);
    let raw = response.text().await.unwrap();
    assert!(raw.contains("upstream_stream_idle_timeout"), "{raw}");
    assert!(raw.contains("Planning a file edit."), "{raw}");
    assert!(raw.contains("I will start writing now."), "{raw}");
    task.abort();
}

#[tokio::test]
async fn direct_antigravity_required_tool_choice_falls_back_on_empty_stop() {
    let (server, calls, task) = fixture(SETTINGS, &["silent_stop", "tool_good"]).await;
    let mut body = bridge_request();
    body["tool_choice"] = "required".into();
    let response = send(&server, body, &[("user-agent", "antigravity/2.43.0")]).await;
    assert_eq!(response.status(), 200);
    let raw = response.text().await.unwrap();
    assert!(raw.contains("save_1"), "{raw}");
    assert!(!raw.contains("role"), "{raw}");
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(route, _)| route.as_str())
            .collect::<Vec<_>>(),
        ["silent_stop", "tool_good"]
    );
    task.abort();
}

#[tokio::test]
async fn direct_antigravity_required_tool_choice_streams_then_rejects_chat_only_stop() {
    let (server, calls, task) = fixture(SETTINGS, &["plain_stop", "tool_good"]).await;
    let mut body = bridge_request();
    body["tool_choice"] = "required".into();
    let response = send(&server, body, &[("user-agent", "antigravity/2.43.0")]).await;
    assert_eq!(response.status(), 200);
    let raw = response.text().await.unwrap();
    assert!(raw.contains("Unsaved draft"), "{raw}");
    assert!(raw.contains("required a tool call"), "{raw}");
    assert!(!raw.contains("save_1"), "{raw}");
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(route, _)| route.as_str())
            .collect::<Vec<_>>(),
        ["plain_stop"]
    );
    task.abort();
}

#[tokio::test]
async fn direct_antigravity_required_tool_choice_reports_error_after_chat_text() {
    let (server, _calls, task) = fixture(SETTINGS, &["plain_stop"]).await;
    let mut body = bridge_request();
    body["tool_choice"] = "required".into();
    let response = send(&server, body, &[("user-agent", "antigravity/2.43.0")]).await;
    assert_eq!(response.status(), 200);
    let raw = response.text().await.unwrap();
    assert!(raw.contains("required a tool call"), "{raw}");
    assert!(raw.contains("Unsaved draft"), "{raw}");
    task.abort();
}

#[tokio::test]
async fn forwarded_open_plan_continues_with_required_tool_choice() {
    let (server, calls, task) = fixture(SETTINGS, &["tool_good"]).await;
    let mut body = followup_request();
    body["messages"] = json!([
        {"role":"user","content":"Save the fixture result."},
        {"role":"assistant","tool_calls":[
            {"id":"plan","type":"function","function":{"name":"update_steps","arguments":"{\"steps\":[{\"status\":\"in_progress\",\"title\":\"Write\"}]}"}},
            {"id":"read_1","type":"function","function":{"name":"lookup","arguments":"{}"}}
        ]},
        {"role":"tool","tool_call_id":"plan","content":"{\"output\":\"OK\"}"},
        {"role":"tool","tool_call_id":"read_1","content":"fixture result"}
    ]);
    body["tools"] = json!([
        {"type":"function","function":{"name":"save"}},
        {"type":"function","function":{"name":"update_steps"}},
        {"type":"function","function":{"name":"lookup"}}
    ]);
    let response = send(&server, body, &[("x-young-router-client", "antigravity")]).await;
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("save_1"));
    let calls = calls.lock().unwrap();
    let upstream = &calls[0].1;
    assert_eq!(upstream["tool_choice"], "required");
    assert_eq!(upstream["messages"][0]["role"], "system");
    assert!(
        upstream["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("update_steps checklist")
    );
    task.abort();
}

const EMPTY_STOP_SETTINGS: &str = concat!(
    "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=0\n",
    "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=2\n",
    "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.08\n",
    "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
    "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
);

fn cooldowns_are_empty(server: &Server) -> bool {
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    let stored = runtime_document(&path);
    stored["cooldowns"]
        .as_object()
        .is_none_or(|entries| entries.is_empty())
}

#[tokio::test]
async fn bridge_and_direct_antigravity_empty_stop_falls_back_without_cooldown() {
    for headers in [
        vec![("x-young-router-client", "antigravity")],
        vec![("user-agent", "antigravity/2.43.0")],
    ] {
        let (server, calls, task) = fixture(EMPTY_STOP_SETTINGS, &["zero_stop", "recovered"]).await;
        let response = send(&server, bridge_request(), &headers).await;
        assert_eq!(response.status(), 200);
        let raw = response.text().await.unwrap();
        assert!(raw.contains("Recovered answer."), "{raw}");
        assert!(!raw.contains("upstream_stream_incomplete"), "{raw}");
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .map(|(route, _)| route.as_str())
                .collect::<Vec<_>>(),
            ["zero_stop", "recovered"]
        );
        assert!(
            cooldowns_are_empty(&server),
            "an empty completion must not cool the route"
        );
        let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
        assert!(log.contains("\"event\":\"empty_chat_completion\""), "{log}");
        assert!(log.contains("\"chunks\":2"), "{log}");
        task.abort();
    }
}

#[tokio::test]
async fn antigravity_ready_stream_rejects_zero_width_empty_stop() {
    let (server, calls, task) = fixture(EMPTY_STOP_SETTINGS, &["reasoning_zero_stop"]).await;
    let response = send(
        &server,
        bridge_request(),
        &[("x-young-router-client", "antigravity")],
    )
    .await;
    assert_eq!(response.status(), 200);
    let raw = response.text().await.unwrap();
    assert!(raw.contains("upstream_stream_incomplete"), "{raw}");
    assert!(
        raw.contains("ended this answer without adding any text"),
        "{raw}"
    );
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(route, _)| route.as_str())
            .collect::<Vec<_>>(),
        ["reasoning_zero_stop"]
    );
    assert!(cooldowns_are_empty(&server));
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("\"event\":\"empty_chat_completion\""), "{log}");
    task.abort();
}

#[tokio::test]
async fn bridge_tool_length_finish_is_not_an_empty_stop() {
    let (server, calls, task) = fixture(SETTINGS, &["length_stop"]).await;
    let response = send(
        &server,
        bridge_request(),
        &[("x-young-router-client", "antigravity")],
    )
    .await;
    assert_eq!(response.status(), 200);
    let raw = response.text().await.unwrap();
    assert!(raw.contains("\"finish_reason\":\"length\""), "{raw}");
    assert!(!raw.contains("upstream_stream_incomplete"), "{raw}");
    assert_eq!(calls.lock().unwrap().len(), 1);
    task.abort();
}
