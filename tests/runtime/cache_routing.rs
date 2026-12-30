use super::*;
use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{StatusCode, Uri},
    response::Response,
};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MODEL: &str = "CacheProbe";
const PRIMARY: &str = "a1b2c3d4";
const PEER: &str = "b1b2c3d4";
const HEAVY_BYTES: usize = 8192;

#[derive(Clone, Copy)]
enum Protocol {
    Messages,
    Responses,
}

#[derive(Clone, Copy, Debug)]
enum DelayAt {
    Headers,
    Content,
}

#[derive(Clone, Debug)]
struct Call {
    deployment: String,
    stream: bool,
    tools_bytes: usize,
}

#[derive(Clone)]
struct Upstream {
    protocol: Protocol,
    delay: DelayAt,
    calls: Arc<Mutex<Vec<Call>>>,
}

struct Fixture {
    server: Server,
    state: Upstream,
    upstream: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.upstream.abort();
    }
}

fn reply(protocol: Protocol, deployment: &str) -> Value {
    match protocol {
        Protocol::Messages => json!({
            "id":deployment, "type":"message", "role":"assistant", "model":MODEL,
            "content":[{"type":"text","text":deployment}], "stop_reason":"end_turn",
            "stop_sequence":null, "usage":{"input_tokens":1,"output_tokens":1}
        }),
        Protocol::Responses => json!({
            "id":format!("resp_{deployment}"), "object":"response", "status":"completed",
            "model":MODEL, "output":[{"id":format!("msg_{deployment}"), "type":"message",
                "role":"assistant", "status":"completed",
                "content":[{"type":"output_text","text":deployment,"annotations":[]}]}],
            "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}
        }),
    }
}

fn stream_events(protocol: Protocol, deployment: &str) -> (Vec<Value>, Vec<Value>) {
    match protocol {
        Protocol::Messages => (
            vec![
                json!({"type":"message_start","message":{"id":deployment,"type":"message",
                    "role":"assistant","model":MODEL,"content":[],"stop_reason":null,
                    "stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
                json!({"type":"ping"}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":""}}),
            ],
            vec![
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":deployment}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":1}}),
                json!({"type":"message_stop"}),
            ],
        ),
        Protocol::Responses => (
            vec![json!({"type":"response.created","response":{
                "id":format!("resp_{deployment}"),"object":"response","status":"in_progress","output":[]
            }})],
            vec![
                json!({"type":"response.output_text.delta","response_id":format!("resp_{deployment}"),
                    "item_id":format!("msg_{deployment}"),"output_index":0,"content_index":0,"delta":deployment}),
                json!({"type":"response.completed","response":reply(protocol, deployment)}),
            ],
        ),
    }
}

async fn upstream(State(state): State<Upstream>, uri: Uri, Json(body): Json<Value>) -> Response {
    let deployment = uri.path().split('/').nth(1).unwrap().to_owned();
    let stream = body["stream"] == true;
    state.calls.lock().unwrap().push(Call {
        deployment: deployment.clone(),
        stream,
        tools_bytes: serde_json::to_vec(&body["tools"]).unwrap().len(),
    });
    // Six times the hedge delay, but well below every start/request deadline.
    let wait = Duration::from_millis(600);
    if deployment == "primary" && matches!(state.delay, DelayAt::Headers) {
        tokio::time::sleep(wait).await;
    }
    let content_wait = if deployment == "primary" && matches!(state.delay, DelayAt::Content) {
        wait
    } else {
        Duration::ZERO
    };
    let bytes = async_stream::stream! {
        if stream {
            let (opening, terminal) = stream_events(state.protocol, &deployment);
            for event in opening {
                yield Ok::<_, std::convert::Infallible>(format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()));
            }
            tokio::time::sleep(content_wait).await;
            for event in terminal {
                yield Ok(format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()));
            }
        } else {
            yield Ok(" ".to_owned());
            tokio::time::sleep(content_wait).await;
            yield Ok(reply(state.protocol, &deployment).to_string());
        }
    };
    Response::builder()
        .header(
            "content-type",
            if stream {
                "text/event-stream"
            } else {
                "application/json"
            },
        )
        .body(Body::from_stream(bytes))
        .unwrap()
}

