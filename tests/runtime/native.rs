use super::*;
use axum::{Json, Router, http::Uri, response::IntoResponse};
use std::sync::atomic::{AtomicUsize, Ordering};
#[tokio::test]
async fn responses_tool_images_keep_consecutive_outputs_before_image_context() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router=Router::new().fallback(move|uri:Uri,Json(v):Json<Value>|{let tx=tx.clone();async move{
 tx.send((uri.path().to_owned(),v)).unwrap();
 Json(json!({"id":"chat-1","choices":[{"message":{"role":"assistant","content":"seen"},"finish_reason":"stop"}]}))
 }});
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo,api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/chat}}\n"
    ));
    let img = "data:image/png;base64,AQID";
    let v = json!({"model":"Demo","input":[{"type":"function_call","call_id":"a","name":"capture","arguments":"{}"},{"type":"function_call","call_id":"b","name":"read","arguments":"{}"},{"type":"function_call_output","call_id":"a","output":[{"type":"input_text","text":"capture"},{"type":"input_image","image_url":img,"detail":"high"}]},{"type":"function_call_output","call_id":"b","output":"done"},{"role":"user","content":"continue"}]});
    let result = s
        .http
        .post(format!("{}/v1/responses", s.base))
        .bearer_auth("client")
        .json(&v)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        result["output"][0]["content"][0]["text"], "seen",
        "{result}"
    );
    let (path, body) = rx.try_recv().unwrap();
    assert_eq!(path, "/v1/chat/completions");
    let messages = &body["messages"];
    assert_eq!(messages.as_array().unwrap().len(), 5, "{messages}");
    assert_eq!(messages[0]["tool_calls"].as_array().unwrap().len(), 2);
    assert_eq!(messages[1]["tool_call_id"], "a");
    assert_eq!(
        messages[1]["content"][0],
        json!({"type":"text","text":"capture"})
    );
    assert_eq!(messages[1]["content"][1]["text"], "Tool result a, image 1.");
    assert_eq!(messages[2]["tool_call_id"], "b");
    assert_eq!(messages[2]["content"], "done");
    assert_eq!(messages[3]["role"], "user");
    assert_eq!(messages[3]["content"][0], messages[1]["content"][1]);
    assert_eq!(
        messages[3]["content"][1],
        json!({"type":"image_url","image_url":{"url":img,"detail":"high"}})
    );
    assert_eq!(messages[4]["content"], "continue");
    assert_eq!(messages.to_string().matches(img).count(), 1);
    task.abort();
}

