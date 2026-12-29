use super::*;
use axum::{Json, Router, extract::State, http::Uri, response::IntoResponse};
use std::sync::{Arc, Mutex};

fn root_request() -> Value {
    json!({
        "model":"Probe",
        "stream":true,
        "instructions":"Continue the current task.",
        "client_metadata":{"x-codex-turn-metadata":"{\"request_kind\":\"turn\"}"},
        "input":[
            {
                "type":"additional_tools",
                "role":"developer",
                "tools":[{
                    "type":"namespace",
                    "name":"collaboration",
                    "tools":[
                        {"type":"function","name":"list_agents"},
                        {"type":"function","name":"spawn_agent"},
                        {"type":"function","name":"wait_agent"}
                    ]
                }]
            },
            {
                "type":"message",
                "role":"developer",
                "content":[{"type":"input_text","text":"You are `/root`, the primary agent in a team of agents."}]
            },
            {"role":"user","content":"Audit the repository."}
        ],
        "tool_choice":"auto"
    })
}

fn append_call(request: &mut Value, id: &str, name: &str, arguments: &str, output: &str) {
    request["input"].as_array_mut().unwrap().extend([
        json!({
            "type":"function_call",
            "call_id":id,
            "name":name,
            "namespace":"collaboration",
            "arguments":arguments
        }),
        json!({
            "type":"function_call_output",
            "call_id":id,
            "output":output
        }),
    ]);
}

fn active_descendant_request() -> Value {
    let mut request = root_request();
    request["reasoning"] = json!({"effort":"ultra","summary":"detailed"});
    append_call(
        &mut request,
        "call-active-list",
        "list_agents",
        "{}",
        r#"{"agents":[{"agent_name":"/root/audit","agent_status":"running"}]}"#,
    );
    request
}

fn printed_tool_search_sse(transcript: &str) -> String {
    let reasoning = json!({
        "id":"rs_printed",
        "type":"reasoning",
        "status":"completed",
        "summary":[{"type":"summary_text","text":"Check tools"}]
    });
    let answer = json!({
        "id":"msg_printed",
        "type":"message",
        "role":"assistant",
        "status":"completed",
        "content":[{"type":"output_text","text":transcript,"annotations":[]}]
    });
    let midpoint = transcript.len() / 2;
    let events = [
        json!({"type":"response.created","response":{"id":"resp_printed","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs_printed","type":"reasoning","status":"in_progress","summary":[]}}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_printed","output_index":0,"summary_index":0,"delta":"Check tools"}),
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning.clone()}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_printed","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.output_text.delta","item_id":"msg_printed","output_index":1,"delta":&transcript[..midpoint]}),
        json!({"type":"response.output_text.delta","item_id":"msg_printed","output_index":1,"delta":&transcript[midpoint..]}),
        json!({"type":"response.output_item.done","output_index":1,"item":answer.clone()}),
        json!({"type":"response.completed","response":{"id":"resp_printed","status":"completed","output":[reasoning,answer]}}),
    ];
    events
        .into_iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

#[tokio::test]
async fn descendant_barrier_reaches_upstream_and_exhaustion_never_calls_it() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    calls.lock().unwrap().push(body);
                    (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"answer\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"answer\"}]}]}}\n\n",
                        ),
                    )
                        .into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));

    let mut request = root_request();
    append_call(
        &mut request,
        "call-spawn",
        "spawn_agent",
        r#"{"message":"audit"}"#,
        r#"{"status":"running"}"#,
    );
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .unwrap_or_else(|| panic!("missing completed event: {body}"));
    assert_eq!(terminal["response"]["end_turn"], false, "{terminal}");
    let output = terminal["response"]["output"].as_array().unwrap();
    assert!(output.len() >= 2, "{terminal}");
    assert!(
        output
            .iter()
            .filter(|item| item["type"] == "message")
            .all(|item| item["phase"] == "commentary"),
        "{terminal}"
    );
    assert!(
        output.iter().any(|item| item["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("The task is unfinished."))),
        "{terminal}"
    );
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0]["tool_choice"],
            json!({"type":"function","name":"list_agents"})
        );
    }

    let mut exhausted = root_request();
    let snapshot = r#"{"agents":[{"agent_name":"/root","agent_status":"running"},{"agent_name":"/root/audit","agent_status":"running"}]}"#;
    for index in 0..10 {
        append_call(
            &mut exhausted,
            &format!("call-loop-{index}"),
            "list_agents",
            r#"{"path_prefix":"/root"}"#,
            snapshot,
        );
    }
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&exhausted)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"))
    );
    let body = response.text().await.unwrap();
    assert!(body.contains("\"type\":\"response.failed\""), "{body}");
    assert!(body.contains("\"code\":\"invalid_prompt\""), "{body}");
    assert!(
        body.contains("repeated descendant lifecycle tool calls"),
        "{body}"
    );
    assert_eq!(calls.lock().unwrap().len(), 1);

    server
        .apply_runtime_setting("YOUNG_ROUTER_CODEX_DESCENDANT_CLEANUP", "0")
        .await;
    let unguarded = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(unguarded.contains("response.completed"));
    assert_eq!(calls.lock().unwrap()[1]["tool_choice"], "auto");
    server
        .apply_runtime_setting("YOUNG_ROUTER_CODEX_DESCENDANT_CLEANUP", "1")
        .await;

    // Compaction replays the same history without the live turn's tools.
    request["input"].as_array_mut().unwrap().remove(0);
    request.as_object_mut().unwrap().remove("tool_choice");
    request["client_metadata"]["x-codex-turn-metadata"] = json!(r#"{"request_kind":"compaction"}"#);
    let summary = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls[2].get("tool_choice").is_none());
    assert!(summary.contains("response.completed"), "{summary}");
    assert!(!summary.contains("The task is unfinished."), "{summary}");
    task.abort();
}

