use super::*;
use axum::{Json, Router, body::Body, http::Uri};
use std::time::Duration;

#[path = "stream/opening_summary.rs"]
mod opening_summary;

async fn fixture(
    settings: &str,
) -> (
    Server,
    tokio::sync::mpsc::UnboundedReceiver<String>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router=Router::new().fallback(move|uri:Uri, Json(body): Json<Value>|{
        let tx=tx.clone();
        async move {
            let route=uri.path().split('/').nth(1).unwrap().to_owned();
            let capability_probe = body["input"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["id"] == "young-router-compaction-capability-probe"
                })
            });
            if !capability_probe {
                tx.send(route.clone()).unwrap();
            }
            let frames=async_stream::stream! {
                let delay=Duration::from_millis(320);
                if capability_probe {
                    yield Ok::<_,std::io::Error>(r#"data: {"type":"response.completed","response":{"id":"resp_probe","status":"completed","output":[{"type":"compaction","encrypted_content":"opaque-probe"}]}}

"#.to_owned());
                    return;
                }
                if route=="stuck" {std::future::pending::<()>().await;}
                if route.starts_with("late"){tokio::time::sleep(delay).await;}
                let responses=uri.path().ends_with("/responses");
                if route == "heavy_idle" {
                    yield Ok::<_,std::io::Error>("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"heavy answer\"}}]}\n\n".to_owned());
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    yield Ok("data: [DONE]\n\n".to_owned());
                    return;
                }
                if route == "silent_stop" {
                    yield Ok::<_,std::io::Error>("data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n".to_owned());
                    yield Ok("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_owned());
                    yield Ok("data: [DONE]\n\n".to_owned());
                    return;
                }
                if route == "answer_stop" {
                    yield Ok::<_,std::io::Error>("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"}}]}\n\n".to_owned());
                    yield Ok("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_owned());
                    yield Ok("data: [DONE]\n\n".to_owned());
                    return;
                }
                if route == "reasoning_stop" {
                    yield Ok::<_,std::io::Error>("data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n".to_owned());
                    yield Ok("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_owned());
                    yield Ok("data: [DONE]\n\n".to_owned());
                    return;
                }
                if route == "refusal_stop" {
                    yield Ok::<_,std::io::Error>("data: {\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"no\"}}]}\n\n".to_owned());
                    yield Ok("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_owned());
                    yield Ok("data: [DONE]\n\n".to_owned());
                    return;
                }
                if responses {
                    if route == "terminal" {
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_terminal\",\"error\":{\"code\":\"upstream_relay_capacity\"}}}\n\n".to_owned());
                        return;
                    }
                    if route == "reasoning" {
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_reasoning\",\"status\":\"in_progress\"}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"reasoning_only\",\"type\":\"reasoning\",\"status\":\"in_progress\",\"summary\":[]}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"reasoning_only\",\"output_index\":0,\"summary_index\":0,\"delta\":\"one step\"}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"reasoning_only\",\"type\":\"reasoning\",\"status\":\"completed\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"internal reasoning only\"}]}}\n\n".to_owned());
                        return;
                    }
                    if route == "thinking" {
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_thinking\",\"status\":\"in_progress\"}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"thinking_only\",\"type\":\"reasoning\",\"status\":\"in_progress\",\"summary\":[]}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"thinking_only\",\"output_index\":0,\"summary_index\":0,\"delta\":\"visible thinking\"}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"thinking_only\",\"type\":\"reasoning\",\"status\":\"completed\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"visible thinking\"}]}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_thinking\",\"status\":\"completed\",\"output\":[{\"id\":\"thinking_only\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"visible thinking\"}]}]}}\n\n".to_owned());
                        return;
                    }
                    if route == "empty" {
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_empty\",\"status\":\"in_progress\"}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_empty\",\"status\":\"completed\",\"output\":[]}}\n\n".to_owned());
                        std::future::pending::<()>().await;
                        return;
                    }
                    if route == "completed_then_open" {
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_completed_open\",\"status\":\"in_progress\"}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.output_text.delta\",\"delta\":\"finished\"}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_completed_open\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"finished\"}]}]}}\n\n".to_owned());
                        std::future::pending::<()>().await;
                        return;
                    }
                    if route == "failed_then_open" {
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_failed_open\",\"status\":\"in_progress\"}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_failed_open\",\"status\":\"failed\",\"error\":{\"type\":\"server_error\",\"code\":\"upstream_failed\",\"message\":\"failed terminal\"}}}\n\n".to_owned());
                        std::future::pending::<()>().await;
                        return;
                    }
                    if route == "incomplete_then_open" {
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_incomplete_open\",\"status\":\"in_progress\"}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_incomplete_open\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"content_filter\"},\"error\":{\"type\":\"server_error\",\"code\":\"content_filter\",\"message\":\"incomplete terminal\"},\"output\":[{\"id\":\"msg_incomplete_open\",\"type\":\"message\",\"status\":\"incomplete\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"partial\"}]}]}}\n\n".to_owned());
                        std::future::pending::<()>().await;
                        return;
                    }
                    if route == "heartbeat" {
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_heartbeat\"}}\n\n".to_owned());
                        yield Ok(": ping\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\",\"content\":[]}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_heartbeat\",\"output\":[]}}\n\n".to_owned());
                        return;
                    }
                    if route == "answer_with_reasoning" {
                        yield Ok("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_answer\"}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_answer\",\"output_index\":0,\"summary_index\":0,\"delta\":\"private summary\"}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.reasoning_text.delta\",\"item_id\":\"rs_answer\",\"output_index\":0,\"content_index\":0,\"delta\":\"stream-only raw thought\"}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.output_text.delta\",\"delta\":\"public answer\"}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"rs_answer\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"private summary\"}]}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_answer\",\"output\":[{\"type\":\"reasoning\",\"id\":\"rs_answer\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"private summary\"}],\"content\":[{\"type\":\"reasoning_text\",\"text\":\"replay-only content\"}]},{\"type\":\"reasoning\",\"id\":\"rs_replay\",\"summary\":[],\"encrypted_content\":\"opaque\",\"content\":[{\"type\":\"reasoning_text\",\"text\":\"unrequested replay content\"}]},{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"public answer\"}]}]}}\n\n".to_owned());
                        return;
                    }
                    if route == "whitespace" {
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_whitespace\",\"status\":\"in_progress\"}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.output_text.delta\",\"delta\":\"   \"}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_whitespace\",\"status\":\"completed\",\"output\":[{\"id\":\"msg_whitespace\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"   \"}]}]}}\n\n".to_owned());
                        return;
                    }
                    if route == "dsml" {
                        let m = "\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}";
                        let raw = format!(
                            "<{m} invoke name=\"exec\">\n<{m} parameter name=\"cmd\" string=\"true\">ls /tmp</{m} parameter>\n<{m} parameter name=\"max_output_tokens\" string=\"false\">5000</{m} parameter>"
                        );
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_dsml\",\"status\":\"in_progress\",\"output\":[]}}\n\n".to_owned());
                        for piece in raw.chars().collect::<Vec<char>>().chunks(7) {
                            let piece: String = piece.iter().collect();
                            let frame = serde_json::json!({
                                "type":"response.output_text.delta",
                                "delta":piece
                            });
                            yield Ok(format!("data: {frame}\n\n"));
                        }
                        let done = serde_json::json!({
                            "type":"response.output_text.done",
                            "text":raw
                        });
                        yield Ok(format!("data: {done}\n\n"));
                        let completed = serde_json::json!({
                            "type":"response.completed",
                            "response":{
                                "id":"resp_dsml",
                                "status":"completed",
                                "output_text":raw,
                                "output":[{
                                    "id":"msg_dsml",
                                    "type":"message",
                                    "status":"completed",
                                    "role":"assistant",
                                    "content":[{"type":"output_text","text":raw}]
                                }]
                            }
                        });
                        yield Ok(format!("data: {completed}\n\n"));
                        return;
                    }
                    if route == "recovered" {
                        yield Ok::<_,std::io::Error>("data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_recovered\",\"status\":\"in_progress\"}}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.output_text.delta\",\"delta\":\"recovered\"}\n\n".to_owned());
                        yield Ok("data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_recovered\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"recovered\"}]}]}}\n\n".to_owned());
                        return;
                    }
                    yield Ok::<_,std::io::Error>("event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_r\"}}\n\n".to_owned());
                } else {
                    yield Ok("data: {\"id\":\"resp_c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n".to_owned());
                }
                if route.starts_with("idle") {
                    if responses {
                        yield Ok("data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n".to_owned());
                    }
                    loop {yield Ok(": ping\n\n".to_owned());tokio::time::sleep(Duration::from_millis(45)).await;}
                }
                if route.starts_with("late") {tokio::time::sleep(delay).await;}
                if responses {
                    if route.starts_with("late") {
                        yield Ok("data: {\"type\":\"response.output_text.delta\",\"delta\":\"answer\"}\n\n".to_owned());
                    }
                    yield Ok("data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_r\"}}\n\n".to_owned());
                } else {
                    yield Ok("data: [DO".to_owned());
                    if route=="split" {tokio::time::sleep(delay).await;}
                    yield Ok("NE]\n\n".to_owned());
                }
            };
            ([("content-type","text/event-stream")],Body::from_stream(frames))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut raw = "general_settings: {master_key: client}\nmodel_list:\n".to_string();
    for (model, route, order, wire) in [
        ("Chat", "late", 0, "chat"),
        ("Responses", "late_r", 0, "responses"),
        ("Idle", "idle", 0, "chat"),
        ("Idle", "spare", 1, "chat"),
        ("Native", "idle_r", 0, "responses"),
        ("Split", "split", 0, "chat"),
        ("Stuck", "stuck", 0, "chat"),
        ("Retry", "stuck", 0, "chat"),
        ("Retry", "spare", 1, "chat"),
        ("Terminal", "terminal", 0, "responses"),
        ("Terminal", "spare", 1, "responses"),
        ("Reasoning", "reasoning", 0, "responses"),
        ("Reasoning", "recovered", 1, "responses"),
        ("Thinking", "thinking", 0, "responses"),
        ("Thinking", "recovered", 1, "responses"),
        ("Empty", "empty", 0, "responses"),
        ("Empty", "recovered", 1, "responses"),
        ("CompletedOpen", "completed_then_open", 0, "responses"),
        ("FailedOpen", "failed_then_open", 0, "responses"),
        ("IncompleteOpen", "incomplete_then_open", 0, "responses"),
        ("Heartbeat", "heartbeat", 0, "responses"),
        ("Heartbeat", "recovered", 1, "responses"),
        (
            "AnswerWithReasoning",
            "answer_with_reasoning",
            0,
            "responses",
        ),
        ("Whitespace", "whitespace", 0, "responses"),
        ("Whitespace", "recovered", 1, "responses"),
        ("Dsml", "dsml", 0, "responses"),
        ("HeavyRetry", "stuck", 0, "chat"),
        ("HeavyRetry", "heavy_idle", 1, "chat"),
        ("EmptyChat", "silent_stop", 0, "chat"),
        ("AnswerChat", "answer_stop", 0, "chat"),
        ("ReasoningChat", "reasoning_stop", 0, "chat"),
        ("RefusalChat", "refusal_stop", 0, "chat"),
    ] {
        raw += &format!(
            " - model_name: {model}\n   litellm_params: {{model: openai/actual, api_base: http://{addr}/{route}, order: {order}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/{wire}}}\n"
        );
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(dir.path().join("runtime-settings.env"), settings).unwrap();
    (Server::launch(dir), rx, task)
}
async fn send(s: &Server, mut data: Value) -> reqwest::Response {
    let path = if data.get("input").is_some() {
        "responses"
    } else {
        "chat/completions"
    };
    data["stream"] = true.into();
    s.http
        .post(format!("{}/v1/{path}", s.base))
        .bearer_auth("client")
        .json(&data)
        .send()
        .await
        .unwrap()
}
fn events(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|s| serde_json::from_str(s).unwrap_or_else(|error| panic!("{error}: {s:?}")))
        .collect()
}