impl Fixture {
    async fn new(protocol: Protocol, delay: DelayAt, cache_aware: bool, auto_stream: bool) -> Self {
        let state = Upstream {
            protocol,
            delay,
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().fallback(upstream).with_state(state.clone());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (model, surface) = match protocol {
            Protocol::Messages => ("anthropic/claude-opus-5-6", "anthropic"),
            Protocol::Responses => ("openai/actual", "openai/responses"),
        };
        let routes: Vec<_> = [("primary", PRIMARY), ("peer", PEER)].into_iter().enumerate()
            .map(|(order, (deployment, id))| json!({
                "model_name":MODEL,
                "litellm_params":{"model":model,"api_key":format!("fixture-{deployment}"),
                    "api_base":format!("http://{address}/{deployment}"),"order":order},
                "model_info":{"id":id,"upstream_url_surface":surface,"upstream_protocol_mode":"fixed"}
            })).collect();
        let dir = tempfile::tempdir().unwrap();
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
                concat!(
                    "YOUNG_ROUTER_CACHE_AWARE_ROUTING={}\n",
                    "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING={}\n",
                    "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
                    "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.1\n",
                    "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES={}\n",
                    "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=3\n",
                    "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS=3\n",
                    "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=3\n",
                    "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=5\n",
                    "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
                    "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=20\n",
                    "YOUNG_ROUTER_HEAD_HEDGE_ABANDONED_FAILURES=20\n",
                    "YOUNG_ROUTER_SAME_DEPLOYMENT_RETRIES=0\n",
                    "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0\n",
                    "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY=0\n",
                ),
                u8::from(cache_aware),
                u8::from(auto_stream),
                HEAVY_BYTES
            ),
        )
        .unwrap();
        Self {
            server: Server::launch(dir),
            state,
            upstream,
        }
    }

    async fn check(&self, body: Value, hedge: bool, upstream_stream: bool, case: &str) {
        let known: HashSet<_> = super::logs::request_records(&self.server)
            .into_iter()
            .filter_map(|row| row["request_id"].as_str().map(str::to_owned))
            .collect();
        self.state.calls.lock().unwrap().clear();
        let path = match self.state.protocol {
            Protocol::Messages => "messages",
            Protocol::Responses => "responses",
        };
        let response = self
            .server
            .http
            .post(format!("{}/v1/{path}", self.server.base))
            .bearer_auth("client")
            .timeout(Duration::from_secs(8))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{case}");
        let text = response.text().await.unwrap();
        let calls = self.state.calls.lock().unwrap().clone();
        let expected = if hedge {
            vec!["primary", "peer"]
        } else {
            vec!["primary"]
        };
        assert_eq!(
            calls
                .iter()
                .map(|call| call.deployment.as_str())
                .collect::<Vec<_>>(),
            expected,
            "{case}"
        );
        assert!(
            calls.iter().all(|call| call.stream == upstream_stream),
            "{case}: {calls:?}"
        );
        let winner = if hedge { "peer" } else { "primary" };
        if body["stream"] == true {
            let events: Vec<Value> = text
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|line| serde_json::from_str(line).expect("valid synthetic SSE data"))
                .collect();
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e["type"].as_str(), Some("error" | "response.failed"))),
                "{case}"
            );
            match self.state.protocol {
                Protocol::Messages => {
                    assert_eq!(
                        events
                            .iter()
                            .filter(|e| e["type"] == "message_start")
                            .count(),
                        1,
                        "{case}"
                    );
                    assert_eq!(
                        events
                            .iter()
                            .filter(|e| e["type"] == "message_stop")
                            .count(),
                        1,
                        "{case}"
                    );
                    assert_eq!(events.last().unwrap()["type"], "message_stop", "{case}");
                    assert_eq!(
                        events
                            .iter()
                            .find(|e| e["type"] == "message_start")
                            .unwrap()["message"]["id"],
                        winner,
                        "{case}"
                    );
                    assert!(
                        events.iter().any(|e| e["type"] == "message_delta"
                            && e["delta"]["stop_reason"] == "end_turn"),
                        "{case}"
                    );
                    let visible: String = events
                        .iter()
                        .filter(|e| e["type"] == "content_block_delta")
                        .filter_map(|e| e["delta"]["text"].as_str())
                        .collect();
                    assert_eq!(visible, winner, "{case}");
                }
                Protocol::Responses => {
                    assert_eq!(
                        events
                            .iter()
                            .filter(|e| e["type"] == "response.completed")
                            .count(),
                        1,
                        "{case}"
                    );
                    let terminal = events.last().unwrap();
                    assert_eq!(terminal["type"], "response.completed", "{case}");
                    assert_eq!(terminal["response"]["status"], "completed", "{case}");
                    assert!(
                        terminal["response"]["id"]
                            .as_str()
                            .is_some_and(|id| id.starts_with("resp_")),
                        "{case}"
                    );
                    assert_eq!(
                        terminal["response"]["output"][0]["content"][0]["text"], winner,
                        "{case}"
                    );
                    let visible: String = events
                        .iter()
                        .filter(|e| e["type"] == "response.output_text.delta")
                        .filter_map(|e| e["delta"].as_str())
                        .collect();
                    assert_eq!(visible, winner, "{case}");
                }
            }
        } else {
            let message: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(message["id"], winner, "{case}");
            assert_eq!(message["content"][0]["text"], winner, "{case}");
            assert_eq!(message["stop_reason"], "end_turn", "{case}");
        }
        // Body EOF alone is insufficient: every contacted deployment must close its attempt.
        let deadline = Instant::now() + Duration::from_secs(2);
        let terminals = loop {
            let rows: Vec<_> = super::logs::request_records(&self.server)
                .into_iter()
                .filter(|row| {
                    row["request_id"]
                        .as_str()
                        .is_some_and(|id| !known.contains(id))
                })
                .collect();
            let terminals: Vec<_> = rows
                .iter()
                .filter(|row| {
                    matches!(
                        row["status"].as_str(),
                        Some("success" | "failure" | "aborted")
                    )
                })
                .map(|row| {
                    (
                        row["deployment_id"].as_str().unwrap().to_owned(),
                        row["status"].as_str().unwrap().to_owned(),
                    )
                })
                .collect();
            if terminals.len() == expected.len()
                && rows
                    .iter()
                    .filter(|row| row["status"] == "pending")
                    .all(|pending| {
                        rows.iter().any(|row| {
                            row["request_id"] == pending["request_id"]
                                && row["deployment_id"] == pending["deployment_id"]
                                && row["status"] != "pending"
                        })
                    })
            {
                break terminals;
            }
            assert!(
                Instant::now() < deadline,
                "{case}: terminal attempts {terminals:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let mut terminals = terminals;
        terminals.sort();
        let expected = if hedge {
            vec![
                (PRIMARY.to_owned(), "aborted".to_owned()),
                (PEER.to_owned(), "success".to_owned()),
            ]
        } else {
            vec![(PRIMARY.to_owned(), "success".to_owned())]
        };
        assert_eq!(terminals, expected, "{case}: calls={calls:?}; body={text}");
    }
}