#[tokio::test]
async fn workspace_receipt_adds_note_and_repairs_a_local_denial_end_to_end() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    calls.lock().unwrap().push(body);
                    let text = "当前运行环境未挂载本机目录，无法直接写入。你可以在本地终端运行以下脚本。";
                    let item = json!({
                        "id":"msg_workspace","type":"message","role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":text,"annotations":[]}]
                    });
                    let events = [
                        json!({"type":"response.created","response":{"id":"resp_workspace","status":"in_progress"}}),
                        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_workspace","type":"message","role":"assistant","status":"in_progress","content":[]}}),
                        json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_workspace","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
                        json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_workspace","content_index":0,"delta":text}),
                        json!({"type":"response.output_text.done","output_index":0,"item_id":"msg_workspace","content_index":0,"text":text}),
                        json!({"type":"response.content_part.done","output_index":0,"item_id":"msg_workspace","content_index":0,"part":{"type":"output_text","text":text,"annotations":[]}}),
                        json!({"type":"response.output_item.done","output_index":0,"item":item.clone()}),
                        json!({"type":"response.completed","response":{"id":"resp_workspace","output":[item],"output_text":text}}),
                    ];
                    let body = events
                        .into_iter()
                        .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
                        .collect::<String>();
                    ([("content-type", "text/event-stream")], body).into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));
    let request = json!({
        "model":"Probe",
        "stream":true,
        "client_metadata":{"x-codex-turn-metadata":"{\"request_kind\":\"turn\"}"},
        "tools":[{"type":"function","name":"exec_command"}],
        "tool_choice":"auto",
        "input":[
            {"role":"developer","content":"<permissions instructions>\n`sandbox_mode` is `danger-full-access`.\n</permissions instructions>"},
            {"role":"user","content":"这个图太宽了，你还留那么多空白。"},
            {"type":"function_call","namespace":"functions","name":"exec_command","call_id":"read","arguments":"{\"cmd\":\"identify list1.jpg\"}"},
            {"type":"function_call_output","call_id":"read","output":"Chunk ID: aea123\nWall time: 0.03 seconds\nProcess exited with code 0\nOutput:\nlist1.jpg 1600x540"}
        ]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("本轮本地命令已成功执行"), "{body}");
    assert!(!body.contains("没有挂载"), "{body}");
    assert!(body.contains("\"end_turn\":false"), "{body}");
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let last = calls[0]["input"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "developer");
        assert!(
            last["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("A local Codex command already ran successfully"),
            "{last}"
        );
    }
    task.abort();
}