#[tokio::test]
async fn replay_and_compaction_extend_start_and_idle_only_for_relevant_fields() {
    let (s,_rx,task)=fixture("YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.12\nYOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.12\nYOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES=128\nYOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS=1\nYOUNG_ROUTER_CODEX_COMPACTION_START_TIMEOUT_SECONDS=1\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\nYOUNG_ROUTER_RECOVERY_MAX_SECONDS=0\n").await;
    for data in [
        json!({"model":"Chat","messages":[],"system":"字".repeat(50)}),
        json!({"model":"Responses","input":"short","instructions":"a".repeat(128)}),
        json!({"model":"Responses","input":[{"type":"compaction_trigger"}]}),
    ] {
        let raw = send(&s, data)
            .await
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            raw.contains("[DONE]") || raw.contains("response.completed"),
            "{raw}"
        );
        assert!(!raw.contains("keepalive"));
    }
    let short = send(
        &s,
        json!({"model":"Chat","messages":[],"metadata":{"unrelated":"a".repeat(256)}}),
    )
    .await;
    assert_eq!(short.status(), 504);
    assert_eq!(
        short.json::<Value>().await.unwrap()["error"]["code"],
        "upstream_stream_start_timeout"
    );
    task.abort();
}

#[tokio::test]
async fn text_dense_chat_replay_uses_the_character_floor_for_idle_budget() {
    let (s, _rx, task) = fixture(concat!(
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=2\n",
        "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=0\n",
        "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.12\n",
        "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS=1\n",
        "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES=1024\n",
        "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    ))
    .await;
    let dense = send(
        &s,
        json!({"model":"Chat","messages":[{"role":"tool","content":"x".repeat(600)}]}),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(dense.contains("[DONE]"), "{dense}");
    assert!(!dense.contains("upstream_stream_idle_timeout"), "{dense}");

    let ordinary = send(
        &s,
        json!({"model":"Chat","messages":[{"role":"tool","content":"x".repeat(500)}]}),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(
        ordinary.contains("upstream_stream_idle_timeout"),
        "{ordinary}"
    );
    task.abort();
}

#[tokio::test]
async fn keepalive_before_first_event_preserves_retry_and_splits_only_between_events() {
    let (s,mut rx,task)=fixture("YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.25\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0.04\nYOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0\nYOUNG_ROUTER_RECOVERY_MAX_SECONDS=0\n").await;
    for model in ["Retry", "Split"] {
        let raw = send(&s, json!({"model":model,"messages":[]}))
            .await
            .text()
            .await
            .unwrap();
        assert!(
            raw.contains(": young_router keepalive sequence=1\n\n"),
            "{raw}"
        );
        assert_eq!(raw.matches("partial").count(), 1);
        assert!(raw.ends_with("data: [DONE]\n\n"), "{raw}");
    }
    let raw = send(&s, json!({"model":"Stuck","input":"hi"}))
        .await
        .text()
        .await
        .unwrap();
    let frames = events(&raw);
    assert_eq!(frames[0]["type"], "response.created", "{raw}");
    assert_eq!(frames[1]["type"], "response.in_progress", "{raw}");
    assert_eq!(
        frames[2]["metadata"],
        json!({"phase":"keepalive","sequence":1}),
        "{raw}"
    );
    assert_eq!(
        frames.last().unwrap()["response"]["error"]["code"],
        "upstream_stream_start_timeout"
    );
    for name in ["stuck", "spare", "split", "stuck"] {
        assert_eq!(rx.try_recv().unwrap(), name);
    }
    task.abort();
}

#[tokio::test]
async fn terminal_responses_failure_is_delivered_once_without_sibling_replay() {
    let (s, mut rx, task) = fixture(
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.25\nYOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.25\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    )
    .await;
    let raw = send(&s, json!({"model":"Terminal","input":"Continue."}))
        .await
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = events(&raw);
    assert_eq!(frames.len(), 3, "{raw}");
    assert_eq!(frames[0]["type"], "response.created", "{raw}");
    assert_eq!(frames[1]["type"], "response.in_progress", "{raw}");
    assert_eq!(frames[2]["type"], "response.failed", "{raw}");
    assert_eq!(
        frames[0]["response"]["id"], frames[2]["response"]["id"],
        "{raw}"
    );
    assert_eq!(
        frames[2]["response"]["error"]["code"], "upstream_relay_capacity",
        "{raw}"
    );
    assert_eq!(rx.try_recv().unwrap(), "terminal");
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn empty_terminal_recovers_without_waiting_for_transport_eof() {
    let (s,mut rx,task)=fixture("YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=10\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n").await;
    let raw = tokio::time::timeout(Duration::from_secs(2), async {
        send(&s, json!({"model":"Empty","input":"Continue."}))
            .await
            .text()
            .await
            .unwrap()
    })
    .await
    .expect("the upstream remains open after response.completed");
    assert!(raw.contains("recovered"), "{raw}");
    assert!(!raw.contains("resp_empty"), "{raw}");
    assert_eq!(events(&raw).last().unwrap()["type"], "response.completed");
    assert_eq!(rx.try_recv().unwrap(), "empty");
    assert_eq!(rx.try_recv().unwrap(), "recovered");
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn completed_terminal_closes_without_waiting_for_transport_eof() {
    let (s, mut rx, task) = fixture(
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=10\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    )
    .await;
    let raw = tokio::time::timeout(Duration::from_secs(2), async {
        send(&s, json!({"model":"CompletedOpen","input":"Continue."}))
            .await
            .text()
            .await
            .unwrap()
    })
    .await
    .expect("the upstream remains open after response.completed");
    let frames = events(&raw);
    assert_eq!(
        frames.last().unwrap()["type"],
        "response.completed",
        "{raw}"
    );
    assert_eq!(rx.try_recv().unwrap(), "completed_then_open");
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn failed_and_incomplete_terminals_close_without_waiting_for_transport_eof() {
    let (s, mut rx, task) = fixture(
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=10\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    )
    .await;
    for (model, route, terminal) in [
        ("FailedOpen", "failed_then_open", "response.failed"),
        (
            "IncompleteOpen",
            "incomplete_then_open",
            "response.incomplete",
        ),
    ] {
        let raw = tokio::time::timeout(Duration::from_secs(2), async {
            send(&s, json!({"model": model, "input": "Continue."}))
                .await
                .text()
                .await
                .unwrap()
        })
        .await
        .unwrap_or_else(|_| panic!("upstream remains open after {terminal}"));
        let frames = events(&raw);
        assert_eq!(frames.last().unwrap()["type"], terminal, "{raw}");
        assert_eq!(rx.try_recv().unwrap(), route);
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}

#[tokio::test]
async fn heartbeat_and_empty_output_before_answer_fail_over() {
    let (s, mut rx, task) = fixture(
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.25
YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.25
YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0
",
    )
    .await;
    let raw = send(&s, json!({"model":"Heartbeat","input":"Continue."}))
        .await
        .text()
        .await
        .unwrap();
    assert!(raw.contains("recovered"), "{raw}");
    assert!(!raw.contains("resp_heartbeat"), "{raw}");
    assert_eq!(rx.try_recv().unwrap(), "heartbeat");
    assert_eq!(rx.try_recv().unwrap(), "recovered");
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn reasoning_only_clean_eof_fails_over_instead_of_completing() {
    // Migrated from young-router/tests/test_hooks_streaming_failover.py::
    // test_reasoning_only_clean_eof_fails_over_instead_of_completing.
    let (s, mut rx, task) = fixture(
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.25\nYOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.25\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    )
    .await;
    let raw = send(&s, json!({"model":"Reasoning","input":"Continue."}))
        .await
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = events(&raw);
    assert!(
        frames
            .iter()
            .any(|frame| frame["type"] == "response.completed"),
        "{raw}"
    );
    assert!(raw.contains("recovered"), "{raw}");
    assert!(!raw.contains("internal reasoning only"), "{raw}");
    assert!(!raw.contains("one step"), "{raw}");
    assert_eq!(rx.try_recv().unwrap(), "reasoning");
    assert_eq!(rx.try_recv().unwrap(), "recovered");
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn reasoning_visibility_requires_a_public_summary_request() {
    // test_hooks_streaming_timeouts.py checks that explicit summaries win over raw deltas.
    let (s, mut rx, task) = fixture("YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n").await;
    for (mut request, visible) in [
        (json!({}), false),
        (json!({"reasoning":{"effort":"medium"}}), false),
        (json!({"reasoning":{"summary":" OFF "}}), false),
        (
            json!({"reasoning":{},"model_reasoning_summary":"auto"}),
            false,
        ),
        (json!({"model_reasoning_summary":"detailed"}), true),
        (json!({"reasoning":{"summary":"auto"}}), true),
        (json!({"reasoning":{"summary":"raw"}}), true),
    ] {
        request["model"] = "AnswerWithReasoning".into();
        request["input"] = "Continue.".into();
        let raw = send(&s, request).await.text().await.unwrap();
        assert!(raw.contains("public answer"), "{raw}");
        assert_eq!(raw.contains("private summary"), visible, "{raw}");
        assert!(!raw.contains("stream-only raw thought"), "{raw}");
        assert_eq!(raw.contains("replay-only content"), visible, "{raw}");
        // A reasoning item with an empty summary remains replayable: its
        // content is the field the next turn is read from.
        assert!(raw.contains("unrequested replay content"), "{raw}");
        let frames = events(&raw);
        let last = frames.last().unwrap();
        assert_eq!(last["type"], "response.completed");
        assert!(
            last["response"]["output"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["encrypted_content"] == "opaque")
        );
        let reasoning = last["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == "rs_replay")
            .unwrap();
        assert!(reasoning.get("content").is_some(), "{raw}");
        assert_eq!(rx.try_recv().unwrap(), "answer_with_reasoning");
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}

#[tokio::test]
async fn requested_reasoning_without_an_answer_fails_without_completing_or_replaying() {
    let (s, mut rx, task) = fixture(
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.25\nYOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.25\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    )
    .await;
    let raw = send(
        &s,
        json!({
            "model":"Thinking",
            "input":"Continue.",
            "reasoning":{"effort":"medium","summary":"auto"}
        }),
    )
    .await
    .text()
    .await
    .unwrap();
    let frames = events(&raw);
    assert!(
        frames
            .iter()
            .any(|frame| frame["type"] == "response.reasoning_summary_text.delta"),
        "{raw}"
    );
    assert!(
        !frames
            .iter()
            .any(|frame| frame["type"] == "response.completed"),
        "{raw}"
    );
    assert_eq!(frames.last().unwrap()["type"], "response.failed", "{raw}");
    assert_eq!(
        frames.last().unwrap()["response"]["error"]["code"],
        "upstream_stream_interrupted",
        "{raw}"
    );
    assert_eq!(rx.try_recv().unwrap(), "thinking");
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn empty_and_whitespace_only_completed_responses_reach_a_sibling_answer() {
    // Migrated from original tests/test_hooks_streaming_failover.py tests
    // test_empty_completed_event_is_not_treated_as_success and
    // test_whitespace_only_completed_text_fails_over_instead_of_completing.
    let (s, mut rx, task) = fixture(
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.25\nYOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.25\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    )
    .await;
    for (model, route) in [("Empty", "empty"), ("Whitespace", "whitespace")] {
        let raw = send(&s, json!({"model":model,"input":"Continue."}))
            .await
            .text()
            .await
            .unwrap();
        let frames = events(&raw);
        assert!(raw.contains("recovered"), "{model}: {raw}");
        assert!(
            frames
                .iter()
                .any(|frame| frame["type"] == "response.completed"),
            "{model}: {raw}"
        );
        assert!(!raw.contains("resp_empty"), "{model}: {raw}");
        assert!(!raw.contains("resp_whitespace"), "{model}: {raw}");
        assert!(!raw.contains("delta\":\"   "), "{model}: {raw}");
        assert_eq!(rx.try_recv().unwrap(), route);
        assert_eq!(rx.try_recv().unwrap(), "recovered");
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}

#[tokio::test]
async fn idle_timeout_ends_native_and_bridged_responses_once_without_replay() {
    let (s,mut rx,task)=fixture("YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.25\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0.03\n").await;
    for (model, route) in [("Native", "idle_r"), ("Idle", "idle")] {
        let raw = send(&s, json!({"model":model,"input":"hi"}))
            .await
            .text()
            .await
            .unwrap();
        let frames = events(&raw);
        let failed = frames.last().unwrap();
        assert_eq!(failed["type"], "response.failed", "{raw}");
        assert_eq!(
            failed["response"]["id"],
            frames
                .iter()
                .find(|v| v["type"] == "response.created")
                .expect("missing announced response")["response"]["id"],
            "{raw}"
        );
        assert_eq!(
            failed["response"]["error"]["code"],
            "upstream_stream_idle_timeout"
        );
        assert_eq!(
            frames
                .iter()
                .filter(|v| v["type"] == "response.failed")
                .count(),
            1
        );
        assert_eq!(rx.try_recv().unwrap(), route);
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}

#[tokio::test]
async fn zero_disables_raised_budget_and_stream_watchdogs() {
    let (s,_rx,task)=fixture("YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.12\nYOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES=0\nYOUNG_ROUTER_CODEX_COMPACTION_START_TIMEOUT_SECONDS=0\nYOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=0\nYOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\nYOUNG_ROUTER_RECOVERY_MAX_SECONDS=0\n").await;
    let short = send(
        &s,
        json!({"model":"Chat","messages":[{"role":"user","content":"a".repeat(1050000)}]}),
    )
    .await;
    assert_eq!(short.status(), 504);
    let raw = send(
        &s,
        json!({"model":"Responses","input":[{"type":"compaction_trigger"}]}),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(raw.contains("response.completed"), "{raw}");
    assert!(!raw.contains("keepalive"));
    task.abort();

    let (s,_rx,task)=fixture("YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0\nYOUNG_ROUTER_CODEX_COMPACTION_START_TIMEOUT_SECONDS=0\nYOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=0\nYOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\nYOUNG_ROUTER_RECOVERY_MAX_SECONDS=0\n").await;
    let raw = send(&s, json!({"model":"Chat","messages":[]}))
        .await
        .text()
        .await
        .unwrap();
    assert!(
        raw.contains("[DONE]"),
        "0 start/request timeout must disable the cap: {raw}"
    );
    let raw = send(
        &s,
        json!({"model":"Responses","input":[{"type":"compaction_trigger"}]}),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(
        raw.contains("response.completed"),
        "zero compaction/request budget must wait without the local cap: {raw}"
    );
    task.abort();
}

#[tokio::test]
async fn image_policy_refusal_advances_to_a_sibling_route() {
    use axum::{
        Router,
        http::{StatusCode, Uri},
        response::{IntoResponse, Json, Response},
    };
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: Uri| {
        let seen = seen.clone();
        async move {
            let route = uri.path().split('/').nth(1).unwrap().to_owned();
            seen.lock().unwrap().push(route.clone());
            let response: Response = if route == "policy" {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": {
                            "message": "本次请求可能违反我们的内容政策",
                            "type": "invalid_request_error",
                            "code": "content_policy_violation"
                        }
                    })),
                )
                    .into_response()
            } else {
                Json(json!({
                    "created": 1,
                    "data": [{"b64_json": "aGVsbG8="}]
                }))
                .into_response()
            };
            response
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Draw\n   litellm_params: {{model: openai/gpt-image-2, api_base: http://{addr}/policy/v1, api_key: first, order: 0}}\n - model_name: Draw\n   litellm_params: {{model: openai/gpt-image-2, api_base: http://{addr}/healthy/v1, api_key: second, order: 1}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/images/generations", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Draw","prompt":"a cat"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["data"][0]["b64_json"],
        "aGVsbG8="
    );
    assert_eq!(*calls.lock().unwrap(), vec!["policy", "healthy"]);
    task.abort();
}

#[tokio::test]
async fn silent_image_bridge_uses_first_event_budget_and_reaches_sibling() {
    use axum::{
        Router,
        http::{StatusCode, Uri},
        response::{IntoResponse, Json, Response},
    };
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: Uri| {
        let seen = seen.clone();
        async move {
            let route = uri.path().split('/').nth(1).unwrap().to_owned();
            let operation = if uri.path().ends_with("/chat/completions") {
                "chat"
            } else if uri.path().ends_with("/images/generations") {
                "images"
            } else {
                "other"
            };
            seen.lock().unwrap().push(format!("{route}/{operation}"));
            if route == "silent" && operation == "images" {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({
                        "error": {
                            "message": "Images API is not supported for this platform",
                            "type": "not_found_error"
                        }
                    })),
                )
                    .into_response();
            }
            if route == "silent" && operation == "chat" {
                return std::future::pending::<Response>().await;
            }
            Json(json!({
                "created": 1,
                "data": [{"b64_json": "aGVsbG8="}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Draw\n   litellm_params: {{model: openai/nano-banana-3, api_base: http://{addr}/silent/v1, api_key: first, order: 0}}\n - model_name: Draw\n   litellm_params: {{model: openai/nano-banana-3, api_base: http://{addr}/healthy/v1, api_key: second, order: 1}}\n"
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.15\nYOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=10\nYOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let started = std::time::Instant::now();
    let response = server
        .http
        .post(format!("{}/v1/images/generations", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Draw","prompt":"a tiny red dot"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["data"][0]["b64_json"],
        "aGVsbG8="
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["silent/images", "silent/chat", "healthy/images"]
    );
    task.abort();
}

#[tokio::test]
async fn context_refusal_elides_old_reasoning_once_and_retries_the_same_route() {
    use axum::{
        Json, Router,
        body::Body,
        extract::State,
        http::{StatusCode, header},
        response::{IntoResponse, Response},
        routing::post,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/v1/responses",
            post(
                |State((bodies, calls)): State<(
                    Arc<Mutex<Vec<Value>>>,
                    Arc<AtomicUsize>,
                )>,
                 Json(body): Json<Value>| async move {
                    bodies.lock().unwrap().push(body);
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error":{
                                    "code":"context_length_exceeded",
                                    "message":"This model's maximum context length is 1000 tokens"
                                }
                            })),
                        )
                            .into_response()
                    } else {
                        Response::builder()
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from(concat!(
                                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_r\"}}\n\n",
                                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"answer\"}\n\n",
                                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_r\"}}\n\n"
                            )))
                            .unwrap()
                    }
                },
            ),
        )
        .with_state((bodies.clone(), calls.clone()));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Replay\n",
            "    litellm_params:\n",
            "      model: openai/actual\n",
            "      api_key: fixture\n",
            "      api_base: http://{addr}/v1\n",
            "    model_info:\n",
            "      upstream_protocol_mode: fixed\n",
            "      upstream_url_surface: openai/responses\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_REPLAY_REASONING_ELISION_ENABLED=1\nYOUNG_ROUTER_REPLAY_REASONING_ELISION_KEEP=2\nYOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let mut input = Vec::new();
    for index in 0..6 {
        input.push(json!({"type":"message","role":"user","content":format!("turn {index}")}));
        input.push(json!({"type":"reasoning","id":format!("rs_{index}"),"summary":[]}));
        input.push(json!({"type":"function_call","call_id":format!("call_{index}"),"name":"shell","arguments":"{}"}));
        input.push(
            json!({"type":"function_call_output","call_id":format!("call_{index}"),"output":"ok"}),
        );
    }
    let response = send(
        &server,
        json!({"model":"Replay","input":input,"stream":true}),
    )
    .await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("response.completed"), "{text}");
    let captured = bodies.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .count(),
        6
    );
    let retried = captured[1]["input"].as_array().unwrap();
    assert_eq!(
        retried
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .map(|item| item["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["rs_4", "rs_5"]
    );
    assert_eq!(
        captured[0]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] != "reasoning")
            .collect::<Vec<_>>(),
        retried
            .iter()
            .filter(|item| item["type"] != "reasoning")
            .collect::<Vec<_>>()
    );
    task.abort();
}

#[tokio::test]
async fn explicit_forced_tool_choice_refusal_retries_auto_once_on_the_same_route() {
    use axum::{
        Json, Router,
        extract::State,
        http::{StatusCode, Uri},
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(seen): State<Arc<Mutex<Vec<(String, Value)>>>>,
             uri: Uri,
             Json(body): Json<Value>| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                seen.lock()
                    .unwrap()
                    .push((route.clone(), body.clone()));
                let refused = body["tool_choice"] != "auto";
                let response: Response = if route == "always" || refused {
                    let message = if body["messages"][0]["content"] == "policy" {
                        "Content policy violation: tool_choice is not supported when thinking is enabled"
                    } else if uri.path().ends_with("/responses") {
                        "thinking mode does not support this tool_choice"
                    } else {
                        "Request field tool_choice cannot force a tool while thinking is enabled. Use auto or disable thinking."
                    };
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":message,"type":"invalid_request_error"}})),
                    )
                        .into_response()
                } else if uri.path().ends_with("/responses") {
                    Json(json!({
                        "id":"resp_1","object":"response","status":"completed","output":[]
                    }))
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
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Responses\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/responses/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Chat\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/chat/v1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Always\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/always/v1}}\n",
            "    model_info: {{id: c1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let responses = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Responses",
            "input":"test",
            "tools":[{"type":"function","name":"inspect","parameters":{"type":"object"}}],
            "tool_choice":"required",
            "reasoning":{"effort":"high"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(responses.status(), 200);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].1["tool_choice"], "required");
        assert_eq!(seen[1].1["tool_choice"], "auto");
        assert_eq!(seen[1].1["reasoning"], json!({"effort":"high"}));
    }
    let tools = json!([{
        "type":"function",
        "function":{"name":"inspect","parameters":{"type":"object"}}
    }]);
    let chat = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "messages":[{"role":"user","content":"inspect"}],
            "tools":tools,
            "tool_choice":{"type":"function","function":{"name":"inspect"}},
            "reasoning_effort":"high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert!(seen[2].1["tool_choice"].is_object());
        assert_eq!(seen[3].1["tool_choice"], "auto");
        assert_eq!(seen[3].1["tools"], tools);
        assert_eq!(seen[3].1["reasoning_effort"], "high");
    }
    let policy = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "messages":[{"role":"user","content":"policy"}],
            "tools":tools,
            "tool_choice":"required"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(policy.status(), 400);
    assert!(
        policy
            .text()
            .await
            .unwrap()
            .contains("Content policy violation")
    );
    {
        let mut requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests.pop().unwrap().1["tool_choice"], "required");
    }
    let always = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Always",
            "messages":[{"role":"user","content":"inspect"}],
            "tools":tools,
            "tool_choice":"required",
            "reasoning_effort":"high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(always.status(), 400);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 6);
    assert_eq!(seen[4].1["tool_choice"], "required");
    assert_eq!(seen[5].1["tool_choice"], "auto");
    task.abort();
}

#[tokio::test]
async fn responses_item_cap_before_output_elides_old_reasoning_once_on_the_same_route() {
    use axum::{
        Json, Router,
        extract::State,
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(seen): State<Arc<Mutex<Vec<Value>>>>,
             Json(body): Json<Value>| async move {
                let call = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(body.clone());
                    seen.len()
                };
                let response: Response = match call {
                    1 => (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-cap\"}}\n\n",
                            "event: response.incomplete\n",
                            "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp-cap\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_messages\"},\"output\":[{\"type\":\"reasoning\",\"id\":\"rs_11\",\"summary\":[]}]}}\n\n",
                        ),
                    )
                        .into_response(),
                    2 => (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-ok\"}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"the answer\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-ok\",\"status\":\"completed\",\"output\":[]}}\n\n",
                        ),
                    )
                        .into_response(),
                    _ => (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-partial\"}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                            "event: response.incomplete\n",
                            "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp-partial\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_messages\"},\"output\":[]}}\n\n",
                        ),
                    )
                        .into_response(),
                };
                response
            },
        )
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_REPLAY_REASONING_ELISION_ENABLED=1\nYOUNG_ROUTER_REPLAY_REASONING_ELISION_KEEP=8\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let mut input = Vec::new();
    for index in 0..12 {
        input.push(json!({"role":"user","content":format!("turn {index}")}));
        input.push(json!({"type":"reasoning","id":format!("rs_{index}"),"summary":[]}));
    }
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","input":input,"stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("the answer"), "{text}");
    assert!(!text.contains("response.incomplete"), "{text}");
    assert!(text.contains("response.completed"), "{text}");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["input"].as_array().unwrap().len(), 24);
        let retried = seen[1]["input"].as_array().unwrap();
        assert_eq!(retried.len(), 20);
        assert_eq!(
            retried
                .iter()
                .filter(|item| item["type"] == "reasoning")
                .map(|item| item["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "rs_4", "rs_5", "rs_6", "rs_7", "rs_8", "rs_9", "rs_10", "rs_11"
            ]
        );
    }

    let partial = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","input":input,"stream":true}))
        .send()
        .await
        .unwrap();
    let partial_text = partial.text().await.unwrap();
    assert!(partial_text.contains("partial"), "{partial_text}");
    assert!(
        partial_text.contains("response.completed"),
        "{partial_text}"
    );
    assert!(
        !partial_text.contains("response.incomplete"),
        "{partial_text}"
    );
    assert!(
        partial_text.contains("Continue the original request from the progress so far"),
        "{partial_text}"
    );
    assert!(
        partial_text.contains("\"end_turn\":false"),
        "{partial_text}"
    );
    assert_eq!(seen.lock().unwrap().len(), 3);
    task.abort();
}

#[tokio::test]
async fn a_shared_replay_shortening_mark_shortens_the_next_thread_replay_and_clears_on_success() {
    use axum::{Json, Router, extract::State, response::IntoResponse};
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(seen): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                seen.lock().unwrap().push(body);
                (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "event: response.created\n",
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-ok\"}}\n\n",
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"the answer\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-ok\",\"status\":\"completed\",\"output\":[]}}\n\n",
                    ),
                )
                    .into_response()
            },
        )
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_REPLAY_REASONING_ELISION_ENABLED=1\nYOUNG_ROUTER_REPLAY_REASONING_ELISION_KEEP=8\n",
    )
    .unwrap();
    let state_path = dir.path().join(".litellm-runtime/replay-shortening.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    runtime_store::update_document(&state_path, |document| {
        document.insert(
            "sessions".into(),
            json!({"thread-shared|Probe":{"marked_at":now,"stage":0,"version":2}}),
        );
    })
    .unwrap();
    let server = Server::launch(dir);
    let mut input = vec![json!({"role":"user","content":"task"})];
    for index in 0..12 {
        input.push(json!({"type":"reasoning","id":format!("rs_{index}"),"summary":[]}));
    }
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "input":input,
            "stream":true,
            "metadata":{"thread_id":"thread-shared"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("the answer"));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let reasoning = seen[0]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(reasoning.len(), 8);
        assert_eq!(reasoning[0], "rs_4");
    }
    let stored = runtime_document(&state_path);
    assert_eq!(stored["sessions"], json!({}));
    task.abort();
}

