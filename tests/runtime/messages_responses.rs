use super::*;
use axum::{Json, Router, http::Uri, response::IntoResponse};
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn messages_bridge_preserves_nonempty_added_content() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(|| async {
        let item = json!({"id":"msg","type":"message","role":"assistant","content":[{"type":"output_text","text":"Initial content prefix. ","annotations":[]}]});
        let mut completed = item.clone();
        completed["content"][0]["text"] = json!("Initial content prefix. More text.");
        let events = [
            json!({"type":"response.created","response":{"id":"resp","status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":item}),
            json!({"type":"response.content_part.added","output_index":0,"content_index":0,"part":item["content"][0]}),
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"More text."}),
            json!({"type":"response.content_part.done","output_index":0,"content_index":0,"part":{"type":"output_text","text":json!({"answer":"Initial content prefix. More text.","notes":""}).to_string()}}),
            json!({"type":"response.output_item.done","output_index":0,"item":completed}),
            json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[completed]}}),
        ];
        let frames = events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>();
        ([("content-type", "text/event-stream")], frames)
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: GPT\n   litellm_params: {{model: openai/gpt-demo, api_base: http://{addr}/v1}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
    ));
    let response = server.http.post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"GPT","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hello"}]}))
        .send().await.unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let events = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect::<Vec<_>>();
    assert!(
        !events.iter().any(|event| event["type"] == "error"),
        "{text}"
    );
    assert_eq!(
        events
            .iter()
            .filter_map(|event| event["delta"]["text"].as_str())
            .collect::<String>(),
        "Initial content prefix. More text."
    );
    assert_eq!(events.last().unwrap()["type"], "message_stop");
    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
    assert!(log.contains("upstream_initial_content"));
    assert!(log.contains("upstream_wrapped_text_snapshot_reconciled"));
    assert!(!log.contains("upstream_stream_snapshot_mismatch"));
    task.abort();
}

#[tokio::test]
async fn messages_cache_controls_are_not_sent_to_responses_upstreams() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send((uri.path().to_owned(), body.clone())).unwrap();
            let output = json!([{"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"checked","annotations":[]}]}]);
            let response = json!({"id":"resp_1","object":"response","model":"gpt-demo","status":"completed","output":output,"usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}});
            if body["stream"] == true {
                let events = [
                    json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress","output":[]}}),
                    json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}),
                    json!({"type":"response.content_part.added","item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
                    json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"checked"}),
                    json!({"type":"response.output_item.done","output_index":0,"item":output[0]}),
                    json!({"type":"response.completed","response":response}),
                ];
                let stream = events.into_iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect::<String>();
                return ([("content-type", "text/event-stream")], stream).into_response();
            }
            Json(response).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: GPT\n   litellm_params: {{model: openai/gpt-demo, api_base: http://{addr}/v1}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
    ));
    for stream in [false, true] {
        let request = json!({
            "model":"GPT","max_tokens":64,"stream":stream,
            "thinking":{"type":"adaptive"},
            "output_config":{"effort":"max"},
            "system":[{"type":"text","text":"Be concise.","cache_control":{"type":"ephemeral"}}],
            "tools":[{"name":"check","input_schema":{"type":"object","properties":{}},"defer_loading":true,"cache_control":{"type":"ephemeral"}}],
            "messages":[
                {"role":"user","content":[{"type":"text","text":"check","cache_control":{"type":"ephemeral"}}]},
                {"role":"assistant","content":[{"type":"thinking","thinking":"prior reasoning","signature":"signed"}]},
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"prior reasoning","signature":"signed"},
                    {"type":"redacted_thinking","data":"opaque"},
                    {"type":"tool_use","id":"call_1","name":"check","input":{}}
                ]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":[
                    {"type":"text","text":"done","cache_control":{"type":"ephemeral"}},
                    {"type":"tool_reference","tool_name":"check"}
                ]}]}
            ]
        });
        let response = server
            .http
            .post(format!("{}/v1/messages", server.base))
            .bearer_auth("client")
            .header("anthropic-version", "2023-06-01")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let text = response.text().await.unwrap();
        if stream {
            let events = text
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .collect::<Vec<_>>();
            assert_eq!(events.last().unwrap()["type"], "message_stop");
            let visible = events
                .iter()
                .filter_map(|event| event["delta"]["text"].as_str())
                .collect::<String>();
            assert_eq!(visible, "checked");
        } else {
            let answer: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(answer["stop_reason"], "end_turn");
            assert_eq!(answer["content"][0]["text"], "checked");
        }
        let (path, body) = rx.try_recv().unwrap();
        assert_eq!(path, "/v1/responses");
        assert_eq!(body["model"], "gpt-demo");
        assert_eq!(body["instructions"], "Be concise.");
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
        assert_eq!(body["reasoning"]["effort"], "max");
        assert!(!body.to_string().contains("cache_control"));
        assert!(body["tools"][0].get("defer_loading").is_none());
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(body["input"][1]["type"], "function_call");
        assert_eq!(body["input"][2]["type"], "function_call_output");
        assert_eq!(body["input"][2]["output"][0]["type"], "input_text");
        assert_eq!(
            body["input"][2]["output"][1],
            json!({"type":"input_text","text":"Available tool: check"})
        );
        assert_eq!(body["input"].as_array().unwrap().len(), 3);
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}