#[tokio::test]
async fn printed_lifecycle_transcript_is_recovered_end_to_end() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    calls.lock().unwrap().push(body);
                    let printed = r#"[{"name":"list_agents","parameters":{}}]"#;
                    let events = [
                        json!({"type":"response.created","response":{"id":"resp_printed","status":"in_progress"}}),
                        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs_printed","type":"reasoning","status":"in_progress","summary":[]}}),
                        json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_printed","output_index":0,"summary_index":0,"delta":"Check agents"}),
                        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"rs_printed","type":"reasoning","status":"completed","summary":[{"type":"summary_text","text":"Check agents"}]}}),
                        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_printed","type":"message","role":"assistant","status":"in_progress","content":[]}}),
                        json!({"type":"response.output_text.delta","item_id":"msg_printed","output_index":1,"delta":"[{\"name\":\"list_agents\","}),
                        json!({"type":"response.output_text.delta","item_id":"msg_printed","output_index":1,"delta":"\"parameters\":{}}]"}),
                        json!({"type":"response.output_item.done","output_index":1,"item":{"id":"msg_printed","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":printed,"annotations":[]}]}}),
                        json!({"type":"response.completed","response":{"id":"resp_printed","status":"completed","output":[{"id":"rs_printed","type":"reasoning","status":"completed","summary":[{"type":"summary_text","text":"Check agents"}]},{"id":"msg_printed","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":printed,"annotations":[]}]}]}}),
                    ];
                    let body = events
                        .into_iter()
                        .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
                        .collect::<String>();
                    ([("content-type", "text/event-stream")], body).into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));

    let mut request = root_request();
    request["input"].as_array_mut().unwrap().push(json!({
        "role":"assistant",
        "content":[{"type":"output_text","text":"[{\"name\":\"list_agents\",\"parameters\":{}}]"}]
    }));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(!body.contains("parameters"), "{body}");
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    let call = events
        .iter()
        .find(|event| {
            event["type"] == "response.output_item.done" && event["item"]["type"] == "function_call"
        })
        .unwrap_or_else(|| panic!("missing recovered call: {body}"));
    assert_eq!(call["item"]["name"], "list_agents");
    assert_eq!(call["item"]["namespace"], "collaboration");
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .unwrap();
    assert_eq!(terminal["response"]["end_turn"], false);
    assert!(
        terminal["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call")
    );
    assert_eq!(
        calls.lock().unwrap()[0]["tool_choice"],
        json!({"type":"function","name":"list_agents"})
    );
    task.abort();
}

#[tokio::test]
async fn unrepaired_lifecycle_transcript_streams_model_commentary_end_to_end() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    let flavor = {
                        let mut calls = calls.lock().unwrap();
                        calls.push(body);
                        calls.len() - 1
                    };
                    let transcript = r#"[{"name":"exec_command","parameters":{"cmd":"ls"}}]"#;
                    let message = json!({
                        "id":"msg-answer",
                        "type":"message",
                        "role":"assistant",
                        "status":"completed",
                        "content":[{"type":"output_text","text":transcript,"annotations":[]}]
                    });
                    let mut events = vec![json!({
                        "type":"response.created",
                        "response":{"id":"resp-answer","status":"in_progress"}
                    })];
                    let mut output = Vec::new();
                    let message_index = if flavor == 1 {
                        let reasoning = json!({
                            "id":"rs-reasoning",
                            "type":"reasoning",
                            "status":"completed",
                            "summary":[{"type":"summary_text","text":"thinking"}]
                        });
                        output.push(reasoning.clone());
                        events.extend([
                            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs-reasoning","type":"reasoning","status":"in_progress","summary":[]}}),
                            json!({"type":"response.reasoning_summary_part.added","item_id":"rs-reasoning","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}),
                            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs-reasoning","output_index":0,"summary_index":0,"delta":"thinking"}),
                            json!({"type":"response.reasoning_summary_text.done","item_id":"rs-reasoning","output_index":0,"summary_index":0,"text":"thinking"}),
                            json!({"type":"response.reasoning_summary_part.done","item_id":"rs-reasoning","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":"thinking"}}),
                            json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
                        ]);
                        1
                    } else {
                        0
                    };
                    output.push(message.clone());
                    events.extend([
                        json!({"type":"response.output_item.added","output_index":message_index,"item":{"id":"msg-answer","type":"message","role":"assistant","status":"in_progress","content":[]}}),
                    ]);
                    if flavor == 1 {
                        events.extend([
                            json!({"type":"response.content_part.added","item_id":"msg-answer","output_index":message_index,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
                            json!({"type":"response.output_text.delta","item_id":"msg-answer","output_index":message_index,"content_index":0,"delta":&transcript[..5]}),
                            json!({"type":"response.output_text.delta","item_id":"msg-answer","output_index":message_index,"content_index":0,"delta":&transcript[5..]}),
                            json!({"type":"response.output_text.done","item_id":"msg-answer","output_index":message_index,"content_index":0,"text":transcript}),
                            json!({"type":"response.content_part.done","item_id":"msg-answer","output_index":message_index,"content_index":0,"part":{"type":"output_text","text":transcript,"annotations":[]}}),
                        ]);
                    } else {
                        events.push(json!({
                            "type":"response.output_text.delta",
                            "item_id":"msg-answer",
                            "output_index":message_index,
                            "content_index":0,
                            "delta":transcript
                        }));
                    }
                    events.extend([
                        json!({"type":"response.output_item.done","output_index":message_index,"item":message}),
                        json!({
                            "type":"response.completed",
                            "response":{
                                "id":"resp-answer",
                                "object":"response",
                                "status":"completed",
                                "output":output,
                                "usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}
                            }
                        }),
                    ]);
                    let body = events
                        .into_iter()
                        .map(|event| {
                            format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())
                        })
                        .collect::<String>();
                    ([("content-type", "text/event-stream")], body).into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));

    let transcript = r#"[{"name":"exec_command","parameters":{"cmd":"ls"}}]"#;
    for flavor in 0..2 {
        let mut request = root_request();
        append_call(
            &mut request,
            "call-spawn",
            "spawn_agent",
            r#"{"message":"audit"}"#,
            r#"{"status":"running"}"#,
        );
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        let events: Vec<Value> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect();
        let terminal = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap_or_else(|| panic!("missing completed event for flavor {flavor}: {body}"));
        assert_eq!(terminal["response"]["end_turn"], false, "{terminal}");
        let deltas: String = events
            .iter()
            .filter(|event| event["type"] == "response.output_text.delta")
            .filter_map(|event| event["delta"].as_str())
            .collect();
        assert_eq!(deltas, transcript, "flavor {flavor}");
        let message_frames: Vec<&Value> = events
            .iter()
            .filter(|event| {
                matches!(
                    event["type"].as_str(),
                    Some("response.output_item.added" | "response.output_item.done")
                ) && event["item"]["id"] == "msg-answer"
            })
            .collect();
        assert_eq!(
            message_frames
                .iter()
                .map(|event| event["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["response.output_item.added", "response.output_item.done"],
            "flavor {flavor}"
        );
        assert!(
            message_frames
                .iter()
                .all(|event| event["item"]["phase"] == "commentary"),
            "flavor {flavor}"
        );
        assert!(
            terminal["response"]["output"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| {
                    item["content"].as_array().is_some_and(|parts| {
                        parts.iter().any(|part| {
                            part["text"]
                                .as_str()
                                .is_some_and(|text| text.starts_with("The task is unfinished."))
                        })
                    })
                }),
            "flavor {flavor}: {terminal}"
        );
    }
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .iter()
                .all(|call| call["tool_choice"] == json!({"type":"function","name":"list_agents"}))
        );
    }
    task.abort();
}

