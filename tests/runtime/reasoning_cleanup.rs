use super::*;
use axum::{Json, Router, extract::State, response::IntoResponse};
use std::sync::{Arc, Mutex};

fn events(raw: &str) -> Vec<Value> {
    raw.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap_or_else(|error| panic!("{error}: {data:?}")))
        .collect()
}

fn sse(events: impl IntoIterator<Item = Value>) -> String {
    events
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

fn model_config(address: std::net::SocketAddr) -> String {
    format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: Probe\n    litellm_params: {{model: openai/actual, api_key: fixture, api_base: http://{address}/v1}}\n    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    )
}

#[tokio::test]
async fn reasoning_markers_are_cleaned_from_replay_and_finished_response() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State(calls): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    calls.lock().unwrap().push(body);
                    Json(json!({
                        "id":"resp_clean",
                        "object":"response",
                        "status":"completed",
                        "output_text":"[reasoning unavailable]<thinkingNow update</thinking>\nDone.",
                        "output":[
                            {
                                "type":"reasoning",
                                "id":"rs_clean",
                                "summary":[{
                                    "type":"summary_text",
                                    "text":"[reasoning unavailable][reasoning unavailable]Build now.</thinking>"
                                }],
                                "content":[{
                                    "type":"reasoning_text",
                                    "text":"[reasoning unavailable]<thinkingThe window is open.</thinking>"
                                }]
                            },
                            {
                                "type":"message",
                                "id":"msg_clean",
                                "role":"assistant",
                                "status":"completed",
                                "content":[{
                                    "type":"output_text",
                                    "text":"[reasoning unavailable]<thinkingNow update</thinking>\nDone.",
                                    "annotations":[]
                                }]
                            }
                        ]
                    }))
                }
            },
        )
        .with_state(seen);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&model_config(address));

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "reasoning":{"summary":"auto"},
            "input":[
                {"role":"user","content":"[reasoning unavailable]ask"},
                {"role":"assistant","content":"[reasoning unavailable]<thinking>Draft</thinking>\nVisible"},
                {"role":"assistant","content":[
                    {"type":"output_text","text":"Build now.</thinking>\n<thinkingNext step"},
                    {"type":"input_image","image_url":"data:image/png;base64,AAAA"}
                ]},
                {
                    "type":"reasoning",
                    "summary":[{"type":"summary_text","text":"[reasoning unavailable][reasoning unavailable]Build now.</thinking>"}],
                    "content":[{"type":"reasoning_text","text":"[reasoning unavailable]<thinkingThe window is open.</thinking>"}]
                },
                {"type":"function_call_output","call_id":"call_1","output":"[reasoning unavailable]tool"}
            ]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();

    let sent = calls.lock().unwrap().pop().unwrap();
    assert_eq!(sent["input"][0]["content"], "[reasoning unavailable]ask");
    assert_eq!(sent["input"][1]["content"], "Draft\nVisible");
    assert_eq!(
        sent["input"][2]["content"][0]["text"],
        "Build now.\nNext step"
    );
    assert_eq!(sent["input"][2]["content"][1]["type"], "input_image");
    assert_eq!(sent["input"][3]["summary"][0]["text"], "Build now.");
    assert_eq!(
        sent["input"][3]["content"][0]["text"],
        "The window is open."
    );
    assert_eq!(sent["input"][4]["output"], "[reasoning unavailable]tool");

    assert_eq!(response["id"], "resp_clean");
    assert_eq!(response["output_text"], "Now update\nDone.");
    assert_eq!(response["output"][0]["id"], "rs_clean");
    assert_eq!(response["output"][0]["summary"][0]["text"], "Build now.");
    assert_eq!(
        response["output"][0]["content"][0]["text"],
        "The window is open."
    );
    assert_eq!(response["output"][1]["id"], "msg_clean");
    assert_eq!(
        response["output"][1]["content"][0]["text"],
        "Now update\nDone."
    );
    task.abort();
}

