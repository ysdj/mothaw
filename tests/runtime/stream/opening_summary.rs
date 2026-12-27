//! Corresponds to the large Codex turn cases in test_hooks_streaming_failover.py.
use super::*;
use std::sync::Arc;
use tokio::sync::{Notify, mpsc};

struct Fixture {
    server: Server,
    calls: mpsc::UnboundedReceiver<String>,
    waiting: Arc<Notify>,
    resume: Arc<Notify>,
    closed: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct OnClose(Arc<Notify>);

impl Drop for OnClose {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

fn frame(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn preamble() -> String {
    [
        json!({"type":"response.created","response":{"id":"resp-first","status":"in_progress"}}),
        json!({"type":"response.in_progress","response":{"id":"resp-first","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_first","summary":[]}}),
        json!({"type":"response.reasoning_summary_part.added","output_index":0,"item_id":"rs_first","summary_index":0,"part":{"type":"summary_text","text":""}}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":"rs_first","summary_index":0,"delta":"checking"}),
        json!({"type":"response.reasoning_summary_text.done","output_index":0,"item_id":"rs_first","summary_index":0,"text":"checking"}),
        json!({"type":"response.reasoning_summary_part.done","output_index":0,"item_id":"rs_first","summary_index":0,"part":{"type":"summary_text","text":"checking"}}),
    ].into_iter().map(frame).collect()
}

fn answer(id: &str) -> String {
    frame(json!({"type":"response.output_text.delta","delta":"recovered"}))
        + &frame(
            json!({"type":"response.completed","response":{"id":id,"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"recovered"}]}]}}),
        )
}

impl Fixture {
    async fn new(scenario: &'static str) -> Self {
        let (tx, calls) = mpsc::unbounded_channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let waiting = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let closed = Arc::new(Notify::new());
        let signals = (waiting.clone(), resume.clone(), closed.clone());
        let router = Router::new().fallback(move |uri: Uri| {
            let tx = tx.clone();
            let (waiting, resume, closed) = signals.clone();
            async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                tx.send(route.clone()).unwrap();
                let frames = async_stream::stream! {
                    if route == "peer" {
                        yield Ok::<_, std::io::Error>(answer("resp-next"));
                        return;
                    }
                    let _on_close = OnClose(closed);
                    yield Ok(preamble());
                    let error = json!({"status_code":500,"message":"server error"});
                    match scenario {
                        "pause" => {
                            waiting.notify_one();
                            resume.notified().await;
                            yield Ok(answer("resp-first"));
                            return;
                        }
                        "cut" => {
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            yield Err(std::io::Error::other("stream interrupted"));
                            return;
                        }
                        "eof" => return,
                        "error" => {
                            yield Ok(frame(json!({"type":"error","error":error})));
                            return;
                        }
                        "answer" => yield Ok(frame(json!({"type":"response.output_text.delta","delta":"started"}))),
                        "tool" => yield Ok(frame(json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","name":"read","call_id":"call_1","id":"fc_1","arguments":""}}))),
                        "terminal" => {
                            yield Ok(frame(json!({"type":"response.failed","response":{"status":"failed","error":{"code":"upstream_relay_capacity","status_code":500,"message":"server error"}}})));
                            return;
                        }
                        "limit" => {
                            for _ in 3..128 {
                                yield Ok(frame(json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_first","output_index":0,"summary_index":1,"delta":"."})));
                            }
                        }
                        "failed" => {},
                        _ => panic!("unknown scenario {scenario}"),
                    }
                    yield Ok(frame(json!({"type":"response.failed","response":{"status":"failed","error":error}})));
                };
                ([("content-type", "text/event-stream")], Body::from_stream(frames))
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let mut config = "general_settings: {master_key: client}\nmodel_list:\n".to_owned();
        for (route, id, order) in [("primary", "a1b2c3d4", 0), ("peer", "a1b2c3d5", 1)] {
            config += &format!(
                " - model_name: Summary\n   litellm_params: {{model: openai/actual, api_base: http://{addr}/{route}, order: {order}}}\n   model_info: {{id: {id}, upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
            );
        }
        fs::write(dir.path().join("router.yaml"), config).unwrap();
        fs::write(
            dir.path().join("runtime-settings.env"),
            concat!(
                "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
                "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0\n",
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
            ),
        )
        .unwrap();
        Self {
            server: Server::launch(dir),
            calls,
            waiting,
            resume,
            closed,
            task,
        }
    }

    async fn request(&self, codex: bool, heavy: bool) -> reqwest::Response {
        let mut request = self
            .server
            .http
            .post(format!("{}/v1/responses", self.server.base))
            .bearer_auth("client");
        if codex {
            request = request.header("originator", "Codex Desktop");
        }
        request.json(&json!({
            "model":"Summary", "stream":true,
            "input":[{"role":"user","content":"Continue."}],
            "reasoning":{"summary":"detailed"},
            "litellm_metadata":{"young_router_replay_payload_bytes": if heavy { 2_097_152 } else { 100 }},
        })).send().await.unwrap().error_for_status().unwrap()
    }
}

#[tokio::test]
async fn large_codex_turn_recovers_from_failure_just_after_first_summary() {
    for scenario in ["error", "failed", "cut", "eof"] {
        let mut f = Fixture::new(scenario).await;
        let raw = f.request(true, true).await.text().await.unwrap();
        assert!(
            !raw.contains("checking") && !raw.contains("resp-first"),
            "{scenario}: {raw}"
        );
        let frames = events(&raw);
        assert_eq!(
            frames
                .iter()
                .map(|event| event["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "response.created",
                "response.in_progress",
                "response.output_text.delta",
                "response.completed"
            ],
            "{scenario}: {raw}"
        );
        assert_eq!(frames[2]["delta"], "recovered");
        assert_eq!(frames[0]["response"]["id"], frames[3]["response"]["id"]);
        assert_eq!(f.calls.try_recv().unwrap(), "primary");
        assert_eq!(f.calls.try_recv().unwrap(), "peer");
        assert!(f.calls.try_recv().is_err());
        if scenario != "eof" {
            let log = fs::read_to_string(f.server.dir.path().join("server.log")).unwrap();
            let row = log
                .lines()
                .filter_map(|line| line.split_once("litellm_route_trace "))
                .filter_map(|(_, data)| serde_json::from_str::<Value>(data).ok())
                .find(|event| event["event"] == "responses_opening_summary_discarded")
                .unwrap_or_else(|| panic!("{scenario}: {log}"));
            assert_eq!(row["buffered_chunks"], 3);
            assert!(row["elapsed_ms"].is_number());
        }
        if matches!(scenario, "error" | "failed") {
            let document = runtime_document(
                &f.server
                    .dir
                    .path()
                    .join(".litellm-runtime/deployment-cooldowns.json"),
            );
            assert_eq!(
                document["cooldowns"]["id:a1b2c3d4"]["failures"], 1,
                "{document}"
            );
        }
    }
}

#[tokio::test]
async fn large_codex_turn_releases_summary_while_next_read_is_pending() {
    for disconnect in [true, false] {
        let mut f = Fixture::new("pause").await;
        tokio::time::timeout(Duration::from_secs(5), async {
            let started = tokio::time::Instant::now();
            let mut response = f.request(true, true).await;
            f.waiting.notified().await;
            let mut bytes = Vec::new();
            while !String::from_utf8_lossy(&bytes).contains("checking") {
                bytes.extend(response.chunk().await.unwrap().unwrap());
            }
            assert!(started.elapsed() >= Duration::from_millis(450));
            if disconnect {
                drop(response);
            } else {
                f.resume.notify_one();
                bytes.extend(response.bytes().await.unwrap());
                let raw = String::from_utf8(bytes).unwrap();
                let frames = events(&raw);
                assert_eq!(
                    frames
                        .iter()
                        .filter(|event| event["delta"] == "checking")
                        .count(),
                    1,
                    "{raw}"
                );
                assert_eq!(
                    frames
                        .iter()
                        .filter(|event| event["delta"] == "recovered")
                        .count(),
                    1,
                    "{raw}"
                );
                assert_eq!(
                    frames.last().unwrap()["type"],
                    "response.completed",
                    "{raw}"
                );
            }
            f.closed.notified().await;
        })
        .await
        .expect("pending read should release the summary and honor a disconnect");
        assert_eq!(f.calls.try_recv().unwrap(), "primary");
        assert!(f.calls.try_recv().is_err());
    }
}

#[tokio::test]
async fn no_replay_after_answer_tool_frame_limit_or_outside_large_codex_turns() {
    for (scenario, codex, heavy) in [
        ("answer", true, true),
        ("tool", true, true),
        ("terminal", true, true),
        ("limit", true, true),
        ("failed", false, true),
        ("failed", true, false),
    ] {
        let mut f = Fixture::new(scenario).await;
        let raw = f.request(codex, heavy).await.text().await.unwrap();
        let frames = events(&raw);
        assert_eq!(
            frames
                .iter()
                .filter(|event| event["delta"] == "checking")
                .count(),
            1,
            "{scenario}: {raw}"
        );
        assert_eq!(
            frames.last().unwrap()["type"],
            "response.failed",
            "{scenario}: {raw}"
        );
        if scenario == "answer" {
            assert_eq!(frames[frames.len() - 2]["delta"], "started", "{raw}");
        } else if scenario == "tool" {
            assert_eq!(
                frames[frames.len() - 2]["item"]["call_id"],
                "call_1",
                "{raw}"
            );
        }
        assert_eq!(f.calls.try_recv().unwrap(), "primary");
        assert!(f.calls.try_recv().is_err());
    }
}