#[tokio::test]
async fn invalid_lifecycle_transcript_streams_before_progress_failure_end_to_end() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    calls.lock().unwrap().push(body);
                    let transcript =
                        r#"[{"name":"list_agents","parameters":{"extra":true}}]"#;
                    let message = json!({
                        "id":"msg-answer",
                        "type":"message",
                        "role":"assistant",
                        "status":"completed",
                        "content":[{"type":"output_text","text":transcript,"annotations":[]}]
                    });
                    let events = [
                        json!({"type":"response.created","response":{"id":"resp-answer","status":"in_progress"}}),
                        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-answer","type":"message","role":"assistant","status":"in_progress","content":[]}}),
                        json!({"type":"response.output_text.delta","item_id":"msg-answer","output_index":0,"content_index":0,"delta":transcript}),
                        json!({"type":"response.output_item.done","output_index":0,"item":message.clone()}),
                        json!({"type":"response.completed","response":{"id":"resp-answer","object":"response","status":"completed","output":[message],"usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}}}),
                    ];
                    let body = events
                        .into_iter()
                        .map(|event| {
                            format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())
                        })
                        .collect::<String>();
                    ([("content-type", "text/event-stream")], body).into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));

    let mut request = root_request();
    request["reasoning"] = json!({"effort":"none"});
    for _ in 0..2 {
        request["input"].as_array_mut().unwrap().push(json!({
            "role":"assistant",
            "content":[{"type":"output_text","text":"[{\"name\":\"list_agents\",\"parameters\":{}}]"}]
        }));
    }
    let invalid = r#"[{"name":"list_agents","parameters":{"extra":true}}]"#;
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    let deltas: String = events
        .iter()
        .filter(|event| event["type"] == "response.output_text.delta")
        .filter_map(|event| event["delta"].as_str())
        .collect();
    assert_eq!(deltas, invalid, "{body}");
    assert!(
        events
            .iter()
            .all(|event| event["type"] != "response.completed"),
        "{body}"
    );
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.failed")
        .unwrap_or_else(|| panic!("missing failed terminal: {body}"));
    assert_eq!(terminal["response"]["status"], "failed");
    assert!(
        terminal["response"]["output"]
            .as_array()
            .is_none_or(|output| output.iter().all(|item| item["type"] != "function_call")),
        "{terminal}"
    );
    assert!(
        events
            .iter()
            .all(|event| event["item"]["type"] != "function_call"),
        "{body}"
    );
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0]["tool_choice"],
            json!({"type":"function","name":"list_agents"})
        );
        assert!(calls[0]["input"].as_array().unwrap().iter().any(|item| {
            item["role"] == "developer"
                && item["content"][0]["text"].as_str().is_some_and(|text| {
                    text.starts_with(
                        "The previous two responses contained only progress commentary",
                    )
                })
        }));
    }
    task.abort();
}