#[tokio::test]
async fn streaming_cleanup_handles_split_markers_and_one_delivery_pass() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let raw = sse([
        json!({"type":"response.created","response":{"id":"resp_stream"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_stream","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"msg_stream","output_index":0,"content_index":0,"part":{"type":"output_text","text":""}}),
        json!({"type":"response.output_text.delta","item_id":"msg_stream","output_index":0,"delta":"<thin"}),
        json!({"type":"response.output_text.delta","item_id":"msg_stream","output_index":0,"delta":"king>**Searching"}),
        json!({"type":"response.output_text.delta","item_id":"msg_stream","output_index":0,"delta":" official sources**"}),
        json!({"type":"response.output_text.done","item_id":"msg_stream","output_index":0,"text":"<thinking>**Searching official sources**"}),
        json!({"type":"response.content_part.done","item_id":"msg_stream","output_index":0,"part":{"type":"output_text","text":"<thinking>**Searching official sources**"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"msg_stream","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"<thinking>**Searching official sources**","annotations":[]}]}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_double","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"msg_double","output_index":1,"content_index":0,"part":{"type":"output_text","text":""}}),
        json!({"type":"response.output_text.delta","item_id":"msg_double","output_index":1,"delta":"[reasoning unavailable]<analysis>scratch</analysis>\n\n<sum"}),
        json!({"type":"response.output_text.delta","item_id":"msg_double","output_index":1,"delta":"mary>answer</summary>"}),
        json!({"type":"response.output_text.done","item_id":"msg_double","output_index":1,"text":"[reasoning unavailable]<analysis>scratch</analysis>\n\n<summary>answer</summary>"}),
        json!({"type":"response.content_part.done","item_id":"msg_double","output_index":1,"part":{"type":"output_text","text":"[reasoning unavailable]<analysis>scratch</analysis>\n\n<summary>answer</summary>"}}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"id":"msg_double","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"[reasoning unavailable]<analysis>scratch</analysis>\n\n<summary>answer</summary>","annotations":[]}]}}),
        json!({"type":"response.output_item.added","output_index":2,"item":{"id":"rs_split","type":"reasoning","status":"in_progress","summary":[]}}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_split","output_index":2,"delta":"Build now.</think"}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_split","output_index":2,"delta":"ing>\n<think"}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_split","output_index":2,"delta":"ingNext step"}),
        json!({"type":"response.reasoning_summary_text.done","item_id":"rs_split","output_index":2,"text":"<thinkingThe window is open.</thinking>"}),
        json!({"type":"response.output_item.done","output_index":2,"item":{"id":"rs_split","type":"reasoning","status":"completed","summary":[{"type":"summary_text","text":"Build now.</thinking>"}]}}),
        json!({"type":"response.completed","response":{
            "id":"resp_stream",
            "status":"completed",
            "output_text":"[reasoning unavailable]<thinkingNow update</thinking>\nDone.",
            "output":[
                {"id":"msg_double","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"[reasoning unavailable]<analysis>scratch</analysis>\n\n<summary>answer</summary>","annotations":[]}]},
                {"id":"rs_split","type":"reasoning","summary":[{"type":"summary_text","text":"Build now.</thinking>"}],"content":[{"type":"reasoning_text","text":"[reasoning unavailable]<thinkingThe window is open.</thinking>"}]}
            ]
        }}),
    ]);
    let body = raw.clone();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&model_config(address));
    let raw = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "stream":true,
            "reasoning":{"effort":"high","summary":"auto"},
            "input":"Continue."
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = events(&raw);

    let stream_deltas: String = frames
        .iter()
        .filter(|frame| {
            frame["type"] == "response.output_text.delta" && frame["item_id"] == "msg_stream"
        })
        .filter_map(|frame| frame["delta"].as_str())
        .collect();
    assert_eq!(stream_deltas, "**Searching official sources**");

    let double_deltas: String = frames
        .iter()
        .filter(|frame| {
            frame["type"] == "response.output_text.delta" && frame["item_id"] == "msg_double"
        })
        .filter_map(|frame| frame["delta"].as_str())
        .collect();
    assert_eq!(double_deltas, "answer");
    assert!(!double_deltas.contains("</summary>"));

    let reasoning_deltas: String = frames
        .iter()
        .filter(|frame| {
            frame["type"] == "response.reasoning_summary_text.delta"
                && frame["item_id"] == "rs_split"
        })
        .filter_map(|frame| frame["delta"].as_str())
        .collect();
    assert_eq!(reasoning_deltas, "Build now.\nNext step");
    let reasoning_done = frames
        .iter()
        .find(|frame| frame["type"] == "response.reasoning_summary_text.done")
        .unwrap();
    assert_eq!(reasoning_done["text"], "The window is open.");

    assert!(!raw.contains("scratch"));
    assert!(!raw.contains("</summary>"));
    assert!(!raw.contains("[reasoning unavailable]"));
    assert!(!raw.contains(" Build now.</thinking>"));
    let completed = frames.last().unwrap();
    assert_eq!(completed["type"], "response.completed");
    assert_eq!(completed["response"]["output_text"], "Now update\nDone.");
    assert_eq!(
        completed["response"]["output"][0]["content"][0]["text"],
        "answer"
    );
    assert_eq!(
        completed["response"]["output"][1]["summary"][0]["text"],
        "Build now."
    );
    assert_eq!(
        completed["response"]["output"][1]["content"][0]["text"],
        "The window is open."
    );
    task.abort();
}

#[tokio::test]
async fn codex_drops_synthetic_whitespace_commentary_and_keeps_indices_aligned() {
    let empty_id = "msg_synthetic_space_synthetic_fixture";
    let part = json!({"type":"output_text","text":" ","annotations":[],"logprobs":[]});
    let empty = json!({
        "id":empty_id,
        "type":"message",
        "role":"assistant",
        "status":"completed",
        "synthetic":true,
        "content":[part.clone()]
    });
    let answer = json!({
        "id":"msg_answer",
        "type":"message",
        "role":"assistant",
        "status":"completed",
        "content":[{"type":"output_text","text":"Checking the file.","annotations":[]}]
    });
    let call = json!({
        "id":"fc_check",
        "type":"function_call",
        "call_id":"call_check",
        "name":"check",
        "arguments":"{}",
        "status":"completed"
    });
    let body = sse([
        json!({"type":"response.created","response":{"id":"resp_codex"}}),
        json!({"type":"response.output_item.added","output_index":0,"synthetic":true,"item":{
            "id":empty_id,"type":"message","role":"assistant","status":"in_progress",
            "phase":"commentary","synthetic":true,"content":[]
        }}),
        json!({"type":"response.content_part.added","item_id":empty_id,"output_index":0,"content_index":0,"synthetic":true,"part":{"type":"output_text","text":""}}),
        json!({"type":"response.content_part.done","item_id":empty_id,"output_index":0,"content_index":0,"synthetic":true,"part":part}),
        json!({"type":"response.output_item.done","output_index":0,"synthetic":true,"item":empty}),
        json!({"type":"response.output_item.added","output_index":1,"item":{
            "id":"msg_answer","type":"message","role":"assistant","status":"in_progress","content":[]
        }}),
        json!({"type":"response.content_part.added","item_id":"msg_answer","output_index":1,"content_index":0,"part":{"type":"output_text","text":""}}),
        json!({"type":"response.output_text.delta","item_id":"msg_answer","output_index":1,"content_index":0,"delta":"Checking the file."}),
        json!({"type":"response.output_text.done","item_id":"msg_answer","output_index":1,"content_index":0,"text":"Checking the file."}),
        json!({"type":"response.content_part.done","item_id":"msg_answer","output_index":1,"content_index":0,"part":{"type":"output_text","text":"Checking the file.","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":1,"item":answer}),
        json!({"type":"response.output_item.added","output_index":2,"item":{
            "id":"fc_check","type":"function_call","call_id":"call_check","name":"check","arguments":"","status":"in_progress"
        }}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc_check","output_index":2,"delta":"{}"}),
        json!({"type":"response.function_call_arguments.done","item_id":"fc_check","output_index":2,"arguments":"{}"}),
        json!({"type":"response.output_item.done","output_index":2,"item":call}),
        json!({"type":"response.completed","response":{
            "id":"resp_codex","status":"completed",
            "output":[answer,call],
            "output_text":"Checking the file."
        }}),
    ]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&model_config(address));
    let raw = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .json(&json!({"model":"Probe","stream":true,"input":"Check the file."}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = events(&raw);
    assert!(!frames.iter().any(|frame| {
        frame.get("item_id").and_then(Value::as_str) == Some(empty_id)
            || frame
                .get("item")
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str)
                == Some(empty_id)
    }));
    let done: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "response.output_item.done")
        .map(|frame| (frame["output_index"].clone(), frame["item"].clone()))
        .collect();
    assert_eq!(
        done,
        vec![(json!(0), answer.clone()), (json!(1), call.clone())]
    );
    let completed = frames.last().unwrap();
    assert_eq!(completed["response"]["output"], json!([answer, call]));
    assert_eq!(completed["response"]["output_text"], "Checking the file.");
    task.abort();
}

#[tokio::test]
async fn codex_deepseek_progress_without_a_call_keeps_the_turn_open() {
    let progress = "我会把这次修复收尾。先检查日志，再运行测试，最后核对实际结果。";
    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"Checking."}]});
    let message = json!({
        "id":"msg_1","type":"message","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":progress,"annotations":[]}]
    });
    let body = sse([
        json!({"type":"response.created","response":{"id":"resp_1"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        json!({"type":"response.output_item.added","output_index":1,"item":{
            "id":"msg_1","type":"message","role":"assistant","status":"in_progress","content":[]
        }}),
        json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":1,"content_index":0,"delta":progress}),
        json!({"type":"response.output_item.done","output_index":1,"item":message}),
        json!({"type":"response.completed","response":{
            "id":"resp_1","status":"completed","output":[reasoning,message],"usage":{"input_tokens":200,"output_tokens":40,"total_tokens":240}
        }}),
    ]);
    assert_deepseek_progress("openai/responses", body).await;
}

#[tokio::test]
async fn codex_deepseek_progress_from_chat_keeps_the_turn_open() {
    for progress in [
        "复现时发现窗口已铺满屏幕。我正在用隔离实例区分两种可能：事件未触发，还是还原失败。",
        "本机依赖已经更新；我先确认安装包是否包含这次变更，再验证启动。",
        "最小请求返回 200。现在我会重放实际请求，检查请求体差异。",
    ] {
        let body = sse([
            json!({"id":"chat-1","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"Checking."}}]}),
            json!({"id":"chat-1","choices":[{"index":0,"delta":{"content":progress,"refusal":""}}]}),
            json!({"id":"chat-1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":200,"completion_tokens":40,"total_tokens":240}}),
        ]) + "data: [DONE]\n\n";
        assert_deepseek_progress("openai/chat", body).await;
    }
}

async fn assert_deepseek_progress(surface: &str, body: String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let model = "deepseek-v4.1-flash";
    let server = Server::start(
        &model_config(address)
            .replace("Probe", model)
            .replace("openai/responses", surface),
    );
    let raw = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "Codex Desktop")
        .json(&json!({
            "model":model,"stream":true,"tool_choice":"auto","reasoning":{"effort":"max","summary":"auto"},
            "input":[
                {"type":"additional_tools","role":"developer","tools":[{"type":"namespace","name":"functions","tools":[{"type":"function","name":"read_file","parameters":{"type":"object","properties":{}}}]}]},
                {"role":"user","content":"Finish the fix."}
            ]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = events(&raw);
    let terminal = frames.last().unwrap();
    assert_eq!(terminal["type"], "response.completed");
    if surface == "openai/chat" {
        assert_eq!(terminal["response"]["end_turn"], false);
    } else {
        assert!(terminal["response"]["end_turn"].is_null());
    }
    assert_eq!(terminal["response"]["usage"]["output_tokens"], 40);
    let output = terminal["response"]["output"].as_array().unwrap();
    assert_eq!(output.len(), 2);
    if surface == "openai/chat" {
        assert_eq!(output[1]["phase"], "commentary");
    } else {
        assert!(output[1]["phase"].is_null());
    }
    let done = frames
        .iter()
        .find(|frame| {
            frame["type"] == "response.output_item.done" && frame["item"]["id"] == output[1]["id"]
        })
        .unwrap();
    assert_eq!(done["item"], output[1]);
    assert_eq!(
        frames
            .iter()
            .filter(|f| f["type"] == "response.output_text.delta")
            .count(),
        1
    );
    task.abort();
}

#[tokio::test]
async fn codex_desktop_delivers_indented_progress_as_prose() {
    assert_desktop_progress([
        "  ",
        "  ",
        "远",
        "端",
        "输入被截断，我会核对 \x60status\x60 的输出。",
    ])
    .await;
}

#[tokio::test]
async fn codex_desktop_delivers_six_space_progress_with_fullwidth_colon() {
    assert_desktop_progress([
        "  ",
        "    我定位到",
        "一条会放大闪烁的路径",
        "：",
        "窗口会短暂消失。",
    ])
    .await;
}

async fn assert_desktop_progress(deltas: [&str; 5]) {
    let indented = deltas.concat();
    let message = json!({
        "id":"msg_progress","type":"message","role":"assistant","phase":"commentary",
        "status":"completed","content":[{"type":"output_text","text":indented,"annotations":[]}]
    });
    let call = json!({
        "id":"fc_check","type":"function_call","name":"check","call_id":"call_check",
        "arguments":"{\"value\":\"    keep\"}","status":"completed"
    });
    let mut frames = vec![
        json!({"type":"response.created","response":{"id":"resp_desktop"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{
            "id":"msg_unclosed","type":"message","role":"assistant","status":"in_progress","content":[]
        }}),
        json!({"type":"response.content_part.added","item_id":"msg_unclosed","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"msg_unclosed","output_index":0,"content_index":0,"delta":" "}),
        json!({"type":"response.output_item.added","output_index":0,"item":{
            "id":"msg_progress","type":"message","role":"assistant","phase":"commentary",
            "status":"in_progress","content":[]
        }}),
        json!({"type":"response.content_part.added","item_id":"msg_progress","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
    ];
    frames.extend(deltas.map(|delta| {
        json!({"type":"response.output_text.delta","item_id":"msg_progress","output_index":0,"content_index":0,"delta":delta})
    }));
    frames.extend([
        json!({"type":"response.output_text.done","item_id":"msg_progress","output_index":0,"content_index":0,"text":indented}),
        json!({"type":"response.content_part.done","item_id":"msg_progress","output_index":0,"content_index":0,"part":message["content"][0]}),
        json!({"type":"response.output_item.done","output_index":0,"item":message}),
        json!({"type":"response.output_item.added","output_index":1,"item":call}),
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
        json!({"type":"response.completed","response":{
            "id":"resp_desktop","status":"completed","output":[message,call],"output_text":indented
        }}),
    ]);
    let body = sse(frames.into_iter().enumerate().map(|(index, mut frame)| {
        frame["sequence_number"] = index.into();
        frame
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&model_config(address));
    for (originator, expected) in [
        ("Codex Desktop", indented.trim_start()),
        ("codex_cli_rs", indented.as_str()),
    ] {
        let raw = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("originator", originator)
            .json(&json!({"model":"Probe","stream":true,"input":"Check the input."}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        let frames = events(&raw);
        assert!(!frames.iter().any(|frame| {
            frame["item_id"] == "msg_unclosed" || frame["item"]["id"] == "msg_unclosed"
        }));
        let progress: Vec<_> = frames
            .iter()
            .filter(|frame| {
                frame["item_id"] == "msg_progress" || frame["item"]["id"] == "msg_progress"
            })
            .collect();
        assert_eq!(
            progress
                .iter()
                .filter_map(|frame| frame["sequence_number"].as_u64())
                .collect::<Vec<_>>(),
            (4..=13).collect::<Vec<_>>()
        );
        let deltas: String = frames
            .iter()
            .filter(|frame| frame["type"] == "response.output_text.delta")
            .filter_map(|frame| frame["delta"].as_str())
            .collect();
        assert_eq!(deltas, expected);
        let text_done = frames
            .iter()
            .find(|frame| frame["type"] == "response.output_text.done")
            .unwrap();
        assert_eq!(text_done["text"], expected);
        let part_done = frames
            .iter()
            .find(|frame| frame["type"] == "response.content_part.done")
            .unwrap();
        assert_eq!(part_done["part"]["text"], expected);
        let done = frames
            .iter()
            .find(|frame| {
                frame["type"] == "response.output_item.done"
                    && frame["item"]["id"] == "msg_progress"
            })
            .unwrap();
        assert_eq!(done["item"]["phase"], "commentary");
        assert_eq!(done["item"]["content"][0]["text"], expected);
        let terminal = frames.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["output"][0], done["item"]);
        assert_eq!(terminal["response"]["output"][1], call);
        assert_eq!(terminal["response"]["output_text"], expected);
    }
    task.abort();
}

#[tokio::test]
async fn codex_desktop_delivers_browser_completion_without_indentation() {
    let directive = r#"::browser-complete{title="Checked the local page"}"#;
    let (prefix, suffix) = directive.split_at(11);
    let mut frames = vec![json!({"type":"response.created","response":{"id":"resp_browser"}})];
    let mut items = Vec::new();
    for (index, spaces) in ["  ", "   "].into_iter().enumerate() {
        let id = format!("msg_browser_{index}");
        let text = format!("{spaces}{directive}");
        let part = json!({"type":"output_text","text":text,"annotations":[]});
        let item = json!({"id":id,"type":"message","role":"assistant","phase":"commentary",
            "status":"completed","content":[part]});
        frames.extend([
            json!({"type":"response.output_item.added","output_index":index,"item":{
                "id":id,"type":"message","role":"assistant","phase":"commentary",
                "status":"in_progress","content":[]
            }}),
            json!({"type":"response.content_part.added","item_id":id,"output_index":index,
                "content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        ]);
        frames.extend([spaces, prefix, suffix].map(|delta| {
            json!({"type":"response.output_text.delta","item_id":id,"output_index":index,
                "content_index":0,"delta":delta})
        }));
        frames.extend([
            json!({"type":"response.output_text.done","item_id":id,"output_index":index,
                "content_index":0,"text":text}),
            json!({"type":"response.content_part.done","item_id":id,"output_index":index,
                "content_index":0,"part":part}),
            json!({"type":"response.output_item.done","output_index":index,"item":item}),
        ]);
        items.push(item);
    }
    let output_text = format!("  {directive}   {directive}");
    frames.push(json!({"type":"response.completed","response":{
        "id":"resp_browser","status":"completed","output":items,"output_text":output_text
    }}));
    let body = sse(frames.into_iter().enumerate().map(|(index, mut frame)| {
        frame["sequence_number"] = index.into();
        frame
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&model_config(address));
    let raw = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "Codex Desktop")
        .json(&json!({"model":"Probe","stream":true,"input":"Check the local page."}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = events(&raw);
    for index in 0..items.len() {
        let item_frames: Vec<_> = frames
            .iter()
            .filter(|f| f["output_index"] == index)
            .collect();
        let find = |kind: &str| item_frames.iter().find(|f| f["type"] == kind).unwrap();
        let deltas: String = item_frames
            .iter()
            .filter(|frame| frame["type"] == "response.output_text.delta")
            .filter_map(|frame| frame["delta"].as_str())
            .collect();
        assert_eq!(deltas, directive);
        assert_eq!(find("response.output_text.done")["text"], directive);
        assert_eq!(
            find("response.content_part.done")["part"]["text"],
            directive
        );
        let item = &find("response.output_item.done")["item"];
        assert_eq!(item["phase"], "commentary");
        assert_eq!(item["content"][0]["text"], directive);
        assert_eq!(&frames.last().unwrap()["response"]["output"][index], item);
    }
    let terminal = frames.last().unwrap();
    assert_eq!(terminal["type"], "response.completed");
    assert_eq!(terminal["response"]["output_text"], directive.repeat(2));
    task.abort();
}

#[tokio::test]
async fn codex_desktop_marks_tool_prefacing_text_as_commentary_until_close() {
    let answer = json!({
        "id":"msg_progress",
        "type":"message",
        "role":"assistant",
        "status":"completed",
        "content":[{"type":"output_text","text":"Checking the file.","annotations":[]}]
    });
    let call = json!({
        "id":"fc_check",
        "type":"function_call",
        "call_id":"call_check",
        "name":"check",
        "arguments":"{}",
        "status":"completed"
    });
    let body = sse([
        json!({"type":"response.created","response":{"id":"resp_desktop"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{
            "id":"msg_progress","type":"message","role":"assistant","status":"in_progress","content":[]
        }}),
        json!({"type":"response.content_part.added","item_id":"msg_progress","output_index":0,"content_index":0,"part":{"type":"output_text","text":""}}),
        json!({"type":"response.output_text.delta","item_id":"msg_progress","output_index":0,"content_index":0,"delta":"Checking the file."}),
        json!({"type":"response.output_text.done","item_id":"msg_progress","output_index":0,"content_index":0,"text":"Checking the file."}),
        json!({"type":"response.content_part.done","item_id":"msg_progress","output_index":0,"content_index":0,"part":{"type":"output_text","text":"Checking the file.","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":answer}),
        json!({"type":"response.output_item.added","output_index":1,"item":{
            "id":"fc_check","type":"function_call","call_id":"call_check","name":"check","arguments":"","status":"in_progress"
        }}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc_check","output_index":1,"delta":"{}"}),
        json!({"type":"response.function_call_arguments.done","item_id":"fc_check","output_index":1,"arguments":"{}"}),
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
        json!({"type":"response.completed","response":{
            "id":"resp_desktop","status":"completed",
            "output":[answer,call],
            "output_text":"Checking the file."
        }}),
    ]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&model_config(address));
    let raw = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "Codex Desktop")
        .json(&json!({"model":"Probe","stream":true,"input":"Check the file."}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = events(&raw);
    let added = frames
        .iter()
        .find(|frame| {
            frame["type"] == "response.output_item.added" && frame["item"]["id"] == "msg_progress"
        })
        .unwrap();
    assert_eq!(added["item"]["phase"], "commentary");
    let done = frames
        .iter()
        .find(|frame| {
            frame["type"] == "response.output_item.done" && frame["item"]["id"] == "msg_progress"
        })
        .unwrap();
    assert_eq!(done["item"]["phase"], "commentary");
    let completed = frames.last().unwrap();
    assert_eq!(completed["response"]["output"][0]["phase"], "commentary");
    task.abort();
}