#[tokio::test]
async fn responses_output_limit_compatibility_and_legacy_terminal_run_over_http() {
    use axum::{Json, Router, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(|Json(body): Json<Value>| async move {
        let marker = body["input"]
            .as_str()
            .or_else(|| body["input"][0]["content"].as_str())
            .unwrap_or_default();
        let partial = json!({
            "id":"msg-limit",
            "type":"message",
            "status":"incomplete",
            "role":"assistant",
            "content":[{"type":"output_text","text":"Compaction summary is usable.","annotations":[]}]
        });
        let body = match marker {
            "output-limit" => format!(
                "data: {}\n\ndata: {}\n\n",
                json!({"type":"response.created","response":{"id":"resp-limit"}}),
                json!({
                    "type":"response.incomplete",
                    "response":{
                        "id":"resp-limit",
                        "object":"response",
                        "status":"incomplete",
                        "incomplete_details":{"reason":"max_output_tokens"},
                        "output":[partial]
                    }
                })
            ),
            "output-limit-low" => concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-low\"}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Plan, part one. \"}\n\n",
                "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp-low\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[{\"id\":\"msg-low\",\"type\":\"message\",\"status\":\"incomplete\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Plan, part one. \",\"annotations\":[]}]}],\"usage\":{\"output_tokens\":1770}}}\n\n"
            )
            .to_owned(),
            "limit-progress" | "limit-progress-state" => {
                let progress = json!({
                    "id":"msg-progress","type":"message","status":"completed",
                    "role":"assistant","phase":"commentary",
                    "content":[{"type":"output_text","text":"Checking.","annotations":[]}]
                });
                let output = if marker == "limit-progress" {
                    json!([{"type":"reasoning","id":"rs-1","summary":[]},progress])
                } else {
                    json!([])
                };
                [
                    json!({"type":"response.created","response":{"id":"resp-progress"}}),
                    json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg-progress","type":"message","role":"assistant","phase":"commentary","status":"in_progress","content":[]}}),
                    json!({"type":"response.output_text.delta","output_index":1,"item_id":"msg-progress","delta":"Checking."}),
                    json!({"type":"response.output_item.done","output_index":1,"item":progress}),
                    json!({"type":"response.incomplete","response":{
                        "id":"resp-progress","status":"incomplete","output":output,
                        "usage":{"input_tokens":153329,"output_tokens":675,"total_tokens":154004},
                        "incomplete_details":{"reason":"max_output_tokens"}
                    }}),
                ]
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect()
            }
            "legacy" => concat!(
                "event: response\n",
                "data: {\"type\":\"response\",\"response\":{\"id\":\"resp-legacy\",\"status\":\"completed\",\"usage\":{\"input_tokens\":13,\"output_tokens\":8,\"total_tokens\":21},\"output\":[{\"id\":\"msg-legacy\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"legacy answer\"}]}]}}\n\n"
            )
            .to_owned(),
            "progress" => concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-loop\"}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"still waiting\"}\n\n",
                "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp-loop\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_messages\"},\"output\":[{\"type\":\"reasoning\",\"id\":\"rs-loop\"}]}}\n\n"
            )
            .to_owned(),
            "tool-limit" => concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-tool\"}}\n\n",
                "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp-tool\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[{\"id\":\"call_exec\",\"call_id\":\"call_exec\",\"type\":\"function_call\",\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\\\"pwd\\\"}\",\"status\":\"completed\"}]}}\n\n"
            )
            .to_owned(),
            "tool-cut" => concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-cut\"}}\n\n",
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"item-cut\",\"call_id\":\"call-cut\",\"type\":\"function_call\",\"name\":\"note\",\"arguments\":\"\",\"status\":\"in_progress\"}}\n\n",
                "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"item-cut\",\"delta\":\"{\\\"sample\\\":\\\"unfinished\"}\n\n",
                "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp-cut\",\"status\":\"incomplete\",\"usage\":{\"input_tokens\":50,\"output_tokens\":128,\"total_tokens\":178},\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[{\"type\":\"reasoning\",\"summary\":[]}]}}\n\n"
            )
            .to_owned(),
            _ => panic!("unexpected marker {marker}"),
        };
        ([("content-type", "text/event-stream")], body).into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);

    let text = send(&server, json!({"model":"Probe","input":"output-limit"}))
        .await
        .text()
        .await
        .unwrap();
    let frames = events(&text);
    let terminal = frames.last().unwrap();
    assert_eq!(terminal["type"], "response.completed", "{text}");
    assert_eq!(terminal["response"]["id"], frames[0]["response"]["id"]);
    assert_eq!(terminal["response"]["output"][0]["status"], "completed");
    assert!(terminal["response"].get("incomplete_details").is_none());

    let text = send(
        &server,
        json!({"model":"Probe","input":"output-limit-low","max_output_tokens":393216}),
    )
    .await
    .text()
    .await
    .unwrap();
    let frames = events(&text);
    let terminal = frames.last().unwrap();
    assert_eq!(terminal["type"], "response.completed", "{text}");
    assert_eq!(terminal["response"]["id"], frames[0]["response"]["id"]);
    assert_eq!(terminal["response"]["output"][0]["status"], "completed");
    assert!(terminal["response"].get("error").is_none());

    let text = send(&server, json!({"model":"Probe","input":"tool-limit"}))
        .await
        .text()
        .await
        .unwrap();
    let frames = events(&text);
    let terminal = frames.last().unwrap();
    assert_eq!(terminal["type"], "response.completed", "{text}");
    assert_eq!(terminal["response"]["output"][0]["call_id"], "call_exec");

    for marker in ["limit-progress", "limit-progress-state"] {
        let text = send(
            &server,
            json!({
                "model":"Probe", "input":marker,
                "tools":[{"type":"function","name":"note","parameters":{"type":"object"}}],
                "metadata":{"x-codex-turn-metadata":"{\"request_kind\":\"turn\"}"}
            }),
        )
        .await
        .text()
        .await
        .unwrap();
        let frames = events(&text);
        let terminal = frames.last().unwrap();
        assert_eq!(terminal["type"], "response.completed", "{marker}");
        let response = &terminal["response"];
        assert_eq!(response["id"], frames[0]["response"]["id"]);
        assert_eq!(response["end_turn"], false, "{marker}");
        assert_eq!(response["usage"]["output_tokens"], 675);
        assert!(response.get("incomplete_details").is_none());
        let items = response["output"].as_array().unwrap();
        assert_eq!(items.last().unwrap()["phase"], "commentary");
        assert_eq!(items.iter().filter(|i| i["type"] == "message").count(), 1);
        assert_eq!(
            frames
                .iter()
                .filter(|e| e["type"] == "response.output_item.done"
                    && e["item"]["id"] == "msg-progress")
                .count(),
            1
        );
    }

    let text = send(
        &server,
        json!({
            "model":"Probe",
            "input":"tool-cut",
            "max_output_tokens":128,
            "tools":[{"type":"function","name":"note","parameters":{"type":"object"}}],
            "metadata":{"x-codex-turn-metadata":"{\"request_kind\":\"turn\"}"}
        }),
    )
    .await
    .text()
    .await
    .unwrap();
    let frames = events(&text);
    let terminal = frames.last().unwrap();
    assert_eq!(terminal["type"], "response.completed", "{text}");
    assert_eq!(
        terminal["response"]["id"], frames[0]["response"]["id"],
        "{text}"
    );
    assert_eq!(terminal["response"]["end_turn"], false);
    assert!(
        terminal["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] != "function_call")
    );
    let continuation = terminal["response"]["output"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert!(
        continuation["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("smaller calls"))
    );
    assert!(
        frames
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .all(|event| event["item"]["id"] != "item-cut")
    );

    let text = send(&server, json!({"model":"Probe","input":"legacy"}))
        .await
        .text()
        .await
        .unwrap();
    let frames = events(&text);
    assert_eq!(frames.last().unwrap()["type"], "response", "{text}");
    assert_eq!(
        frames.last().unwrap()["response"]["id"],
        frames[0]["response"]["id"]
    );
    assert_eq!(
        frames.last().unwrap()["response"]["usage"]["input_tokens_details"]["cached_tokens"],
        0
    );

    let progress_input = json!([
        {"type":"message","role":"user","content":"progress"},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"progress one"}]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"progress two"}]}
    ]);
    let text = send(&server, json!({"model":"Probe","input":progress_input}))
        .await
        .text()
        .await
        .unwrap();
    let frames = events(&text);
    let terminal = frames.last().unwrap();
    assert_eq!(terminal["type"], "response.failed", "{text}");
    assert_eq!(terminal["response"]["error"]["code"], "invalid_prompt");
    assert!(
        terminal["response"]["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("progress-only commentary"))
    );
    task.abort();
}