#[tokio::test]
async fn completed_commentary_after_progress_checkpoint_stops_replay_end_to_end() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    calls.lock().unwrap().push(body);
                    let message = json!({
                        "id":"msg-loop",
                        "type":"message",
                        "role":"assistant",
                        "status":"completed",
                        "phase":"commentary",
                        "content":[{"type":"output_text","text":"已完成核验。","annotations":[]}]
                    });
                    let events = [
                        json!({"type":"response.created","response":{"id":"resp-loop","status":"in_progress"}}),
                        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-loop","type":"message","role":"assistant","status":"in_progress","phase":"commentary","content":[]}}),
                        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"msg-loop","delta":"已完成核验。"}),
                        json!({"type":"response.output_item.done","output_index":0,"item":message.clone()}),
                        json!({"type":"response.completed","response":{"id":"resp-loop","status":"completed","output":[message]}}),
                    ];
                    let body = events
                        .into_iter()
                        .map(|event| {
                            format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())
                        })
                        .collect::<String>();
                    ([("content-type", "text/event-stream")], body).into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));

    let checkpoint = "The previous two responses contained only progress commentary and no tool call. Treat that as a stalled turn. Use the available tools to complete or verify the user's request now; do not send another progress-only response. If the requested work is complete, return the result.";
    let request = json!({
        "model":"Probe",
        "stream":true,
        "input":[
            {"type":"message","role":"user","content":"Finish the task."},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"检查一。"}]},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"检查二。"}]},
            {"type":"message","role":"developer","content":[{"type":"input_text","text":checkpoint}]}
        ]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "response.output_text.delta"
                && event["delta"] == "已完成核验。"),
        "{body}"
    );
    assert!(
        events
            .iter()
            .all(|event| event["type"] != "response.completed"),
        "{body}"
    );
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.failed")
        .unwrap_or_else(|| panic!("missing failed terminal: {body}"));
    assert_eq!(
        terminal["response"]["id"],
        events
            .iter()
            .find(|event| event["type"] == "response.created")
            .expect("missing announced response")["response"]["id"]
    );
    assert_eq!(terminal["response"]["model"], "Probe");
    assert_eq!(terminal["response"]["error"]["code"], "invalid_prompt");
    assert!(
        terminal["response"]["error"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("progress-only commentary")),
        "{terminal}"
    );
    assert_eq!(calls.lock().unwrap().len(), 1);
    task.abort();
}

#[tokio::test]
async fn goal_context_message_resets_loop_evidence_but_keeps_cleanup_barrier_end_to_end() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    calls.lock().unwrap().push(body);
                    (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_goal\"}}\n\n",
                            "event: response.output_item.added\n",
                            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_goal\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_goal\",\"output_index\":0,\"delta\":\"answer\"}\n\n",
                            "event: response.output_item.done\n",
                            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_goal\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"answer\",\"annotations\":[]}]}}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_goal\",\"status\":\"completed\",\"output\":[{\"id\":\"msg_goal\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"answer\",\"annotations\":[]}]}]}}\n\n",
                        ),
                    )
                        .into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));

    let snapshot = r#"{"agents":[{"agent_name":"/root","agent_status":"running"},{"agent_name":"/root/audit","agent_status":"running"}]}"#;
    let exhausted = || {
        let mut request = root_request();
        for index in 0..10 {
            append_call(
                &mut request,
                &format!("call-goal-loop-{index}"),
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                snapshot,
            );
        }
        request
    };

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&exhausted())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("\"type\":\"response.failed\""), "{body}");
    assert!(
        body.contains("repeated descendant lifecycle tool calls"),
        "{body}"
    );
    assert!(calls.lock().unwrap().is_empty());

    let mut goal_turn = exhausted();
    goal_turn["input"].as_array_mut().unwrap().push(json!({
        "type":"message",
        "role":"user",
        "content":[{
            "type":"input_text",
            "text":"<codex_internal_context source=\"user_goal\">\nContinue working toward the active thread goal.\n</codex_internal_context>"
        }]
    }));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&goal_turn)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .unwrap_or_else(|| panic!("goal turn should reach upstream: {body}"));
    assert_eq!(terminal["response"]["end_turn"], false, "{terminal}");
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["tool_choice"], "required");
        assert_eq!(
            calls[0]["input"].as_array().unwrap().last().unwrap()["content"][0]["text"],
            "<codex_internal_context source=\"user_goal\">\nContinue working toward the active thread goal.\n</codex_internal_context>"
        );
    }
    task.abort();
}