#[tokio::test]
async fn deepseek_messages_replay_missing_thinking_block_once() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let router = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let call = seen.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"type":"invalid_request_error","message":"content[].thinking must be passed back to the API"}})),
                ).into_response();
            }
            assert_eq!(body["messages"][1]["content"][0]["type"], "thinking");
            Json(json!({"id":"msg-repaired","type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Deep\n   litellm_params: {{model: deepseek-v4,api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: anthropic, provider: deepseek}}\nproviders:\n  deepseek: {{api_base: http://{addr}}}\n"
    ));
    let response: Value = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Deep","max_tokens":64,"messages":[{"role":"user","content":"list files"},{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"shell","input":{}}]}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(response["content"][0]["text"], "ok", "{response}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn thinking_repair_is_scoped_to_session_and_route_and_preserves_400_fallbacks() {
    use axum::http::StatusCode;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            let model = body["model"].as_str().unwrap();
            let repaired = body["messages"][1]["content"][0]["type"] == "thinking";
            tx.send(repaired).unwrap();
            let action = body["messages"][0]["content"].as_str().unwrap();
            let refusal = match action {
                "invalid" => Some("invalid_parameter"),
                "large" if model != "long" => Some("context_length_exceeded"),
                "reject" => Some("content[].thinking"),
                "learn" if !repaired => Some("thinking must be passed back"),
                "fallback" if model != "long" && !repaired => Some("content[].thinking"),
                "fallback" if model != "long" => Some("context_length_exceeded"),
                _ => None,
            };
            if let Some(reason) = refusal {
                return (
                    StatusCode::BAD_REQUEST,
                    [("x-request-id", "sample")],
                    Json(json!({"error":{"code":reason,"message":reason}})),
                )
                    .into_response();
            }
            Json(json!({"id":"answer","content":[{"type":"text","text":model}]})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let routes = ["primary","other","long"].map(|name| {
        let model = if name == "long" {"long"} else {"deepseek-v4"};
        json!({"model_name":name, "litellm_params":{"model":model,"api_base":format!("http://{addr}/{name}")},
            "model_info":{"upstream_protocol_mode":"fixed","upstream_url_surface":"anthropic"}})
    });
    let config = json!({"general_settings":{"master_key":"client"},"router_settings":{"context_window_fallbacks":[{"primary":["long"]}]},"model_list":routes});
    let server = Server::start(&config.to_string());
    for (model, session, action, code, expected) in [
        ("primary", "a", "learn", 200, vec![false, true]),
        ("primary", "a", "learn", 200, vec![true]),
        ("other", "a", "learn", 200, vec![false, true]),
        ("primary", "b", "reject", 400, vec![false, true]),
        ("primary", "b", "reject", 400, vec![false]),
        ("primary", "c", "invalid", 400, vec![false]),
        ("primary", "c", "large", 200, vec![false, false]),
        ("primary", "c", "fallback", 200, vec![false, true, false]),
    ] {
        let response = server.http.post(format!("{}/v1/messages",server.base)).bearer_auth("client").json(&json!({"model":model,"max_tokens":16,"client_metadata":{"session_id":session},"messages":[{"role":"user","content":action},{"role":"assistant","content":[{"type":"tool_use","id":"tool1","name":"sample","input":{}}]}]})).send().await.unwrap();
        assert_eq!(response.status(), code, "{session} {action}");
        if code == 400 {
            assert_eq!(response.headers()["x-request-id"], "sample");
        }
        let answer = response.json::<Value>().await.unwrap();
        if matches!(action, "large" | "fallback") {
            assert_eq!(answer["content"][0]["text"], "long");
        }
        if action == "invalid" {
            assert_eq!(answer["error"]["code"], "invalid_parameter");
        }
        for repaired in expected {
            assert_eq!(rx.try_recv().unwrap(), repaired, "{session} {action}");
        }
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}

#[tokio::test]
async fn custom_tools_round_trip_through_chat_and_messages() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let patch = "*** Begin Patch\n*** Update File: 甲.rs\n@@\n-旧\n+\"新\\路径😀\"\n*** Update File: b.rs\n@@\n+x\n*** End Patch";
    let expected = patch.to_owned();
    let router = Router::new().fallback(move |uri: Uri, Json(v): Json<Value>| {
        let tx = tx.clone();
        let patch = expected.clone();
        async move {
            let is_messages = uri.path().ends_with("messages");
            tx.send((uri.path().to_owned(), v.clone())).unwrap();
            if is_messages && v["stream"] == true {
                let frames = [
                    json!({"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"apply_patch","input":{}}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":json!({"input":patch}).to_string()}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}),
                    json!({"type":"message_stop"}),
                ];
                let body = frames.into_iter().map(|v| format!("data: {v}\n\n")).collect::<String>();
                return ([("content-type", "text/event-stream")], body);
            }
            if v["stream"] == true {
                let arguments = json!({"extra":1,"input":patch}).to_string().replace("😀", "\\ud83d\\ude00");
                let mut frames = vec![json!({"choices":[{"delta":{"tool_calls":[{"index":0}]}}]}), json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_","function":{"name":"apply_"}}]}}]}), json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"1","function":{"name":"patch"}}]}}]})];
                let chars: Vec<char> = arguments.chars().collect();
                for chunk in chars.chunks(5) {
                    let fragment: String = chunk.iter().collect();
                    frames.push(json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":fragment}}]}}]}));
                }
                frames.push(json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}));
                let body = frames.into_iter().map(|v| format!("data: {v}\n\n")).collect::<String>() + "data: [DONE]\n\n";
                return ([("content-type", "text/event-stream")], body);
            }
            let body = if is_messages {
                json!({"id":"m1","type":"message","role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"apply_patch","input":{"input":patch}}],"stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":1}})
            } else {
                json!({"id":"c1","choices":[{"message":{"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"apply_patch","arguments":json!({"input":patch}).to_string()}}]},"finish_reason":"tool_calls"}]})
            };
            ([("content-type", "application/json")], body.to_string())
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for surface in ["openai/chat", "anthropic"] {
        let server = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo,api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: {surface}}}\n"
        ));
        let request = json!({"model":"Demo","tools":[{"type":"namespace","name":"functions","tools":[{"type":"custom","name":"apply_patch","format":{"type":"text"}}]}],"tool_choice":{"type":"custom","name":"apply_patch"},"input":[{"type":"custom_tool_call","call_id":"prior","name":"apply_patch","input":patch},{"type":"custom_tool_call_output","call_id":"prior","output":"ok"}]});
        let response: Value = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let item = &response["output"][0];
        assert_eq!(item["type"], "custom_tool_call", "{response}");
        assert_eq!(item["namespace"], "functions");
        assert_eq!(item["call_id"], "call_1");
        assert!(item["id"].as_str().unwrap().starts_with("ctc_"));
        assert_eq!(item["input"], patch);
        let (_, body) = rx.try_recv().unwrap();
        assert!(body["tools"][0].get("namespace").is_none(), "{body}");
        assert!(body.to_string().contains("apply_patch"));
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
        if surface == "openai/chat" {
            assert_eq!(body["tool_choice"]["function"]["name"], "apply_patch");
            assert_eq!(body["messages"][0]["tool_calls"][0]["id"], "prior");
            assert_eq!(
                serde_json::from_str::<Value>(
                    body["messages"][0]["tool_calls"][0]["function"]["arguments"]
                        .as_str()
                        .unwrap()
                )
                .unwrap()["input"],
                patch
            );
            let mut streaming = request.clone();
            streaming["stream"] = true.into();
            let text = server
                .http
                .post(format!("{}/v1/responses", server.base))
                .bearer_auth("client")
                .json(&streaming)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            let _ = rx.try_recv().unwrap();
            let events: Vec<Value> = text
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter_map(|data| serde_json::from_str(data).ok())
                .collect();
            let added = events
                .iter()
                .find(|v| v["type"] == "response.output_item.added")
                .unwrap();
            assert_eq!(added["item"]["type"], "custom_tool_call", "{text}");
            let joined = events
                .iter()
                .filter(|v| v["type"] == "response.custom_tool_call_input.delta")
                .map(|v| v["delta"].as_str().unwrap())
                .collect::<String>();
            assert_eq!(joined, patch, "{text}");
            let done = events
                .iter()
                .find(|v| v["type"] == "response.output_item.done")
                .unwrap();
            assert_eq!(done["item"]["input"], patch);
            assert_eq!(done["item"]["call_id"], "call_1");
            let input_done = events
                .iter()
                .find(|v| v["type"] == "response.custom_tool_call_input.done")
                .unwrap();
            assert_eq!(input_done["input"], patch);
            let completed = events
                .iter()
                .find(|v| v["type"] == "response.completed")
                .unwrap();
            assert_eq!(completed["response"]["output"][0], done["item"]);
        } else {
            assert_eq!(body["tool_choice"]["name"], "apply_patch", "{body}");
        }
    }
    task.abort();
}