fn short_messages() -> Value {
    json!({"model":MODEL,"max_tokens":32,"stream":true,"messages":[{"role":"user","content":"hi"}]})
}

fn long_history(stream: bool) -> Value {
    json!({"model":MODEL,"max_tokens":32,"stream":stream,"messages":[
        {"role":"user","content":"history ".repeat(2048)},
        {"role":"assistant","content":"acknowledged"},
        {"role":"user","content":"continue"}
    ]})
}

#[tokio::test]
async fn native_messages_streaming_cache_markers_and_history_do_not_race() {
    for cache_aware in [false, true] {
        for delay in [DelayAt::Headers, DelayAt::Content] {
            let fixture = Fixture::new(Protocol::Messages, delay, cache_aware, false).await;
            let mut cached = short_messages();
            cached["messages"][0]["content"] =
                json!([{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]);
            for (label, body) in [
                ("short real marker", cached),
                ("long history without marker", long_history(true)),
            ] {
                fixture
                    .check(
                        body,
                        !cache_aware,
                        true,
                        &format!("{label}; cache={cache_aware}; delay={delay:?}"),
                    )
                    .await;
            }
        }
    }
}

#[tokio::test]
async fn native_messages_short_streaming_controls_remain_hedgeable() {
    for cache_aware in [false, true] {
        for delay in [DelayAt::Headers, DelayAt::Content] {
            let fixture = Fixture::new(Protocol::Messages, delay, cache_aware, false).await;
            let mut business_property = short_messages();
            business_property["tools"] = json!([{"name":"lookup","input_schema":{"type":"object",
                "properties":{"cache_control":{"type":"string"}}}}]);
            let mut null_marker = short_messages();
            null_marker["messages"][0]["content"] =
                json!([{"type":"text","text":"hi","cache_control":null}]);
            for (label, body) in [
                ("plain short", short_messages()),
                ("business schema property", business_property),
                ("null marker", null_marker),
            ] {
                fixture
                    .check(
                        body,
                        true,
                        true,
                        &format!("{label}; cache={cache_aware}; delay={delay:?}"),
                    )
                    .await;
            }
        }
    }
}

#[tokio::test]
async fn native_messages_long_json_respects_cache_protection_with_and_without_auto_stream() {
    for cache_aware in [false, true] {
        for auto_stream in [false, true] {
            for delay in [DelayAt::Headers, DelayAt::Content] {
                let fixture =
                    Fixture::new(Protocol::Messages, delay, cache_aware, auto_stream).await;
                fixture.check(long_history(false), !cache_aware, auto_stream,
                    &format!("long JSON; cache={cache_aware}; auto_stream={auto_stream}; delay={delay:?}")).await;
            }
        }
    }
}

async fn check_responses_tool_weight(delay: DelayAt) {
    let body = json!({"model":MODEL,"stream":true,"input":"hi","tools":[{
        "type":"function","name":"lookup","description":"fixture documentation ".repeat(1024),
        "parameters":{"type":"object","properties":{"query":{"type":"string"}}}
    }]});
    assert!(serde_json::to_vec(&body["input"]).unwrap().len() < 64);
    assert!(serde_json::to_vec(&body["tools"]).unwrap().len() > HEAVY_BYTES);
    for cache_aware in [true, false] {
        let fixture = Fixture::new(Protocol::Responses, delay, cache_aware, false).await;
        for keepalive in [false, true] {
            let mut request = body.clone();
            if keepalive {
                request["litellm_metadata"] = json!({"stream_keepalive_interval_seconds":0.02});
            }
            fixture
                .check(
                    request,
                    !cache_aware,
                    true,
                    &format!("tiny input, large tools; cache={cache_aware}; delay={delay:?}; keepalive={keepalive}"),
                )
                .await;
            assert!(
                fixture
                    .state
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|call| call.tools_bytes > HEAVY_BYTES)
            );
        }
    }
}

#[tokio::test]
async fn responses_tool_schema_weight_protects_delayed_headers() {
    check_responses_tool_weight(DelayAt::Headers).await;
}

#[tokio::test]
async fn responses_tool_schema_weight_protects_delayed_content() {
    check_responses_tool_weight(DelayAt::Content).await;
}