#[tokio::test]
async fn protocol_fallback_memory_honors_its_runtime_ttl_and_can_be_disabled() {
    use axum::{
        Json, Router,
        extract::State,
        http::{StatusCode, Uri},
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};

    async fn run(ttl: &str, expected_second: usize, expected_after_expiry: usize) {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(
                |State(calls): State<Arc<Mutex<Vec<String>>>>, uri: Uri| async move {
                    calls.lock().unwrap().push(uri.path().to_owned());
                    let response: Response = if uri.path().ends_with("/responses") {
                        (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error":{"message":"responses unsupported"}})),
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
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fallback}}\n"
        );
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("router.yaml"), raw).unwrap();
        fs::write(
            dir.path().join("runtime-settings.env"),
            format!("YOUNG_ROUTER_PROTOCOL_FALLBACK_TTL_SECONDS={ttl}\n"),
        )
        .unwrap();
        let server = Server::launch(dir);
        let send = || {
            server
                .http
                .post(format!("{}/v1/responses", server.base))
                .bearer_auth("client")
                .json(&json!({"model":"Probe","input":"hello"}))
                .send()
        };
        assert_eq!(send().await.unwrap().status(), 200);
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["/v1/responses", "/v1/chat/completions"]
        );
        calls.lock().unwrap().clear();
        assert_eq!(send().await.unwrap().status(), 200);
        assert_eq!(calls.lock().unwrap().len(), expected_second);
        calls.lock().unwrap().clear();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(send().await.unwrap().status(), 200);
        assert_eq!(calls.lock().unwrap().len(), expected_after_expiry);
        task.abort();
    }

    run("0.5", 1, 2).await;
    run("0", 2, 2).await;
}