#[tokio::test]
async fn gpt_63_messages_bridge_puts_reusable_system_prompt_in_input() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(None));
    let capture = captured.clone();
    let router = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            *capture.lock().unwrap() = Some(body);
            Json(json!({
                "id":"resp_1","object":"response","status":"completed",
                "model":"gpt-6.3-astra","output":[{
                    "id":"msg_1","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"ok","annotations":[]}]
                }],
                "usage":{"input_tokens":4,"output_tokens":1,"total_tokens":5}
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: GPT\n   litellm_params: {{model: openai/gpt-6.3-astra, api_base: http://{addr}/v1}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
    ));
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"GPT","max_tokens":32,"stream":false,
            "system":"stable reusable rules",
            "messages":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let reply: Value = response.json().await.unwrap();
    assert_eq!(reply["content"][0]["text"], "ok");
    let body = captured.lock().unwrap().take().unwrap();
    assert!(body.get("instructions").is_none(), "{body}");
    assert_eq!(body["input"][0]["role"], "developer", "{body}");
    assert_eq!(
        body["input"][0]["content"], "stable reusable rules",
        "{body}"
    );
    assert_eq!(body["input"][1]["role"], "user", "{body}");
    task.abort();
}

#[tokio::test]
async fn gpt_63_messages_bridge_observes_historical_system_item_order() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(None));
    let capture = captured.clone();
    let router = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            *capture.lock().unwrap() = Some(body);
            Json(json!({
                "id":"resp_order","object":"response","status":"completed",
                "model":"gpt-6.3-astra","output":[{
                    "id":"msg_order","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"ok","annotations":[]}]
                }],
                "usage":{"input_tokens":4,"output_tokens":1,"total_tokens":5}
            }))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: GPT\n   litellm_params: {{model: openai/gpt-6.3-astra, api_base: http://{addr}/v1}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
    ));
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"GPT","max_tokens":32,"stream":false,
            "system":"initial reusable instructions",
            "messages":[
                {"role":"user","content":"first"},
                {"role":"system","content":"historical system item"},
                {"role":"assistant","content":"answer"},
                {"role":"user","content":"next"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let _ = response.bytes().await.unwrap();
    let body = captured.lock().unwrap().take().unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 5);
    assert_eq!(input[0]["role"], "developer");
    assert_eq!(input[0]["content"], "initial reusable instructions");
    assert_eq!(input[1]["role"], "user");
    assert_eq!(input[2]["role"], "developer");
    assert_eq!(input[2]["content"], "historical system item");
    assert_eq!(input[3]["role"], "assistant");
    assert_eq!(input[4]["role"], "user");
    task.abort();
}