#[tokio::test]
async fn required_tool_search_transcript_is_recovered_end_to_end() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let transcripts = [
        "[\n\n  {  \"name\": \"tool_search\",\n    \"parameters\": {\"query\":\"goal progress update\"}\n\n  }\n]",
        r#"[{"name":"tool_search","parameters":{"query":"goal progress update","limit":8}}]"#,
        "```json\n[{\"name\":\"tool_search\",\"parameters\":{\"query\":\"goal progress update\"}}]\n```",
    ];
    let expected_arguments = [
        json!({"query":"goal progress update"}),
        json!({"query":"goal progress update","limit":8}),
        json!({"query":"goal progress update"}),
    ];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    let index = {
                        let mut calls = calls.lock().unwrap();
                        calls.push(body);
                        calls.len() - 1
                    };
                    let body = printed_tool_search_sse(transcripts[index % transcripts.len()]);
                    ([("content-type", "text/event-stream")], body).into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));

    let hosted = json!({
        "type":"tool_search",
        "execution":"client",
        "description":"Search deferred tools.",
        "parameters":{
            "type":"object",
            "properties":{"query":{"type":"string"},"limit":{"type":"number"}},
            "required":["query"],
            "additionalProperties":false
        }
    });
    let bridged = json!({
        "type":"function",
        "name":"tool_search",
        "parameters":{"type":"object"}
    });
    for declaration in 0..3 {
        for transcript_index in 0..transcripts.len() {
            let mut request = active_descendant_request();
            match declaration {
                0 => request["tools"] = json!([hosted.clone()]),
                1 => request["input"][0]["tools"]
                    .as_array_mut()
                    .unwrap()
                    .push(hosted.clone()),
                _ => request["tools"] = json!([bridged.clone()]),
            }
            let response = server
                .http
                .post(format!("{}/v1/responses", server.base))
                .bearer_auth("client")
                .json(&request)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let body = response.text().await.unwrap();
            let events: Vec<Value> = body
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                .collect();
            assert!(
                events
                    .iter()
                    .all(|event| event["type"] != "response.output_text.delta"),
                "{body}"
            );
            let call_events: Vec<&Value> = events
                .iter()
                .filter(|event| event["item"]["type"] == "tool_search_call")
                .collect();
            assert_eq!(
                call_events
                    .iter()
                    .map(|event| event["type"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                vec!["response.output_item.added", "response.output_item.done"],
                "declaration {declaration}, transcript {transcript_index}: {body}"
            );
            let done = call_events[1];
            assert_eq!(done["item"]["execution"], "client");
            assert_eq!(done["item"]["status"], "completed");
            assert_eq!(
                done["item"]["arguments"],
                expected_arguments[transcript_index]
            );
            assert!(
                done["item"]["call_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("call_recovered_"))
            );
            let terminal = events
                .iter()
                .find(|event| event["type"] == "response.completed")
                .unwrap_or_else(|| panic!("missing terminal: {body}"));
            assert_eq!(terminal["response"]["end_turn"], false);
            let output = terminal["response"]["output"].as_array().unwrap();
            assert!(output.iter().all(|item| item["type"] != "message"));
            assert!(output.iter().any(|item| {
                item["type"] == "tool_search_call"
                    && item["arguments"] == expected_arguments[transcript_index]
            }));
        }
    }
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 9);
        assert!(calls.iter().all(|call| call["tool_choice"] == "required"));
    }
    let cookie = server.login_cookie().await;
    let audit = server
        .ipc(&cookie, "logs", json!({"tab":"route-trace"}))
        .await;
    let records = audit["result"]["log"]["records"].as_array().unwrap();
    assert!(records.iter().any(|row| {
        row["event"] == "codex_textual_lifecycle_call_recovered"
            && row["choice"] == "tool_search"
            && row["recovery"] == "exact_declared_tool_search_transcript"
    }));
    task.abort();
}