#[tokio::test]
async fn protocol_fallback_state_is_written_and_read_from_the_shared_cooldown_document() {
    use axum::{
        Json, Router,
        extract::State,
        http::{StatusCode, Uri},
        response::IntoResponse,
        response::Response,
    };
    use std::sync::{Arc, Mutex};

    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(calls): State<Arc<Mutex<Vec<String>>>>, uri: Uri| async move {
                calls.lock().unwrap().push(uri.path().to_owned());
                let response: Response = if uri.path().ends_with("/responses") {
                    (
                        StatusCode::NOT_FOUND,
                        Json(json!({"error":{"message":"responses unsupported"}})),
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
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fallback}}\n"
    );

    let first_dir = tempfile::tempdir().unwrap();
    fs::write(first_dir.path().join("router.yaml"), &raw).unwrap();
    fs::write(
        first_dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_PROTOCOL_FALLBACK_TTL_SECONDS=60\n",
    )
    .unwrap();
    let first = Server::launch(first_dir);
    let response = first
        .http
        .post(format!("{}/v1/responses", first.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["/v1/responses", "/v1/chat/completions"]
    );
    let document = runtime_document(
        &first
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    let cached = &document["protocol_fallbacks"]["a1b2c3d4|openai/responses"];
    assert_eq!(cached["client_surface"], "openai/responses");
    assert_eq!(cached["from_surface"], "openai/responses");
    assert_eq!(cached["fallback_surface"], "openai/chat");
    assert!(cached["expires_at"].as_f64().is_some());

    // A fresh request with only the shared document populated must take the
    // learned surface directly, without re-probing the unsupported protocol.
    let second_dir = tempfile::tempdir().unwrap();
    fs::write(second_dir.path().join("router.yaml"), &raw).unwrap();
    fs::write(
        second_dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_PROTOCOL_FALLBACK_TTL_SECONDS=60\n",
    )
    .unwrap();
    let second = Server::launch(second_dir);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    runtime_store::update_document(
        &second
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
        |document| {
            document.insert(
                "protocol_fallbacks".into(),
                json!({"a1b2c3d4|openai/responses": {
                    "deployment_id":"a1b2c3d4",
                    "client_surface":"openai/responses",
                    "from_surface":"openai/responses",
                    "fallback_surface":"openai/chat",
                    "expires_at":now + 60.0
                }}),
            );
        },
    )
    .unwrap();
    calls.lock().unwrap().clear();
    let response = second
        .http
        .post(format!("{}/v1/responses", second.base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(*calls.lock().unwrap(), vec!["/v1/chat/completions"]);
    task.abort();
}

async fn delayed_chat_upstream(
    delay: Duration,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use axum::{
        Router,
        body::Body,
        http::{StatusCode, header},
        response::Response,
        routing::post,
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(concat!(
                    "data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                )))
                .unwrap()
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, task)
}

fn threshold_fixture(addr: std::net::SocketAddr) -> String {
    format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Threshold\n   litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}, order: 0}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/chat}}\n"
    )
}

const THRESHOLD_RUNTIME_SETTINGS: &str = concat!(
    "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.12\n",
    "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=2\n",
    "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=2\n",
    "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0\n"
);

#[tokio::test]
async fn fractional_heavy_replay_threshold_from_process_environment_extends_start_budget() {
    let (addr, task) = delayed_chat_upstream(Duration::from_millis(320)).await;
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), threshold_fixture(addr)).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        THRESHOLD_RUNTIME_SETTINGS,
    )
    .unwrap();
    let server = Server::launch_with(
        dir,
        "300",
        &[
            (
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES".into(),
                "128.5".into(),
            ),
            (
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS".into(),
                "1.5".into(),
            ),
        ],
    );

    let started = std::time::Instant::now();
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Threshold",
            "messages": [{"role": "user", "content": "x".repeat(80)}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("\"content\":\"ok\""), "{text}");
    assert!(text.contains("[DONE]"), "{text}");
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "the upstream delay should have used the heavy first-event budget"
    );
    task.abort();
}

#[tokio::test]
async fn invalid_heavy_replay_threshold_environment_does_not_break_startup_or_requests() {
    let (addr, task) = delayed_chat_upstream(Duration::ZERO).await;
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), threshold_fixture(addr)).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        THRESHOLD_RUNTIME_SETTINGS,
    )
    .unwrap();
    let server = Server::launch_with(
        dir,
        "300",
        &[
            (
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES".into(),
                "not-a-number".into(),
            ),
            (
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS".into(),
                "1.5".into(),
            ),
        ],
    );

    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Threshold",
            "messages": [{"role": "user", "content": "small request"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("\"content\":\"ok\""), "{text}");
    task.abort();
}

#[tokio::test]
async fn cached_replay_payload_bytes_in_litellm_metadata_drives_the_heavy_start_budget() {
    let (addr, task) = delayed_chat_upstream(Duration::from_millis(320)).await;
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), threshold_fixture(addr)).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        THRESHOLD_RUNTIME_SETTINGS,
    )
    .unwrap();
    let server = Server::launch_with(
        dir,
        "300",
        &[
            (
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES".into(),
                "128.5".into(),
            ),
            (
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS".into(),
                "1.5".into(),
            ),
        ],
    );

    let started = std::time::Instant::now();
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Threshold",
            "messages": [{"role": "user", "content": "small request"}],
            "litellm_metadata": {"young_router_replay_payload_bytes": 1_000_000},
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("\"content\":\"ok\""), "{text}");
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "the cached weight should have earned the heavy first-event budget"
    );
    let log = std::fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    let traces: Vec<Value> = log
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect();
    let summary = traces
        .iter()
        .find_map(|row| {
            row.get("request")
                .filter(|request| request["timeouts"]["stream_start_seconds"] == json!(1.5))
        })
        .unwrap_or_else(|| panic!("missing heavy-budget request summary: {traces:#?}"));
    assert_eq!(summary["timeouts"]["stream_start_seconds"], 1.5);
    task.abort();
}

#[tokio::test]
async fn stream_no_progress_watchdog_ends_a_silently_kept_alive_stream() {
    let (s, _rx, task) = fixture(concat!(
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=1\n",
        "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0\n",
        "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0.01\n",
    ))
    .await;
    let raw = send(
        &s,
        json!({
            "model": "Idle",
            "messages": [{"role": "user", "content": "hi"}],
            "litellm_metadata": {"stream_no_progress_seconds": 0.05},
        }),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(raw.contains("upstream_stream_idle_timeout"), "{raw}");
    assert!(raw.contains("young_router keepalive"), "{raw}");
    task.abort();
}

#[tokio::test]
async fn a_heavy_replay_keeps_its_idle_budget_after_a_prior_start_timeout() {
    let (s, _rx, task) = fixture(concat!(
        "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.15\n",
        "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.05\n",
        "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS=0.5\n",
        "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES=1024\n",
        "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=0\n",
        "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
        "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0\n",
    ))
    .await;
    let raw = send(
        &s,
        json!({
            "model": "HeavyRetry",
            "messages": [{"role": "user", "content": "x".repeat(4096)}],
        }),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(raw.contains("heavy answer"), "{raw}");
    assert!(raw.contains("[DONE]"), "{raw}");
    assert!(!raw.contains("upstream_stream_idle_timeout"), "{raw}");
    task.abort();
}

#[tokio::test]
async fn raw_dsml_invoke_is_hidden_and_restored_as_function_call_over_http() {
    let (s, mut rx, task) = fixture("YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n").await;
    let raw = send(
        &s,
        json!({
            "model":"Dsml",
            "input":"run a command",
            "tools":[{"type":"function","name":"exec","parameters":{"type":"object"}}]
        }),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(!raw.contains("DSML"), "{raw}");
    let frames = events(&raw);
    let visible: String = frames
        .iter()
        .filter(|frame| frame["type"] == "response.output_text.delta")
        .filter_map(|frame| frame["delta"].as_str())
        .collect();
    assert_eq!(visible, "", "{raw}");
    let completed = frames
        .iter()
        .rev()
        .find(|frame| frame["type"] == "response.completed")
        .unwrap_or_else(|| panic!("{raw}"));
    assert!(completed["response"].get("output_text").is_none(), "{raw}");
    let calls: Vec<&Value> = completed["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call")
        .collect();
    assert_eq!(calls.len(), 1, "{raw}");
    assert_eq!(calls[0]["name"], "exec");
    let arguments: Value = serde_json::from_str(calls[0]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(arguments, json!({"cmd":"ls /tmp","max_output_tokens":5000}));
    assert_eq!(rx.try_recv().unwrap(), "dsml");
    assert!(rx.try_recv().is_err());
    task.abort();
}

const EMPTY_CHAT_STOP_SETTINGS: &str = concat!(
    "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=2\n",
    "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0\n",
    "YOUNG_ROUTER_STREAM_KEEPALIVE_INTERVAL_SECONDS=0\n",
    "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0\n",
);

#[tokio::test]
async fn ordinary_chat_empty_stop_is_rejected_without_success() {
    let (s, _rx, task) = fixture(EMPTY_CHAT_STOP_SETTINGS).await;
    let raw = send(
        &s,
        json!({"model":"EmptyChat","messages":[{"role":"user","content":"hi"}]}),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(
        raw.contains("\"code\":\"upstream_stream_incomplete\""),
        "{raw}"
    );
    assert!(
        raw.contains("ended this answer without adding any text"),
        "{raw}"
    );
    assert!(!raw.contains("\"finish_reason\":\"stop\""), "{raw}");
    let log = std::fs::read_to_string(s.dir.path().join("server.log")).unwrap_or_default();
    assert!(log.contains("\"event\":\"empty_chat_completion\""), "{log}");
    task.abort();
}

#[tokio::test]
async fn ordinary_chat_visible_answer_and_exempt_deltas_are_not_empty_stops() {
    let (s, _rx, task) = fixture(EMPTY_CHAT_STOP_SETTINGS).await;
    let answer = send(
        &s,
        json!({"model":"AnswerChat","messages":[{"role":"user","content":"hi"}]}),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(answer.contains("\"content\":\"answer\""), "{answer}");
    assert!(!answer.contains("upstream_stream_incomplete"), "{answer}");

    let refusal = send(
        &s,
        json!({"model":"RefusalChat","messages":[{"role":"user","content":"hi"}]}),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(refusal.contains("\"refusal\":\"no\""), "{refusal}");
    assert!(!refusal.contains("upstream_stream_incomplete"), "{refusal}");

    let n_two = send(
        &s,
        json!({"model":"EmptyChat","n":2,"messages":[{"role":"user","content":"hi"}]}),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(n_two.contains("\"finish_reason\":\"stop\""), "{n_two}");
    assert!(!n_two.contains("upstream_stream_incomplete"), "{n_two}");
    task.abort();
}

#[tokio::test]
async fn ordinary_chat_reasoning_only_stop_is_an_empty_stop() {
    let (s, _rx, task) = fixture(EMPTY_CHAT_STOP_SETTINGS).await;
    let raw = send(
        &s,
        json!({"model":"ReasoningChat","messages":[{"role":"user","content":"hi"}]}),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(raw.contains("upstream_stream_incomplete"), "{raw}");
    task.abort();
}

#[tokio::test]
async fn learned_output_token_cap_clamps_the_same_route_without_a_second_refusal() {
    use axum::Json;
    use axum::response::IntoResponse;
    use std::sync::{Arc, Mutex};

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upstream_seen = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = upstream_seen.clone();
        async move {
            seen.lock().unwrap().push(body.clone());
            let budget = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
                .into_iter()
                .filter_map(|key| body[key].as_i64())
                .max()
                .unwrap_or_default();
            if budget > 262_144 {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error":{"message":"invalid params, model[minimax-m4] does not support max tokens > 262144 (2013)"}
                    })),
                )
                    .into_response()
            } else {
                (
                    axum::http::StatusCode::OK,
                    Json(json!({
                        "id":"chatcmpl-cap",
                        "object":"chat.completion",
                        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
                    })),
                )
                    .into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let s = Server::start(&raw);

    let context_sized = send(
        &s,
        json!({"model":"Probe","messages":[{"role":"user","content":"hi"}],"max_completion_tokens":666749}),
    )
    .await;
    assert_eq!(context_sized.status(), 200);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0].get("max_completion_tokens").is_none(),
            "{}",
            seen[0]
        );
        assert!(seen[0].get("max_tokens").is_none(), "{}", seen[0]);
    }

    let first = send(
        &s,
        json!({"model":"Probe","messages":[{"role":"user","content":"hi"}],"max_tokens":666749}),
    )
    .await;
    let first_status = first.status();
    let first_text = first.text().await.unwrap();
    assert_eq!(
        first_status,
        200,
        "{} seen={}",
        first_text,
        serde_json::to_string(&*seen.lock().unwrap()).unwrap()
    );
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[1]["max_tokens"], 666749);
        assert_eq!(seen[2]["max_tokens"], 262144);
    }
    let document = runtime_document(
        &s.dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert!(
        document["output_token_caps"]
            .as_object()
            .is_some_and(|states| !states.is_empty()),
        "{document}"
    );

    let next = send(
        &s,
        json!({"model":"Probe","messages":[{"role":"user","content":"hi"}],"max_tokens":666749}),
    )
    .await;
    assert_eq!(next.status(), 200);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[3]["max_tokens"], 262144);
    drop(seen);
    task.abort();
}

#[tokio::test]
async fn output_token_cap_survives_failed_retry_and_stays_on_the_refusing_deployment() {
    use axum::http::StatusCode;
    use std::sync::{Arc, Mutex};

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upstream_seen = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = upstream_seen.clone();
        async move {
            let mut calls = seen.lock().unwrap();
            calls.push(body.clone());
            if body["model"] == "primary" && body["max_tokens"] == 8192 {
                return (StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"model does not support max tokens > 4096"}})));
            }
            if calls.len() == 2 {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":{"message":"service temporarily unavailable"}})));
            }
            (StatusCode::OK, Json(json!({
                "id":"chatcmpl-cap",
                "object":"chat.completion",
                "choices":[{"index":0,"message":{"role":"assistant","content":body["model"]},"finish_reason":"stop"}]
            })))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}