#[tokio::test]
async fn invalid_or_ungated_tool_search_transcript_stays_text_end_to_end() {
    let transcripts: Vec<&'static str> = vec![
        r#"[{"name":"tool_search","parameters":{}}]"#,
        r#"[{"name":"tool_search","parameters":{"query":"   "}}]"#,
        r#"[{"name":"tool_search","parameters":{"query":"x","extra":true}}]"#,
        r#"[{"name":"tool_search","parameters":{"query":"x","limit":0}}]"#,
        r#"[{"name":"tool_search","parameters":{"query":"x","limit":1.5}}]"#,
        r#"[{"name":"tool_search","parameters":{"query":"x","query":"y"}}]"#,
        r#"[{"name":"tool_search","parameters":{"query":"x"}},{"name":"tool_search","parameters":{"query":"y"}}]"#,
        r#"[{"name":"tool_search","parameters":{"query":"goal progress update"}}]"#,
        r#"[{"name":"tool_search","parameters":{"query":"goal progress update"}}]"#,
    ];
    let shared_transcripts = Arc::new(transcripts.clone());
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                let transcripts = shared_transcripts.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    let index = {
                        let mut calls = calls.lock().unwrap();
                        calls.push(body);
                        calls.len() - 1
                    };
                    let body = printed_tool_search_sse(transcripts[index]);
                    ([("content-type", "text/event-stream")], body).into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));
    let hosted = json!({"type":"tool_search","execution":"client"});

    for (index, transcript) in transcripts.iter().enumerate() {
        let mut request = active_descendant_request();
        if index < 7 {
            request["tools"] = json!([hosted.clone()]);
        } else if index == 8 {
            request = root_request();
            request["reasoning"] = json!({"effort":"ultra","summary":"detailed"});
            append_call(
                &mut request,
                "call-spawn",
                "spawn_agent",
                r#"{"message":"audit"}"#,
                r#"{"agent_name":"/root/audit"}"#,
            );
            request["tools"] = json!([hosted.clone()]);
        }
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        let events: Vec<Value> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect();
        assert!(
            events
                .iter()
                .all(|event| event["item"]["type"] != "tool_search_call"),
            "index {index}: {body}"
        );
        let deltas: String = events
            .iter()
            .filter(|event| event["type"] == "response.output_text.delta")
            .filter_map(|event| event["delta"].as_str())
            .collect();
        assert_eq!(deltas, *transcript, "index {index}: {body}");
        let terminal = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap_or_else(|| panic!("missing completed terminal at index {index}: {body}"));
        assert_eq!(terminal["response"]["end_turn"], false);
    }
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 9);
        assert!(
            calls[..8]
                .iter()
                .all(|call| call["tool_choice"] == "required")
        );
        assert_eq!(
            calls[8]["tool_choice"],
            json!({"type":"function","name":"list_agents"})
        );
    }
    task.abort();
}

#[tokio::test]
async fn repeated_tool_loop_recovery_reaches_upstream_and_records_trace() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    calls.lock().unwrap().push(body);
                    (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_loop\"}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"answer\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_loop\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"answer\"}]}]}}\n\n",
                        ),
                    )
                        .into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));

    let mut request = root_request();
    for index in 0..3 {
        request["input"].as_array_mut().unwrap().extend([
            json!({
                "type": "function_call",
                "call_id": format!("call-loop-{index}"),
                "name": "exec_command",
                "namespace": "functions",
                "arguments": "{}",
            }),
            json!({
                "type": "function_call_output",
                "call_id": format!("call-loop-{index}"),
                "output": "same",
            }),
        ]);
    }
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("response.completed"), "{body}");
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let input = calls[0]["input"].as_array().unwrap();
        let last = input.last().unwrap();
        assert_eq!(last["role"], "developer");
        assert!(
            last["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("The recent tool results repeat"),
            "{last}"
        );
        assert_eq!(calls[0]["tool_choice"], "auto");
    }
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
    assert!(
        log.contains("\"event\":\"codex_tool_loop_recovery\""),
        "{log}"
    );
    assert!(
        log.contains("\"recovery_reason\":\"repeated_tool_loop\""),
        "{log}"
    );
    assert!(log.contains("\"repeated_tool_pairs\":3"), "{log}");
    task.abort();
}

#[tokio::test]
async fn apply_patch_context_failure_recovery_reaches_upstream() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/responses");
                    calls.lock().unwrap().push(body);
                    (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_patch\"}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"answer\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_patch\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"answer\"}]}]}}\n\n",
                        ),
                    )
                        .into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));

    let mut request = root_request();
    request["input"].as_array_mut().unwrap().extend([
        json!({
            "type": "custom_tool_call",
            "namespace": "functions",
            "name": "apply_patch",
            "call_id": "patch-1",
            "input": "*** Begin Patch\n*** Update File: draft.txt\n@@\n-old\n+new\n*** End Patch",
            "status": "completed",
        }),
        json!({
            "type": "custom_tool_call_output",
            "call_id": "patch-1",
            "output": "Failed to find expected context in draft.txt; patch failed.",
            "status": "completed",
        }),
    ]);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let _ = response.text().await.unwrap();
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let input = calls[0]["input"].as_array().unwrap();
        let last = input.last().unwrap();
        assert_eq!(last["role"], "developer");
        assert!(
            last["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("The recent tool results repeat"),
            "{last}"
        );
    }
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
    assert!(
        log.contains("\"recovery_reason\":\"apply_patch_context_failure\""),
        "{log}"
    );
    task.abort();
}