model_list:
 - model_name: Probe
   litellm_params: {{model: openai/primary, api_key: k, api_base: http://{addr}/v1, order: 0}}
   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
 - model_name: Probe
   litellm_params: {{model: openai/backup, api_key: k, api_base: http://{addr}/v1, order: 1}}
   model_info: {{id: b1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}"
    );
    let s = Server::start(&raw);
    let mut body =
        json!({"model":"Probe","messages":[{"role":"user","content":"hi"}],"max_tokens":8192});
    let first: Value = send(&s, body.clone()).await.json().await.unwrap();
    assert_eq!(
        first["choices"][0]["message"]["content"], "backup",
        "{first} {seen:?}"
    );
    {
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(calls[0]["max_tokens"], 8192);
        assert_eq!(calls[1]["max_tokens"], 4096);
        assert_eq!(calls[2]["max_tokens"], 8192);
    }
    let path = s
        .dir
        .path()
        .join(".litellm-runtime/deployment-cooldowns.json");
    let caps = &runtime_document(&path)["output_token_caps"];
    assert_eq!(caps["id:a1b2c3d4"]["cap"], 4096, "{caps}");
    assert!(caps.get("id:b1b2c3d4").is_none());
    body.as_object_mut().unwrap().remove("max_tokens");
    body["max_completion_tokens"] = json!(8192);
    let second: Value = send(&s, body).await.json().await.unwrap();
    assert_eq!(
        second["choices"][0]["message"]["content"], "primary",
        "{second} {seen:?}"
    );
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(calls[3].get("max_completion_tokens").is_none(), "{calls:?}");
    assert!(calls[3].get("max_tokens").is_none(), "{calls:?}");
    task.abort();
}

#[tokio::test]
async fn named_function_thinking_refusal_after_injected_choice_retries_wire_as_auto() {
    use axum::{
        Json, Router,
        extract::State,
        http::StatusCode,
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(seen): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                let choice = body["tool_choice"].clone();
                seen.lock().unwrap().push(body.clone());
                if choice != "auto" {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": {
                                "message": "Named function tool_choice is not supported when thinking is enabled",
                                "type": "invalid_request_error"
                            }
                        })),
                    )
                        .into_response();
                }
                Json(json!({
                    "id":"resp_1","object":"response","status":"completed",
                    "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
                }))
                .into_response() as Response
            },
        )
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Responses\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, supports_responses_client_tools: true, supports_responses_function_tools: true, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("user-agent", "codex_cli_rs/0.1")
        .json(&json!({
            "model": "Responses",
            "input": [
                {"role": "developer", "content": "You are `/root`, the primary agent in a team of agents."},
                {"role": "user", "content": "Check the agent status."},
                {"type": "function_call", "call_id": "spawn", "name": "spawn_agent",
                 "namespace": "collaboration", "arguments": "{\"task_name\":\"audit\",\"message\":\"check\"}"},
                {"type": "function_call_output", "call_id": "spawn",
                 "output": "{\"agent_name\":\"/root/audit\"}"}
            ],
            "tools": [{
                "type": "namespace", "name": "collaboration",
                "tools": [
                    {"type": "function", "name": "spawn_agent", "parameters": {"type": "object"}},
                    {"type": "function", "name": "list_agents", "parameters": {"type": "object"}}
                ]
            }],
            "tool_choice": "auto",
            "reasoning": {"effort": "high", "summary": "auto"},
            "client_metadata": {"headers": {"x-codex-turn-metadata": "{\"request_kind\":\"turn\"}"}}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let sent = seen.lock().unwrap();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0]["tool_choice"]["name"], "list_agents", "{sent:?}");
    assert_eq!(sent[1]["tool_choice"], "auto", "{sent:?}");
    task.abort();
}

#[tokio::test]
async fn terminal_failed_after_text_is_delivered_once_without_replay() {
    // Migrated from original tests/test_hooks_streaming_response_events.py
    // test_responses_stream_terminal_event_after_text_yields_failed_event.
    use axum::{Router, http::StatusCode, response::IntoResponse};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            ([("content-type", "text/event-stream")], concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-original\"}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"12345\"}\n\n",
                "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp-original\",\"status\":\"failed\",\"error\":{\"message\":\"upstream stopped early\"}}}\n\n"
            )).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: TerminalAfterText\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"TerminalAfterText","input":"Print 12345.","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    let frames = events(&text);
    assert_eq!(
        frames
            .iter()
            .map(|frame| frame["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "response.created",
            "response.in_progress",
            "response.output_text.delta",
            "response.failed"
        ],
        "{text}"
    );
    assert_eq!(frames[2]["delta"], "12345", "{text}");
    assert_eq!(frames[3]["response"]["status"], "failed", "{text}");
    let announced = frames[0]["response"]["id"].as_str().unwrap();
    assert_eq!(frames[3]["response"]["id"], announced, "{text}");
    assert!(!text.contains("resp-original"), "{text}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn announced_response_opening_arrives_before_upstream_waits_for_first_frame() {
    use axum::{
        Router,
        body::{Body, Bytes},
        response::Response,
    };
    use futures_util::StreamExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(|| async move {
        let body = futures_util::stream::once(async {
            tokio::time::sleep(Duration::from_millis(800)).await;
            Ok::<_, std::io::Error>(Bytes::from_static(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-up\"}}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-up\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}]}}\n\n"))
        });
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(body))
            .unwrap()
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: ProbeAnnounce\n   litellm_params: {{model: openai/a, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1111111, order: 1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&cfg);
    let started = std::time::Instant::now();
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"ProbeAnnounce","input":"hi","stream":true}))
        .send()
        .await
        .unwrap();
    let mut stream = response.bytes_stream();
    let first = stream.next().await.unwrap().unwrap();
    let first_elapsed = started.elapsed();
    assert!(
        first_elapsed < Duration::from_millis(500),
        "announced opening should reach the client before the upstream first frame, got {first_elapsed:?}"
    );
    let first_text = String::from_utf8_lossy(&first);
    assert!(
        first_text.contains("\"type\":\"response.created\""),
        "{first_text}"
    );
    let mut text = String::from_utf8_lossy(&first).into_owned();
    while let Some(chunk) = stream.next().await {
        text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
    }
    let frames = events(&text);
    assert_eq!(frames[0]["type"], "response.created", "{text}");
    assert_eq!(frames[1]["type"], "response.in_progress", "{text}");
    assert_eq!(
        frames.last().unwrap()["type"],
        "response.completed",
        "{text}"
    );
    assert!(!text.contains("resp-up"), "{text}");
    task.abort();
}

#[tokio::test]
async fn a_failed_cached_protocol_fallback_clears_the_learned_surface() {
    use axum::{
        Json, Router,
        extract::State,
        http::{StatusCode, Uri},
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Upstream {
        calls: Arc<Mutex<Vec<String>>>,
        chat_calls: Arc<Mutex<usize>>,
    }

    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let chat_calls = Arc::new(Mutex::new(0_usize));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(|State(state): State<Upstream>, uri: Uri| async move {
            state.calls.lock().unwrap().push(uri.path().to_owned());
            if uri.path().ends_with("/responses") {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error":{"message":"responses unsupported"}})),
                )
                    .into_response();
            }
            let call = {
                let mut count = state.chat_calls.lock().unwrap();
                *count += 1;
                *count
            };
            let response: Response = if call == 2 {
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
        })
        .with_state(Upstream {
            calls: calls.clone(),
            chat_calls,
        });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fallback}}\n"
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_PROTOCOL_FALLBACK_TTL_SECONDS=600\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let send = || {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Probe","input":"hello"}))
            .send()
    };
    let first = send().await.unwrap();
    assert_eq!(first.status(), 200);
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["/v1/responses", "/v1/chat/completions"]
    );
    calls.lock().unwrap().clear();
    let _second = send().await.unwrap();
    let after_second = calls.lock().unwrap().clone();
    assert_eq!(after_second, vec!["/v1/chat/completions"]);
    let document = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert!(
        document["protocol_fallbacks"]
            .as_object()
            .is_none_or(|fallbacks| fallbacks.is_empty()),
        "a failed cached protocol fallback must be forgotten: {document}"
    );
    calls.lock().unwrap().clear();
    let third = send().await.unwrap();
    assert_eq!(third.status(), 200);
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["/v1/responses", "/v1/chat/completions"]
    );
    task.abort();
}

fn system_prompt_marker(body: &Value) -> Option<String> {
    let text = body.to_string();
    let start = text.find("SYSVERIFY-")?;
    Some(
        text[start..]
            .chars()
            .take("SYSVERIFY-".len() + 16)
            .collect(),
    )
}

fn retry_request_marker(body: &Value) -> Option<String> {
    let user = body["messages"]
        .as_array()?
        .last()?
        .get("content")?
        .as_str()?;
    let start = user.find("SYSVERIFY-")?;
    Some(
        user[start..]
            .chars()
            .take("SYSVERIFY-".len() + 16)
            .collect(),
    )
}

fn chat_stream_visible(text: &str) -> String {
    let mut visible = String::new();
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(content) = value["choices"][0]["delta"]["content"].as_str() {
            visible.push_str(content);
        }
    }
    visible
}

#[tokio::test]
async fn system_prompt_guard_streaming_retries_same_deployment_with_visible_copy() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse};
    use std::sync::{Arc, Mutex};

    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bodies = bodies.clone();
    let seen_paths = paths.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let seen_bodies = seen_bodies.clone();
        let seen_paths = seen_paths.clone();
        async move {
            seen_paths.lock().unwrap().push(uri.path().to_owned());
            seen_bodies.lock().unwrap().push(body.clone());
            assert!(
                !body.to_string().contains("_young_router_system_prompt_guard"),
                "internal guard state leaked upstream: {body}"
            );
            let finish = json!({
                "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]
            });
            let frames = if let Some(marker) = retry_request_marker(&body) {
                let first = json!({
                    "id":"chatcmpl-local",
                    "choices":[{"index":0,"delta":{"content":&marker[..8]},"finish_reason":null}]
                });
                let second = json!({
                    "id":"chatcmpl-local",
                    "choices":[{"index":0,"delta":{"content":format!("{}\n中文回答", &marker[8..])},"finish_reason":null}]
                });
                format!("data: {first}\n\ndata: {second}\n\n")
            } else {
                let first = json!({
                    "choices":[{"index":0,"delta":{"content":"English generic summary"},"finish_reason":null}]
                });
                format!("data: {first}\n\n")
            };
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                format!("{frames}data: {finish}\n\ndata: [DONE]\n\n"),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/one}}\n   model_info: {{id: a1a1a1a1, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/two}}\n   model_info: {{id: b2b2b2b2, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Continue",
            "stream":true,
            "messages":[
                {"role":"system","content":"只输出中文，并用无序列表。"},
                {"role":"user","content":"请总结这段论文。"}
            ],
            "generationConfig":{"thinkingConfig":{"includeThoughts":true,"thinkingLevel":"XHIGH"}},
            "stream_options":{"include_usage":true}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert_eq!(chat_stream_visible(&text), "中文回答", "{text}");
    assert!(!text.contains("SYSVERIFY-"), "{text}");
    assert!(!text.contains("English generic summary"), "{text}");
    let seen_bodies = bodies.lock().unwrap().clone();
    let seen_paths = paths.lock().unwrap().clone();
    assert_eq!(seen_bodies.len(), 2, "{seen_paths:?}");
    assert_eq!(seen_paths.len(), 2);
    assert!(seen_paths.iter().all(|path| path.starts_with("/one/")));
    let first_marker = system_prompt_marker(&seen_bodies[0]).unwrap();
    assert!(system_prompt_marker(&seen_bodies[1]).as_deref() == Some(first_marker.as_str()));
    assert_eq!(
        seen_bodies[1]["messages"][0]["content"],
        "只输出中文，并用无序列表。"
    );
    let user = seen_bodies[1]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(user.contains("只输出中文，并用无序列表。"));
    assert!(user.contains(&first_marker));
    assert!(user.contains("请总结这段论文。"));
    assert_eq!(
        seen_bodies[1]["generationConfig"],
        seen_bodies[0]["generationConfig"]
    );
    assert_eq!(
        seen_bodies[1]["stream_options"],
        seen_bodies[0]["stream_options"]
    );
    task.abort();
}

#[tokio::test]
async fn system_prompt_guard_non_streaming_retries_without_stream_options() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse};
    use std::sync::{Arc, Mutex};

    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = bodies.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.lock().unwrap().push(body.clone());
            assert!(!body.to_string().contains("_young_router_system_prompt_guard"));
            let content = retry_request_marker(&body).map_or_else(
                || "English answer".to_owned(),
                |marker| format!("{marker}\n中文答案"),
            );
            Json(json!({
                "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/one}}\n   model_info: {{id: a1a1a1a1, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/two}}\n   model_info: {{id: b2b2b2b2, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING=false\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Continue",
            "stream":false,
            "stream_options":{"include_usage":true},
            "messages":[
                {"role":"system","content":"只输出中文。"},
                {"role":"user","content":"请回答。"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"], "中文答案",
        "{body}"
    );
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[1]["stream"], false);
    assert!(bodies[1].get("stream_options").is_none());
    assert_eq!(bodies[1]["messages"][0]["content"], "只输出中文。");
    let user = bodies[1]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(user.contains("只输出中文。"));
    assert!(user.contains("SYSVERIFY-"));
    assert!(user.contains("请回答。"));
    task.abort();
}

#[tokio::test]
async fn system_prompt_guard_does_not_repeat_a_retry_that_still_lacks_the_marker() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(_body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let call = seen.fetch_add(1, Ordering::SeqCst);
            let content = if call == 0 {
                "第一次回答"
            } else {
                "第二次回答"
            };
            let frame = json!({
                "choices":[{"index":0,"delta":{"content":content},"finish_reason":null}]
            });
            let finish = json!({
                "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]
            });
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                format!("data: {frame}\n\ndata: {finish}\n\ndata: [DONE]\n\n"),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1a1a1a1, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Continue",
            "stream":true,
            "messages":[
                {"role":"system","content":"只输出中文。"},
                {"role":"user","content":"请回答。"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert_eq!(chat_stream_visible(&text), "第二次回答", "{text}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn system_prompt_guard_shares_route_state_with_a_head_hedge_winner() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse};
    use std::sync::{Arc, Mutex};

    let bodies = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let seen = bodies.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let path = uri.path().to_owned();
            seen.lock().unwrap().push((path.clone(), body.clone()));
            assert!(!body.to_string().contains("_young_router_system_prompt_guard"));
            let marker = system_prompt_marker(&body).expect("guard marker");
            let answer = if path.starts_with("/slow/") {
                tokio::time::sleep(Duration::from_millis(800)).await;
                "slow answer"
            } else {
                tokio::time::sleep(Duration::from_millis(10)).await;
                "hedge answer"
            };
            let first = json!({
                "choices":[{"index":0,"delta":{"content":format!("{marker}\n{answer}")},"finish_reason":null}]
            });
            let finish = json!({
                "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]
            });
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                format!("data: {first}\n\ndata: {finish}\n\ndata: [DONE]\n\n"),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/slow}}\n   model_info: {{id: a1a1a1a1, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Continue\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/fast}}\n   model_info: {{id: b2b2b2b2, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start_with_env(
        &raw,
        &[
            ("YOUNG_ROUTER_STREAM_HEDGE_ENABLED".into(), "1".into()),
            (
                "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS".into(),
                "0.01".into(),
            ),
            (
                "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS".into(),
                "2".into(),
            ),
            ("YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS".into(), "3".into()),
        ],
    );
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Continue",
            "stream":true,
            "messages":[
                {"role":"system","content":"只输出中文。"},
                {"role":"user","content":"请回答。"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert_eq!(chat_stream_visible(&text), "hedge answer", "{text}");
    assert!(!text.contains("SYSVERIFY-"), "{text}");
    tokio::time::sleep(Duration::from_millis(180)).await;
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    let markers: Vec<String> = bodies
        .iter()
        .map(|(_, body)| system_prompt_marker(body).unwrap())
        .collect();
    assert_eq!(markers[0], markers[1]);
    assert!(bodies.iter().any(|(path, _)| path.starts_with("/slow/")));
    assert!(bodies.iter().any(|(path, _)| path.starts_with("/fast/")));
    task.abort();
}

#[tokio::test]
async fn system_prompt_guard_runs_after_context_window_budgeting() {
    use axum::{Json, Router, http::StatusCode};
    use std::sync::{Arc, Mutex};

    let forwarded = Arc::new(Mutex::new(None::<Value>));
    let seen = forwarded.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.lock().unwrap().replace(body.clone());
            let marker = system_prompt_marker(&body).expect("post-budget marker");
            Json(json!({
                "choices":[{
                    "index":0,
                    "message":{"role":"assistant","content":format!("{marker}\nok")},
                    "finish_reason":"stop"
                }]
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Mini\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1a1a1a1, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed, max_input_tokens: 177}}\n"
    );
    let server = Server::start(&raw);
    let old = "old context ".repeat(60);
    let messages = json!([
        {"role":"system","content":"Reply with one word."},
        {"role":"user","content":old},
        {"role":"assistant","content":"noted"},
        {"role":"user","content":"Hello"}
    ]);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Mini",
            "stream":false,
            "messages":messages
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let answer: Value = response.json().await.unwrap();
    assert_eq!(answer["choices"][0]["message"]["content"], "ok", "{answer}");
    let forwarded = forwarded.lock().unwrap().clone().expect("upstream request");
    assert_eq!(
        forwarded["messages"][1]["content"], old,
        "the marker instruction was counted before context-window fitting"
    );
    assert!(
        forwarded["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("SYSVERIFY-")
    );
    let audit = server
        .ipc(
            &server.login_cookie().await,
            "logs",
            json!({"tab":"route-trace"}),
        )
        .await;
    let records = audit["result"]["log"]["records"].as_array().unwrap();
    assert!(
        !records
            .iter()
            .any(|row| row["event"] == "codex_context_window_elided"),
        "{audit}"
    );
    task.abort();
}

#[tokio::test]
async fn system_prompt_guard_skips_chat_tools_owned_by_the_client() {
    use axum::{Json, Router, http::StatusCode};
    use std::sync::{Arc, Mutex};

    let forwarded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = forwarded.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.lock().unwrap().push(body);
            Json(json!({
                "choices":[{
                    "index":0,
                    "message":{"role":"assistant","content":"plain answer"},
                    "finish_reason":"stop"
                }]
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Mini\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1a1a1a1, order: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let tools = json!([
        {"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}
    ]);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Mini",
            "stream":false,
            "messages":[
                {"role":"system","content":"Reply with one word."},
                {"role":"user","content":"Hello"}
            ],
            "tools":tools
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let answer: Value = response.json().await.unwrap();
    assert_eq!(
        answer["choices"][0]["message"]["content"], "plain answer",
        "{answer}"
    );
    let forwarded = forwarded.lock().unwrap().clone();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0]["tools"], tools);
    assert_eq!(
        forwarded[0]["messages"][0]["content"],
        "Reply with one word."
    );
    assert!(
        !forwarded[0].to_string().contains("SYSVERIFY-"),
        "{}",
        forwarded[0]
    );
    task.abort();
}