#[tokio::test]
async fn chat_repeated_tool_loop_checkpoint_reaches_upstream() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                  uri: Uri,
                  Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    assert_eq!(uri.path(), "/v1/chat/completions");
                    calls.lock().unwrap().push(body);
                    (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n",
                        ),
                    )
                        .into_response()
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    ));

    let mut messages = vec![
        json!({"role": "system", "content": "You are an editing agent."}),
        json!({"role": "user", "content": "Fix the article."}),
    ];
    for index in 0..3 {
        messages.push(json!({
            "role": "assistant",
            "tool_calls": [{
                "id": format!("edit-{index}"),
                "type": "function",
                "function": {"name": "edit_file", "arguments": "{}"},
            }],
        }));
        messages.push(json!({
            "role": "tool",
            "tool_call_id": format!("edit-{index}"),
            "content": "no edits were applied; target content not found",
        }));
    }
    let request = json!({
        "model": "Probe",
        "stream": true,
        "messages": messages,
        "tools": [{"type": "function", "function": {"name": "edit_file"}}],
        "tool_choice": "auto",
    });
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let _ = response.text().await.unwrap();
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let messages = calls[0]["messages"].as_array().unwrap();
        assert!(
            messages[0]["content"]
                .as_str()
                .unwrap()
                .starts_with("The recent tool results repeat"),
            "{}",
            messages[0]
        );
        assert_eq!(messages.len(), 8);
    }
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
    assert!(
        log.contains("\"event\":\"chat_tool_loop_recovery\""),
        "{log}"
    );
    task.abort();
}

#[tokio::test]
async fn rejected_followup_keeps_the_first_deepseek_answer_final() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            |State(seen): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                let choice = body["tool_choice"].clone();
                seen.lock().unwrap().push(choice.clone());
                if choice != "auto" {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":"Forced tool_choice is not supported when thinking is enabled"}})),
                    ).into_response();
                }
                ([("content-type", "text/event-stream")], printed_tool_search_sse("Verified.")).into_response()
            },
        )
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4.1-flash\n    litellm_params: {{model: openai/deepseek-v4.1-flash-1214, api_key: fixture, api_base: http://{addr}/v1}}\n    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    ));
    let mut request = root_request();
    request["model"] = json!("deepseek-v4.1-flash");
    request["reasoning"] = json!({"effort":"max","summary":"detailed"});
    request["input"][0]["tools"][0]["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"function","name":"followup_task"}));
    append_call(
        &mut request,
        "bad",
        "followup_task",
        r#"{"input":"test"}"#,
        "failed to parse function arguments: unknown field 'input'",
    );
    let mut repeated = request.clone();
    for _ in 0..2 {
        repeated["input"].as_array_mut().unwrap().push(json!({
            "type":"message","role":"assistant","phase":"commentary",
            "content":[{"type":"output_text","text":"Checking."}]
        }));
    }
    let mut pending = request.clone();
    append_call(
        &mut pending,
        "spawn",
        "spawn_agent",
        "{}",
        r#"{"task_name":"/root/audit"}"#,
    );
    for (request, expected) in [
        (request, vec![json!("auto")]),
        (repeated, vec![json!("auto")]),
        (
            pending,
            vec![
                json!({"type":"function","name":"list_agents"}),
                json!("auto"),
            ],
        ),
    ] {
        let raw = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("originator", "Codex Desktop")
            .json(&request)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        let events: Vec<Value> = raw
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str(data).ok())
            .collect();
        let completed = events.last().unwrap();
        assert_eq!(completed["type"], "response.completed");
        assert_ne!(completed["response"]["end_turn"], false);
        let messages: Vec<_> = completed["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "message")
            .collect();
        assert_eq!(messages.len(), 1);
        assert_ne!(messages[0]["phase"], "commentary");
        assert_eq!(messages[0]["content"][0]["text"], "Verified.");
        assert_eq!(
            events
                .iter()
                .filter(
                    |e| e["type"] == "response.output_item.done" && e["item"]["type"] == "message"
                )
                .count(),
            1
        );
        let deltas: String = events
            .iter()
            .filter(|e| e["type"] == "response.output_text.delta")
            .filter_map(|e| e["delta"].as_str())
            .collect();
        assert_eq!(deltas, "Verified.");
        let choices = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!(choices, expected);
    }
    task.abort();
}

#[tokio::test]
async fn deepseek_model_on_compatible_host_keeps_forced_tool_choice() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(seen): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(body);
                    (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "data: {\"id\":\"chat_1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"chat_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n",
                        ),
                    )
                }
            },
        )
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: Probe\n    litellm_params: {{model: deepseek/deepseek-chat, api_key: k, api_base: http://{addr}/v1}}\n    model_info: {{id: d1d2d3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    let server = Server::launch(dir);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Probe",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "bash", "parameters": {"type": "object"}}}],
            "tool_choice": "required",
            "thinking": {"type": "enabled"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let _ = response.text().await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["tool_choice"], "required");
    assert!(seen[0]["extra_body"].get("thinking").is_none());
    drop(seen);
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(
        !log.contains("deepseek_forced_tool_choice_adapted"),
        "{log}"
    );
    task.abort();
}
