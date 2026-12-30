use super::Server;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::StatusCode,
    response::IntoResponse,
    routing::post,
};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{Arc, Mutex},
};

fn route_trace_records(server: &Server) -> Vec<Value> {
    fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

#[tokio::test]
async fn claude_messages_cache_prefix_and_keep_client_breakpoints() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                Json(json!({
                    "id":"msg_test", "type":"message", "role":"assistant",
                    "model":"claude-opus-5-5", "content":[{"type":"text","text":"ok"}],
                    "stop_reason":"end_turn", "usage":{"input_tokens":2,"output_tokens":1}
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Cached\n   litellm_params: {{model: anthropic/claude-opus-5-5, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n - model_name: Disabled\n   litellm_params: {{model: anthropic/claude-opus-5-5, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: anthropic, upstream_protocol_mode: fixed, supports_prompt_caching: false}}\n"
    );
    let server = Server::start(&raw);
    let mark = json!({"type":"ephemeral"});
    let custom = json!({"type":"ephemeral","ttl":"1h"});
    for (path, body) in [
        (
            "responses",
            json!({"model":"Cached","input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}]}),
        ),
        (
            "responses",
            json!({"model":"Cached","instructions":"prefix","input":"hi"}),
        ),
        (
            "chat/completions",
            json!({"model":"Cached","messages":[{"role":"system","content":"prefix"},{"role":"user","content":[{"type":"text","text":"hi","cache_control":custom}]}]}),
        ),
        (
            "messages",
            json!({"model":"Cached","max_tokens":16,"system":"prefix","messages":[{"role":"user","content":"q"},{"role":"assistant","content":"a"},{"role":"user","content":"hi"}]}),
        ),
        (
            "responses",
            json!({"model":"Disabled","instructions":"prefix","input":"hi"}),
        ),
        (
            "chat/completions",
            json!({"model":"Cached","messages":[{"role":"system","content":"prefix"},{"role":"user","content":"hi","cache_control":custom}]}),
        ),
        (
            "chat/completions",
            json!({"model":"Cached","tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}},"cache_control":custom}],"messages":[{"role":"user","content":"hi"}]}),
        ),
        (
            "messages",
            json!({"model":"Cached","max_tokens":16,"system":"x-anthropic-billing-header: cc_version=2; cc_is_subagent=true;","messages":[{"role":"user","content":"hi"}]}),
        ),
    ] {
        let response = server
            .http
            .post(format!("{}/v1/{path}", server.base))
            .header("user-agent", "claude-cli/2")
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, 200, "{path} {text}");
        assert!(text.contains("ok"), "{path} {text}");
    }
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 8, "{bodies:#?}");
    for (index, count) in [1, 2, 1, 2, 0, 1, 1, 0].into_iter().enumerate() {
        assert_eq!(
            bodies[index]
                .to_string()
                .matches("\"cache_control\"")
                .count(),
            count,
            "{}",
            bodies[index]
        );
    }
    assert_eq!(
        bodies[0]["messages"][0]["content"][0]["cache_control"],
        mark
    );
    assert_eq!(bodies[1]["system"][0]["cache_control"], mark);
    assert_eq!(
        bodies[1]["messages"][0]["content"][0]["cache_control"],
        mark
    );
    assert_eq!(
        bodies[2]["messages"][0]["content"][0]["cache_control"],
        custom
    );
    assert_eq!(bodies[3]["system"][0]["cache_control"], mark);
    assert_eq!(
        bodies[5]["messages"][0]["content"][0]["cache_control"],
        custom
    );
    assert_eq!(bodies[6]["tools"][0]["cache_control"], custom);
    assert_eq!(
        bodies[3]["messages"][2]["content"][0]["cache_control"],
        mark
    );
    task.abort();
}

#[tokio::test]
async fn responses_chat_bridge_flattens_client_tools_and_history() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                Json(json!({
                    "id":"chat-1",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Bridge",
            "max_output_tokens":1234,
            "instructions":"base rules",
            "input":[
                {"role":"user","content":"go"},
                {"type":"tool_search_output","tools":[{"type":"function","name":"deferred","parameters":{"type":"object","properties":{"x":{"type":"string","enum":[]}}}}]},
                {"type":"message","role":"assistant","content":" "}
            ],
            "tools":[
                {"type":"namespace","name":"functions","tools":[
                    {"type":"function","name":"exec_command","parameters":{"type":"object","properties":{"cmd":{"type":"string"}}}},
                    {"type":"custom","name":"apply_patch"}
                ]},
                {"type":"tool_search"},
                {"type":"web_search"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    let names: Vec<_> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"exec_command"), "{names:?}");
    assert!(names.contains(&"apply_patch"), "{names:?}");
    assert!(names.contains(&"deferred"), "{names:?}");
    assert!(!names.contains(&"web_search"), "{names:?}");
    assert_eq!(body["max_completion_tokens"], 1234);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(body["messages"][0]["role"], "system");
    let instructions = body["messages"][0]["content"].as_str().unwrap();
    assert!(instructions.contains("base rules"));
    assert!(instructions.contains("previous tool_search result"));
    assert_eq!(body["messages"].as_array().unwrap().len(), 2, "{body}");
    assert_eq!(body["messages"][1]["content"], "go");
    let traces = route_trace_records(&server);
    let start = traces
        .iter()
        .find(|row| row["event"] == "responses_chat_bridge_preemptive_start")
        .expect("missing responses_chat_bridge_preemptive_start trace");
    assert_eq!(start["preemptive_reason"], "responses_endpoint_unsupported");
    assert_eq!(start["deployment_id"], "route-0");
    task.abort();
}

#[tokio::test]
async fn responses_chat_bridge_sanitizes_custom_history_and_parallel_barriers() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                Json(json!({
                    "id":"chat-1",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let source = "text(await tools.exec_command({\"cmd\":\"pwd\"}));";
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Bridge",
            "input":[
                {"type":"message","role":"user","content":"go"},
                {"type":"custom_tool_call","id":"ctc_exec","call_id":"call_exec","name":"exec_command","input":source,"status":"completed"},
                {"type":"custom_tool_call_output","id":"ctco_exec","call_id":"call_exec","output":"ok"},
                {"type":"function_call","id":"fc_first","call_id":"call_first","name":"view_image","arguments":"{}"},
                {"type":"function_call","id":"fc_second","call_id":"call_second","name":"view_image","arguments":"{}"},
                {"type":"function_call_output","id":"fco_first","call_id":"call_first","output":"first"},
                {"type":"message","role":"developer","content":[{"type":"input_text","text":"resize notice"}]},
                {"type":"function_call_output","id":"fco_second","call_id":"call_second","output":"second"}
            ],
            "tools":[{"type":"function","name":"exec_command","parameters":{"type":"object"}},{"type":"function","name":"view_image","parameters":{"type":"object"}}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    let roles: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        [
            "user",
            "assistant",
            "tool",
            "assistant",
            "tool",
            "tool",
            "developer"
        ],
        "{body}"
    );
    let custom_call = &body["messages"][1]["tool_calls"][0];
    assert_eq!(custom_call["id"], "call_exec");
    assert_eq!(custom_call["function"]["name"], "exec_command");
    assert_eq!(
        serde_json::from_str::<Value>(custom_call["function"]["arguments"].as_str().unwrap())
            .unwrap(),
        json!({"input": source})
    );
    assert_eq!(
        body["messages"][3]["tool_calls"].as_array().unwrap().len(),
        2
    );
    assert_eq!(body["messages"][4]["tool_call_id"], "call_first");
    assert_eq!(body["messages"][5]["tool_call_id"], "call_second");
    assert!(body.get("litellm_metadata").is_none());
    task.abort();
}

#[tokio::test]
async fn hosted_web_search_refusal_falls_back_to_chat_on_the_same_route() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri, body: Bytes| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            capture.lock().unwrap().push((path.clone(), value));
            if path.ends_with("/responses") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"web_search is not supported","type":"invalid_request_error"}})),
                )
                    .into_response();
            }
            Json(json!({
                "id":"chat-1",
                "choices":[{"index":0,"message":{"role":"assistant","content":"found"},"finish_reason":"stop"}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fallback, supported_upstream_url_surfaces: [openai/responses, openai/chat]}}\n"
    );
    let server = Server::start(&raw);
    let send = || {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model":"Bridge",
                "input":"find it",
                "tools":[
                    {"type":"web_search"},
                    {"type":"function","name":"lookup","parameters":{"type":"object"}}
                ]
            }))
            .send()
    };
    let response = send().await.unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    {
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].0.ends_with("/responses"));
        assert!(calls[1].0.ends_with("/chat/completions"));
        assert!(
            calls[1].1["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["type"] == "function")
        );
        assert_eq!(calls[1].1["tools"][0]["function"]["name"], "lookup");
    }
    let response = send().await.unwrap();
    assert_eq!(response.status(), 200);
    let calls = seen.lock().unwrap();
    assert_eq!(calls.last().unwrap().0, "/v1/chat/completions");
    assert_eq!(calls.len(), 3);
    drop(calls);
    let traces = route_trace_records(&server);
    assert!(
        traces
            .iter()
            .any(|row| row["event"] == "responses_chat_bridge_native_web_search_fallback_start")
    );
    let preemptive = traces
        .iter()
        .find(|row| row["event"] == "responses_chat_bridge_preemptive_start")
        .expect("missing cached hosted-web-search preemptive trace");
    assert_eq!(
        preemptive["preemptive_reason"],
        "responses_endpoint_unsupported"
    );
    task.abort();
}

#[tokio::test]
async fn codex_client_tools_use_the_same_surface_responses_tool_adapter() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                Json(json!({
                    "id":"resp-1",
                    "object":"response",
                    "status":"completed",
                    "output":[
                        {"id":"fc_1","type":"function_call","call_id":"call-exec","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}"},
                        {"id":"fc_2","type":"function_call","call_id":"call-patch","name":"apply_patch","arguments":"{\"input\":\"*** Begin Patch\\n*** End Patch\"}"}
                    ]
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("x-codex-turn-metadata", "{}")
        .json(&json!({
            "model":"Native",
            "input":[{"role":"user","content":"run"}],
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"exec_command","parameters":{"type":"object"}},
                {"type":"custom","name":"apply_patch"}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.unwrap();
    let captured = seen.lock().unwrap();
    assert_eq!(captured.len(), 1);
    let tools: &Vec<Value> = captured[0]["tools"].as_array().unwrap();
    assert!(tools.iter().all(|tool| tool["type"] == "function"));
    assert_eq!(tools[0]["name"], "exec_command");
    assert_eq!(tools[1]["name"], "apply_patch");
    assert_eq!(captured[0]["parallel_tool_calls"], false);
    assert_eq!(answer["output"][0]["namespace"], "functions");
    assert_eq!(answer["output"][1]["type"], "custom_tool_call");
    assert_eq!(
        answer["output"][1]["input"],
        "*** Begin Patch\n*** End Patch"
    );
    let traces = route_trace_records(&server);
    let start = traces
        .iter()
        .find(|row| row["event"] == "responses_tool_adapter_start")
        .expect("missing responses_tool_adapter_start trace");
    assert_eq!(
        start["preemptive_reason"],
        "client_tools_need_responses_tool_adapter"
    );
    assert_eq!(start["model_group"], "Native");
    task.abort();
}

#[tokio::test]
async fn bridged_tool_search_finishes_once_with_the_complete_arguments() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let frames = [
                json!({"index":0,"id":"call_docs","type":"function","function":{"name":"tool_search","arguments":"{\"query\":\"do"}}),
                json!({"index":0,"function":{"arguments":"cs\"}"}}),
            ];
            let mut body = String::new();
            for frame in frames {
                let chunk = json!({"id":"chatcmpl-docs","choices":[{"index":0,"delta":{"tool_calls":[frame]},"finish_reason":null}]});
                body.push_str(&format!("data: {chunk}\n\n"));
            }
            body.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n");
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], body)
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    ));
    let response = server.http.post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Bridge","stream":true,"input":"find docs","tools":[{"type":"tool_search","execution":"client"}]}))
        .send().await.unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let events: Vec<Value> = body
        .lines()
        .filter_map(|s| s.strip_prefix("data: "))
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect();
    let calls: Vec<_> = events
        .iter()
        .filter(|e| e["item"]["type"] == "tool_search_call")
        .collect();
    assert_eq!(calls.len(), 2, "{body}");
    assert_eq!(calls[0]["type"], "response.output_item.added");
    assert_eq!(calls[1]["type"], "response.output_item.done");
    assert_eq!(calls[0]["output_index"], calls[1]["output_index"]);
    assert_eq!(calls[0]["item"]["id"], calls[1]["item"]["id"]);
    let item = &calls[1]["item"];
    assert_eq!(item["status"], "completed");
    assert_eq!(item["call_id"], "call_docs");
    assert_eq!(item["arguments"], json!({"query":"docs"}));
    let terminal = events.last().unwrap();
    assert_eq!(terminal["type"], "response.completed");
    assert_eq!(terminal["response"]["output"], json!([item]));
    task.abort();
}

#[tokio::test]
async fn streaming_codex_tools_adapter_restores_the_namespace_on_the_response() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                let item = json!({"id":"fc_1","type":"function_call","call_id":"call-exec","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}","status":"completed"});
                let events = [
                    json!({"type":"response.created","response":{"id":"resp-1","object":"response","status":"in_progress","output":[]}}),
                    json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call-exec","name":"exec_command","arguments":""}}),
                    json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"cmd\":\"pwd\"}"}),
                    json!({"type":"response.output_item.done","output_index":0,"item":item}),
                    json!({"type":"response.completed","response":{"id":"resp-1","status":"completed","output":[item]}}),
                ];
                let mut text = String::new();
                for event in events {
                    text.push_str(&format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()));
                }
                ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text)
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("x-codex-turn-metadata", "{}")
        .json(&json!({
            "model":"Native",
            "stream":true,
            "input":[{"role":"user","content":"run"}],
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"exec_command","parameters":{"type":"object"}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("response.output_item.added"), "{body}");
    assert!(body.contains("\"namespace\":\"functions\""), "{body}");
    let captured = seen.lock().unwrap();
    assert_eq!(captured[0]["tools"][0]["name"], "exec_command");
    assert!(captured[0]["tools"][0].get("namespace").is_none());
    task.abort();
}

#[tokio::test]
async fn native_client_tool_refusal_retries_with_the_same_surface_adapter() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let first = capture.lock().unwrap().is_empty();
                capture.lock().unwrap().push(body);
                if first {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":"Invalid tool type 'namespace': supported values are function."}})),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({"id":"resp-2","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"adapted"}]}]})),
                )
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Native",
            "input":"use a local tool",
            "tools":[{"type":"namespace","name":"local_tools","tools":[{"type":"function","name":"read_item","parameters":{"type":"object"}}]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["tools"][0]["type"], "namespace", "{calls:#?}");
    assert_eq!(calls[1]["tools"][0]["type"], "function");
    assert_eq!(calls[1]["tools"][0]["name"], "read_item");
    assert_eq!(calls[1]["parallel_tool_calls"], false);
    task.abort();
}

#[tokio::test]
async fn responses_schema_refusal_retries_the_same_route_over_chat() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri, body: Bytes| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let first = capture.lock().unwrap().is_empty();
            capture.lock().unwrap().push((path.clone(), value));
            if path.ends_with("/responses") && first {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{
                        "code":"invalid_prompt",
                        "message":"Invalid Responses API request: invalid_union at tools.0.type"
                    }})),
                )
                    .into_response();
            }
            Json(json!({
                "id":"chat-1",
                "choices":[{"index":0,"message":{"role":"assistant","content":"bridged"},"finish_reason":"stop"}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fallback, supported_upstream_url_surfaces: [openai/responses, openai/chat]}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Bridge","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].0.ends_with("/responses"));
    assert!(calls[1].0.ends_with("/chat/completions"));
    assert!(
        calls[1].1["messages"][0]["content"]
            .to_string()
            .contains("hello"),
        "{calls:?}"
    );
    let traces = route_trace_records(&server);
    let retry = traces
        .iter()
        .find(|row| row["event"] == "responses_chat_bridge_retry_start")
        .expect("missing responses_chat_bridge_retry_start trace");
    assert_eq!(retry["reason"], "responses_schema_unsupported");
    assert_eq!(retry["model_group"], "Bridge");
    assert_eq!(retry["deployment_id"], "route-0");
    assert!(retry.get("route_key").is_some());
    assert_eq!(retry["retry_tool_types"], json!([]));
    assert_eq!(retry["retry_tool_names"], json!([]));
    assert_eq!(retry["retry_has_web_search_options"], false);
    task.abort();
}

#[tokio::test]
async fn empty_chat_bridge_response_retries_once_with_the_original_instruction() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let first = capture.lock().unwrap().is_empty();
                capture.lock().unwrap().push(body);
                if first {
                    return Json(json!({
                        "id":"chat-empty",
                        "choices":[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"stop"}]
                    }));
                }
                Json(json!({
                    "id":"chat-2",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"answered"},"finish_reason":"stop"}]
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Bridge","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.unwrap();
    assert_eq!(answer["output"][0]["content"][0]["text"], "answered");
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let instruction = calls[1]["messages"][0]["content"].as_str().unwrap();
    assert!(instruction.contains("previous bridged chat response was empty"));
    task.abort();
}

#[tokio::test]
async fn a_second_empty_chat_bridge_response_fails_with_503() {
    let seen = Arc::new(Mutex::new(0usize));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let capture = capture.clone();
            async move {
                *capture.lock().unwrap() += 1;
                Json(json!({
                    "id":"chat-empty",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"   "},"finish_reason":"stop"}]
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Bridge","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    let body: Value = response.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("after retry")
    );
    assert_eq!(*seen.lock().unwrap(), 2);
    task.abort();
}

#[tokio::test]
async fn a_second_empty_chat_bridge_response_fails_over_to_a_sibling_route() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: axum::http::HeaderMap, Json(_body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let model = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                capture.lock().unwrap().push(model.clone());
                if model == "Bearer empty-key" {
                    Json(json!({
                        "id":"chat-empty",
                        "choices":[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"stop"}]
                    }))
                } else {
                    Json(json!({
                        "id":"chat-sibling",
                        "choices":[{"index":0,"message":{"role":"assistant","content":"sibling answered"},"finish_reason":"stop"}]
                    }))
                }
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/empty, api_key: empty-key, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, order: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Bridge\n   litellm_params: {{model: openai/sibling, api_key: sibling-key, api_base: http://{addr}}}\n   model_info: {{id: b2c3d4e5, order: 2, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Bridge","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.unwrap();
    assert_eq!(
        answer["output"][0]["content"][0]["text"],
        "sibling answered"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["Bearer empty-key", "Bearer empty-key", "Bearer sibling-key"]
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["Bearer empty-key", "Bearer empty-key", "Bearer sibling-key"]
    );
    let traces = route_trace_records(&server);
    let failover = traces
        .iter()
        .find(|row| row["event"] == "deployment_failover_marked")
        .expect("missing failed-deployment trace");
    assert_eq!(failover["deployment_id"], "a1b2c3d4");
    task.abort();
}

#[tokio::test]
async fn a_generic_parameter_combination_after_forced_choice_retry_uses_the_tool_adapter() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let call = {
                    let mut seen = capture.lock().unwrap();
                    seen.push(body);
                    seen.len()
                };
                if call < 3 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":"请求参数组合无效"}})),
                    )
                        .into_response();
                }
                Json(json!({
                    "id":"resp-adapted",
                    "status":"completed",
                    "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"adapted"}]}]
                }))
                .into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Native",
            "input":"use a tool",
            "tool_choice":"required",
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"read_item","parameters":{"type":"object"}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["tool_choice"], "required");
    assert_eq!(calls[1]["tool_choice"], "auto");
    assert_eq!(calls[2]["tools"][0]["type"], "function");
    assert_eq!(calls[2]["tools"][0]["name"], "read_item");
    task.abort();
}

#[tokio::test]
async fn compaction_namespaced_tool_refusal_retries_with_flat_tools_and_keeps_the_input() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                if body["input"].as_array().is_some_and(|items| {
                    items.iter().any(|item| {
                        item["id"] == "young-router-compaction-capability-probe"
                    })
                }) {
                    return Json(json!({
                        "id":"resp-compaction-probe",
                        "status":"completed",
                        "output":[{"type":"compaction","encrypted_content":"opaque-probe"}]
                    }))
                    .into_response();
                }
                let first = capture.lock().unwrap().is_empty();
                capture.lock().unwrap().push(body);
                if first {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":"currently custom tools are not allowed inside a namespace"}})),
                    )
                        .into_response();
                }
                Json(json!({"id":"resp-compact","status":"completed","output":[]}))
                    .into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, supports_responses_client_tools: true, supports_responses_function_tools: true}}\n"
    );
    let server = Server::start(&raw);
    let signed = json!({"type":"message","role":"user","content":"signed-prefix"});
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Native",
            "input":[
                {"type":"compaction_trigger"},
                signed.clone(),
                {"type":"additional_tools","tools":[{"type":"function","name":"extra","parameters":{"type":"object"}}]}
            ],
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"exec_command","parameters":{"type":"object"}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["tools"][0]["type"], "namespace", "{calls:#?}");
    assert_eq!(calls[1]["tools"][0]["type"], "function");
    assert_eq!(calls[1]["tools"][0]["name"], "exec_command");
    assert_eq!(calls[1]["input"][1], signed);
    assert!(calls[1]["input"].as_array().unwrap().len() <= 2);
    task.abort();
}

#[tokio::test]
async fn image_generation_tool_request_skips_chat_bridge_empty_retry() {
    let calls = Arc::new(Mutex::new(0usize));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let capture = capture.clone();
            async move {
                *capture.lock().unwrap() += 1;
                Json(json!({
                    "id":"chat-empty-image",
                    "choices":[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"stop"}]
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Bridge",
            "input":"draw a cat",
            "tools":[{"type":"image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["output"][0]["content"][0]["text"], "");
    assert_eq!(*calls.lock().unwrap(), 1);
    task.abort();
}

#[tokio::test]
async fn responses_tool_adapter_schema_refusal_retries_as_adapter_chat_bridge() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri, body: Bytes| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            capture.lock().unwrap().push((path.clone(), value));
            if path.ends_with("/responses") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{
                        "code":"invalid_prompt",
                        "message":"Invalid Responses API request: invalid_union at tools.0.type"
                    }})),
                )
                    .into_response();
            }
            Json(json!({
                "id":"chat-last-resort",
                "choices":[{"index":0,"message":{"role":"assistant","content":"bridged after adapter"},"finish_reason":"stop"}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fallback, supported_upstream_url_surfaces: [openai/responses, openai/chat], supports_responses_client_tools: false, supports_responses_function_tools: true}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Native",
            "input":"use a namespaced tool",
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"read_item","parameters":{"type":"object"}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].0.ends_with("/responses"));
    assert!(calls[1].0.ends_with("/chat/completions"));
    assert_eq!(calls[0].1["tools"][0]["type"], "function");
    drop(calls);
    let traces = route_trace_records(&server);
    assert!(traces.iter().any(|row| {
        row["event"] == "responses_tool_adapter_start"
            && row["preemptive_reason"] == "client_tools_need_responses_tool_adapter"
    }));
    let retry = traces
        .iter()
        .find(|row| row["event"] == "responses_tool_adapter_chat_retry_start")
        .expect("missing responses_tool_adapter_chat_retry_start trace");
    assert_eq!(retry["reason"], "responses_schema_unsupported");
    assert!(retry.get("route_key").is_some());
    assert_eq!(retry["retry_tool_types"], json!(["function"]));
    assert_eq!(retry["retry_tool_names"], json!(["read_item"]));
    assert_eq!(retry["retry_has_web_search_options"], false);
    task.abort();
}

#[tokio::test]
async fn hosted_computer_chat_only_route_returns_explicit_unavailable_response() {
    let calls = Arc::new(Mutex::new(0usize));
    let captured = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let captured = captured.clone();
            async move {
                *captured.lock().unwrap() += 1;
                Json(json!({
                    "id":"chat-1",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"ordinary answer"},"finish_reason":"stop"}]
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: ChatOnly\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"ChatOnly",
            "input":"open the browser",
            "tools":[{"type":"computer"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["output_text"],
        "hosted computer use is unavailable for this route."
    );
    assert_eq!(body["status"], "completed");
    assert_eq!(*calls.lock().unwrap(), 0);
    let streamed = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"ChatOnly",
            "stream":true,
            "input":"open the browser",
            "tools":[{"type":"computer"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(streamed.status(), 200);
    let stream_body = streamed.text().await.unwrap();
    assert!(stream_body.contains("response.created"), "{stream_body}");
    assert!(stream_body.contains("hosted computer use is unavailable for this route."));
    assert!(stream_body.contains("response.completed"), "{stream_body}");
    assert_eq!(*calls.lock().unwrap(), 0);
    task.abort();
}

#[tokio::test]
async fn hosted_computer_native_refusal_returns_explicit_message_without_chat_retry() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |uri: axum::http::Uri, _body: Bytes| {
        let captured = captured.clone();
        async move {
            captured.lock().unwrap().push(uri.path().to_owned());
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"Invalid Responses API request: invalid_union computer tool unsupported"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fallback, supported_upstream_url_surfaces: [openai/responses, openai/chat]}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Native",
            "input":"open the browser",
            "tools":[{"type":"computer"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["output"][0]["content"][0]["text"],
        "hosted computer use is unavailable for this route."
    );
    let paths = calls.lock().unwrap();
    assert_eq!(paths.len(), 1);
    assert!(paths[0].ends_with("/responses"));
    task.abort();
}

#[tokio::test]
async fn hosted_computer_with_client_executor_still_uses_the_chat_bridge() {
    let calls = Arc::new(Mutex::new(0usize));
    let captured = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let captured = captured.clone();
            async move {
                *captured.lock().unwrap() += 1;
                Json(json!({
                    "id":"chat-1",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"bridged answer"},"finish_reason":"stop"}]
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: ChatOnly\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"ChatOnly",
            "input":"use the computer",
            "tools":[
                {"type":"computer"},
                {"type":"namespace","name":"mcp__cua_repl","tools":[{"type":"function","name":"js","parameters":{"type":"object"}}]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["output"][0]["content"][0]["text"], "bridged answer");
    assert_eq!(*calls.lock().unwrap(), 1);
    task.abort();
}

#[tokio::test]
async fn responses_chat_bridge_retry_failure_records_the_retry_error_trace() {
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let capture = paths.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri, _body: Bytes| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            capture.lock().unwrap().push(path.clone());
            if path.ends_with("/responses") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"code":"invalid_prompt","message":"Invalid Responses API request: invalid_union at tools.0.type"}})),
                )
                    .into_response();
            }
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"chat bridge rejected the request"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fallback, supported_upstream_url_surfaces: [openai/responses, openai/chat]}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Bridge","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    {
        let paths = paths.lock().unwrap();
        assert_eq!(paths.len(), 2, "{paths:?}");
        assert!(paths[0].ends_with("/responses"));
        assert!(paths[1].ends_with("/chat/completions"));
    }
    let traces = route_trace_records(&server);
    let error = traces
        .iter()
        .find(|row| row["event"] == "responses_chat_bridge_retry_error")
        .expect("missing responses_chat_bridge_retry_error trace");
    assert_eq!(error["deployment_id"], "route-0");
    assert_eq!(error["status_code"], 400);
    task.abort();
}

#[tokio::test]
async fn responses_chat_bridge_preemptive_failure_records_the_preemptive_error_trace() {
    let calls = Arc::new(Mutex::new(0usize));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let capture = capture.clone();
            async move {
                *capture.lock().unwrap() += 1;
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"chat-only request rejected"}})),
                )
                    .into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: ChatOnly\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"ChatOnly","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(*calls.lock().unwrap(), 1);
    let traces = route_trace_records(&server);
    let error = traces
        .iter()
        .find(|row| row["event"] == "responses_chat_bridge_preemptive_error")
        .expect("missing responses_chat_bridge_preemptive_error trace");
    assert_eq!(error["deployment_id"], "route-0");
    assert_eq!(error["status_code"], 400);
    task.abort();
}

#[tokio::test]
async fn responses_tool_adapter_failure_records_the_adapter_error_trace() {
    let calls = Arc::new(Mutex::new(0usize));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(_body): Json<Value>| {
            let capture = capture.clone();
            async move {
                *capture.lock().unwrap() += 1;
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"adapted request rejected"}})),
                )
                    .into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, supports_responses_client_tools: false, supports_responses_function_tools: true}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Native",
            "input":"use a tool",
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"read_item","parameters":{"type":"object"}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(*calls.lock().unwrap(), 1);
    let traces = route_trace_records(&server);
    let error = traces
        .iter()
        .find(|row| row["event"] == "responses_tool_adapter_error")
        .expect("missing responses_tool_adapter_error trace");
    assert_eq!(error["deployment_id"], "route-0");
    assert_eq!(error["status_code"], 400);
    task.abort();
}

#[tokio::test]
async fn responses_tool_adapter_chat_retry_failure_records_the_adapter_chat_error_trace() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri, body: Bytes| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            capture.lock().unwrap().push((path.clone(), value));
            if path.ends_with("/responses") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"code":"invalid_prompt","message":"Invalid Responses API request: invalid_union at tools.0.type"}})),
                )
                    .into_response();
            }
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"adapter chat request rejected"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fallback, supported_upstream_url_surfaces: [openai/responses, openai/chat], supports_responses_client_tools: false, supports_responses_function_tools: true}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Native",
            "input":"use a namespaced tool",
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"read_item","parameters":{"type":"object"}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    {
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].0.ends_with("/responses"));
        assert!(calls[1].0.ends_with("/chat/completions"));
    }
    let traces = route_trace_records(&server);
    assert!(traces.iter().any(|row| {
        row["event"] == "responses_tool_adapter_chat_retry_start"
            && row["reason"] == "responses_schema_unsupported"
    }));
    let error = traces
        .iter()
        .find(|row| row["event"] == "responses_tool_adapter_chat_retry_error")
        .expect("missing responses_tool_adapter_chat_retry_error trace");
    assert_eq!(error["deployment_id"], "route-0");
    assert_eq!(error["status_code"], 400);
    task.abort();
}

#[tokio::test]
async fn responses_function_tool_schema_compat_retry_drops_explicit_false_strict_once() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let call = {
                    let mut seen = capture.lock().unwrap();
                    seen.push(body);
                    seen.len()
                };
                if call == 1 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":"invalid schema: strict is not supported"}})),
                    )
                        .into_response();
                }
                Json(json!({
                    "id":"resp-schema-retry",
                    "status":"completed",
                    "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
                }))
                .into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, supports_responses_client_tools: false, supports_responses_function_tools: true}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Native",
            "input":"use a tool",
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"read_item","strict":false,"parameters":{"type":"object","properties":{}}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2, "{calls:#?}");
    assert_eq!(calls[0]["tools"][0]["strict"], false);
    assert!(calls[1]["tools"][0].get("strict").is_none());
    assert_eq!(calls[1]["tools"][0]["name"], "read_item");
    drop(calls);
    let traces = route_trace_records(&server);
    assert!(traces.iter().any(|row| {
        row["event"] == "responses_function_tool_schema_compat_retry_start"
            && row["tool_types"] == json!(["function"])
    }));
    task.abort();
}

#[tokio::test]
async fn responses_stream_replaying_encrypted_reasoning_sets_the_reasoning_included_header() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                concat!(
                    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                ),
            )
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let body = json!({
        "model":"Bridge",
        "stream":true,
        "input":[
            {"role":"user","content":"go"},
            {"type":"reasoning","summary":[],"encrypted_content":"opaque-reasoning"}
        ]
    });

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("x-codex-turn-metadata", "{}")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("x-reasoning-included")
            .and_then(|value| value.to_str().ok()),
        Some("true")
    );
    let text = response.text().await.unwrap();
    assert!(text.contains("response.completed"), "{text}");
    let traces = route_trace_records(&server);
    assert!(traces.iter().any(|row| {
        row["event"] == "responses_reasoning_included_header" && row["applied"] == true
    }));

    // The same replayed history without Codex evidence must not claim the
    // upstream counted restored reasoning.
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers().get("x-reasoning-included").is_none());
    let _ = response.text().await.unwrap();

    // A Codex turn with no encrypted reasoning item has nothing restored.
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("x-codex-turn-metadata", "{}")
        .json(&json!({
            "model":"Bridge",
            "stream":true,
            "input":[{"role":"user","content":"go"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers().get("x-reasoning-included").is_none());
    let _ = response.text().await.unwrap();
    task.abort();
}

#[tokio::test]
async fn native_responses_stream_replaying_encrypted_reasoning_sets_the_header() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(|| async {
            let events = [
                json!({"type":"response.created","response":{"id":"resp-1","object":"response","status":"in_progress","output":[]}}),
                json!({"type":"response.output_text.delta","item_id":"msg-1","output_index":0,"content_index":0,"delta":"ok"}),
                json!({"type":"response.completed","response":{"id":"resp-1","object":"response","status":"completed","output":[]}}),
            ];
            let mut text = String::new();
            for event in events {
                text.push_str(&format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()));
            }
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], text)
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("x-codex-turn-metadata", "{}")
        .json(&json!({
            "model":"Native",
            "stream":true,
            "input":[
                {"role":"user","content":"go"},
                {"type":"reasoning","summary":[],"encrypted_content":"opaque-reasoning"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("x-reasoning-included")
            .and_then(|value| value.to_str().ok()),
        Some("true")
    );
    let _ = response.text().await.unwrap();
    task.abort();
}

#[tokio::test]
async fn selected_chat_surface_retries_xhigh_only_after_explicit_error() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let attempt = {
                    let mut seen = capture.lock().unwrap();
                    seen.push(body);
                    seen.len()
                };
                if attempt == 1 {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": {"message": "OpenAIException - level \"xhigh\" not supported, valid levels: low, medium, high"}})),
                    )
                        .into_response()
                } else {
                    Json(json!({
                        "id":"chat-1",
                        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
                    }))
                    .into_response()
                }
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Bridge",
            "input": "hi",
            "reasoning": {"effort": "xhigh"}
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body_text = response.text().await.unwrap();
    assert_eq!(status, 200, "{body_text}");
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert_eq!(bodies[0]["reasoning_effort"], "xhigh");
    assert_eq!(bodies[1]["reasoning_effort"], "high");
    assert!(bodies[1].get("litellm_metadata").is_none());
    drop(bodies);
    assert!(route_trace_records(&server).iter().any(|row| {
        row["event"] == "xhigh_reasoning_compat_retry_start" && row["to_effort"] == "high"
    }));
    task.abort();
}

#[tokio::test]
async fn chat_bridge_records_relaxed_forced_tool_choice_metadata() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                Json(json!({
                    "id":"chat-1",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Bridge",
            "input": "go",
            "tools": [{
                "type": "namespace",
                "name": "functions",
                "tools": [{
                    "type": "function",
                    "name": "exec_command",
                    "parameters": {"type": "object"}
                }]
            }],
            "tool_choice": {"type": "function", "name": "exec_command"},
            "_young_router_protocol_fallback_relax_tool_choice": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["tool_choice"], "auto");
    assert!(bodies[0].get("litellm_metadata").is_none());
    drop(bodies);
    task.abort();
}

#[tokio::test]
async fn xhigh_reasoning_compat_retry_error_keeps_both_exceptions() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": "OpenAIException - level \"xhigh\" not supported"}})),
                )
                    .into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model": "Bridge", "input": "hi", "reasoning": {"effort": "xhigh"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(seen.lock().unwrap().len(), 2);
    let traces = route_trace_records(&server);
    let error = traces
        .iter()
        .find(|row| row["event"] == "xhigh_reasoning_compat_retry_error")
        .expect("missing xhigh_reasoning_compat_retry_error trace");
    assert!(
        error
            .get("original_exception")
            .is_some_and(Value::is_object)
    );
    assert!(error.get("exception").is_some_and(Value::is_object));
    task.abort();
}

#[tokio::test]
async fn preemptive_chat_bridge_endpoint_not_found_retries_same_deployment() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let attempt = {
                    let mut seen = capture.lock().unwrap();
                    seen.push(body);
                    seen.len()
                };
                if attempt == 1 {
                    (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response()
                } else {
                    Json(json!({
                        "id":"chat-1",
                        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
                    }))
                    .into_response()
                }
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model": "Bridge", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert!(route_trace_records(&server).iter().any(|row| {
        row["event"] == "responses_chat_bridge_preemptive_retry_start"
            && row["deployment_id"] == "route-0"
    }));
    task.abort();
}

#[tokio::test]
async fn responses_context_truncation_fallback_retries_same_route_with_auto() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let attempt = {
                    let mut seen = capture.lock().unwrap();
                    seen.push(body);
                    seen.len()
                };
                if attempt == 1 {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": {"message": "context_length_exceeded: input exceeds the context window", "type": "invalid_request_error"}})),
                    )
                        .into_response()
                } else {
                    Json(json!({
                        "id":"resp-1",
                        "object":"response",
                        "status":"completed",
                        "output":[{"id":"msg-1","type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
                    }))
                    .into_response()
                }
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model": "Native", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(bodies[0].get("truncation").is_none());
    assert_eq!(bodies[1]["truncation"], "auto");
    assert!(bodies[1].get("litellm_metadata").is_none());
    drop(bodies);
    assert!(route_trace_records(&server).iter().any(|row| {
        row["event"] == "responses_context_truncation_fallback_start" && row["attempt"] == 1
    }));
    task.abort();
}

#[tokio::test]
async fn preemptive_chat_bridge_endpoint_not_found_retry_failure_records_error() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model": "Bridge", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(seen.lock().unwrap().len(), 2);
    let traces = route_trace_records(&server);
    let start = traces
        .iter()
        .find(|row| row["event"] == "responses_chat_bridge_preemptive_retry_start")
        .expect("missing preemptive retry start");
    assert_eq!(start["preemptive_reason"], "responses_endpoint_unsupported");
    assert!(start["exception"].is_object());
    let error = traces
        .iter()
        .find(|row| row["event"] == "responses_chat_bridge_preemptive_retry_error")
        .expect("missing preemptive retry error");
    assert_eq!(error["preemptive_reason"], "responses_endpoint_unsupported");
    assert!(error["exception"].is_object());
    task.abort();
}

#[tokio::test]
async fn responses_context_truncation_fallback_retry_failure_records_error() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": "context_length_exceeded: input exceeds the context window", "type": "invalid_request_error"}})),
                )
                    .into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model": "Native", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(seen.lock().unwrap().len(), 3);
    let error = route_trace_records(&server)
        .into_iter()
        .find(|row| row["event"] == "responses_context_truncation_fallback_error")
        .expect("missing responses_context_truncation_fallback_error trace");
    assert!(error["original_exception"].is_object());
    assert!(error["exception"].is_object());
    task.abort();
}

#[tokio::test]
async fn responses_context_truncation_stream_error_retries_the_same_deployment_before_output() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let attempt = {
                    let mut seen = capture.lock().unwrap();
                    seen.push(body);
                    seen.len()
                };
                if attempt == 1 {
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\"}}\n\n",
                            "event: error\n",
                            "data: {\"type\":\"error\",\"error\":{\"message\":\"maximum context length exceeded\",\"type\":\"invalid_request_error\"}}\n\n",
                        ),
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-2\"}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"replayed\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-2\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"replayed\"}]}]}}\n\n",
                        ),
                    )
                        .into_response()
                }
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let sibling_seen = Arc::new(Mutex::new(0usize));
    let sibling_capture = sibling_seen.clone();
    let sibling_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sibling_addr = sibling_listener.local_addr().unwrap();
    let sibling_app = Router::new().route(
        "/v1/responses",
        post(move |Json(_body): Json<Value>| {
            let capture = sibling_capture.clone();
            async move {
                *capture.lock().unwrap() += 1;
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    concat!(
                        "event: response.created\n",
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"sibling\"}}\n\n",
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"sibling\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"sibling\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"sibling\"}]}]}}\n\n",
                    ),
                )
                    .into_response()
            }
        }),
    );
    let sibling_task =
        tokio::spawn(async move { axum::serve(sibling_listener, sibling_app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, order: 1}}\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{sibling_addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, order: 2}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .json(&json!({"model": "Native", "input": "hi", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("maximum context length"), "{text}");
    assert!(text.contains("replayed"), "{text}");
    assert!(!text.contains("sibling"), "{text}");
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert_eq!(bodies[1]["truncation"], "auto");
    assert_eq!(*sibling_seen.lock().unwrap(), 0);
    task.abort();
    sibling_task.abort();
}

#[tokio::test]
async fn responses_context_truncation_stream_error_retries_a_single_route_before_output() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let attempt = {
                    let mut seen = capture.lock().unwrap();
                    seen.push(body);
                    seen.len()
                };
                if attempt == 1 {
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\"}}\n\n",
                            "event: error\n",
                            "data: {\"type\":\"error\",\"error\":{\"message\":\"maximum context length exceeded\",\"type\":\"invalid_request_error\"}}\n\n",
                        ),
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"single\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-2\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"single\"}]}]}}\n\n",
                        ),
                    )
                        .into_response()
                }
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .json(&json!({"model": "Native", "input": "hi", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("single"), "{text}");
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert_eq!(bodies[1]["truncation"], "auto");
    task.abort();
}

#[tokio::test]
async fn responses_context_truncation_stream_retries_a_failed_envelope_before_output() {
    let seen = Arc::new(Mutex::new(0usize));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(_body): Json<Value>| {
            let capture = capture.clone();
            async move {
                let attempt = {
                    let mut seen = capture.lock().unwrap();
                    *seen += 1;
                    *seen
                };
                if attempt == 1 {
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-failed\"}}\n\n",
                            "event: response.failed\n",
                            "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp-failed\",\"status\":\"failed\",\"error\":{\"type\":\"invalid_request_error\",\"code\":\"context_length_exceeded\",\"message\":\"Input exceeds the context window.\"}}}\n\n",
                        ),
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        concat!(
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"continued\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-retry\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"continued\"}]}]}}\n\n",
                        ),
                    )
                        .into_response()
                }
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .json(&json!({"model": "Native", "input": "hi", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("resp-failed"), "{text}");
    assert!(text.contains("continued"), "{text}");
    assert_eq!(*seen.lock().unwrap(), 2);
    task.abort();
}

#[tokio::test]
async fn responses_context_truncation_stream_retries_an_incomplete_envelope_before_output() {
    let refusals = [
        json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp-incomplete",
                "status": "incomplete",
                "error": {
                    "type": "invalid_request_error",
                    "code": "context_length_exceeded",
                    "message": "Input exceeds the context window.",
                },
            },
        }),
        json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp-incomplete",
                "status": "incomplete",
                "incomplete_details": {
                    "reason": "context_length_exceeded",
                    "message": "Input exceeds the context window.",
                },
            },
        }),
    ];
    for refusal in refusals {
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let capture = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/v1/responses",
            post(move |Json(body): Json<Value>| {
                let capture = capture.clone();
                let refusal = refusal.clone();
                async move {
                    let attempt = {
                        let mut seen = capture.lock().unwrap();
                        seen.push(body);
                        seen.len()
                    };
                    if attempt == 1 {
                        (
                            StatusCode::OK,
                            [("content-type", "text/event-stream")],
                            format!(
                                "event: response.created\n\
                                 data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp-incomplete\"}}}}\n\n\
                                 event: response.incomplete\n\
                                 data: {refusal}\n\n"
                            ),
                        )
                            .into_response()
                    } else {
                        (
                            StatusCode::OK,
                            [("content-type", "text/event-stream")],
                            concat!(
                                "event: response.output_text.delta\n",
                                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"continued\"}\n\n",
                                "event: response.completed\n",
                                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-retry\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"continued\"}]}]}}\n\n",
                            ),
                        )
                            .into_response()
                    }
                }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let raw = format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
        );
        let server = Server::start(&raw);
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("originator", "codex_cli_rs")
            .json(&json!({"model": "Native", "input": "hi", "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let text = response.text().await.unwrap();
        assert!(!text.contains("resp-incomplete"), "{text}");
        assert!(text.contains("continued"), "{text}");
        let bodies = seen.lock().unwrap();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert_eq!(bodies[1]["truncation"], "auto");
        assert!(
            route_trace_records(&server)
                .iter()
                .any(|row| { row["event"] == "responses_context_truncation_fallback_start" }),
            "{text}"
        );
        task.abort();
    }
}

#[tokio::test]
async fn responses_context_truncation_stream_does_not_replay_after_visible_output() {
    let seen = Arc::new(Mutex::new(0usize));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(_body): Json<Value>| {
            let capture = capture.clone();
            async move {
                *capture.lock().unwrap() += 1;
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    concat!(
                        "event: response.created\n",
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\"}}\n\n",
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                        "event: error\n",
                        "data: {\"type\":\"error\",\"error\":{\"message\":\"maximum context length exceeded\",\"type\":\"invalid_request_error\"}}\n\n",
                    ),
                )
                    .into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .json(&json!({"model": "Native", "input": "hi", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("partial"), "{text}");
    assert_eq!(*seen.lock().unwrap(), 1, "visible output was replayed");
    task.abort();
}

#[tokio::test]
async fn responses_context_truncation_stream_second_refusal_is_terminal_without_failover() {
    let seen = Arc::new(Mutex::new(0usize));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(_body): Json<Value>| {
            let capture = capture.clone();
            async move {
                *capture.lock().unwrap() += 1;
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    concat!(
                        "event: response.created\n",
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\"}}\n\n",
                        "event: error\n",
                        "data: {\"type\":\"error\",\"error\":{\"message\":\"maximum context length exceeded\",\"type\":\"invalid_request_error\"}}\n\n",
                    ),
                )
                    .into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let sibling_seen = Arc::new(Mutex::new(0usize));
    let sibling_capture = sibling_seen.clone();
    let sibling_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sibling_addr = sibling_listener.local_addr().unwrap();
    let sibling_app = Router::new().route(
        "/v1/responses",
        post(move |Json(_body): Json<Value>| {
            let capture = sibling_capture.clone();
            async move {
                *capture.lock().unwrap() += 1;
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    concat!(
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"wrong route\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"sibling\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"wrong route\"}]}]}}\n\n",
                    ),
                )
                    .into_response()
            }
        }),
    );
    let sibling_task =
        tokio::spawn(async move { axum::serve(sibling_listener, sibling_app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, order: 1}}\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{sibling_addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, order: 2}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .json(&json!({"model": "Native", "input": "hi", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(
        text.contains("maximum context length exceeded"),
        "second context refusal must remain the upstream refusal: {text}"
    );
    assert!(!text.contains("wrong route"), "{text}");
    assert_eq!(*seen.lock().unwrap(), 2, "{text}");
    assert_eq!(*sibling_seen.lock().unwrap(), 0, "{text}");
    let trace = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
    assert!(!trace.contains("deployment_cooldown_started"), "{trace}");
    assert!(
        !trace.contains("responses_start_buffer_released"),
        "{trace}"
    );
    task.abort();
    sibling_task.abort();
}

#[tokio::test]
async fn responses_context_truncation_stream_releases_the_start_buffer_at_twenty_frames() {
    for metadata_frames in [18usize, 19] {
        let seen = Arc::new(Mutex::new(0usize));
        let capture = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/v1/responses",
            post(move |Json(_body): Json<Value>| {
                let capture = capture.clone();
                async move {
                    let attempt = {
                        let mut seen = capture.lock().unwrap();
                        *seen += 1;
                        *seen
                    };
                    let mut body = String::from(
                        "event: response.created\n\
                         data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\"}}\n\n",
                    );
                    for index in 0..metadata_frames {
                        body.push_str(&format!(
                            "event: response.metadata\ndata: {{\"type\":\"response.metadata\",\"sequence\":{index}}}\n\n"
                        ));
                    }
                    if attempt == 1 {
                        body.push_str(
                            "event: error\n\
                             data: {\"type\":\"error\",\"error\":{\"message\":\"maximum context length exceeded\",\"type\":\"invalid_request_error\"}}\n\n",
                        );
                    } else {
                        body.push_str(
                            "event: response.output_text.delta\n\
                             data: {\"type\":\"response.output_text.delta\",\"delta\":\"replayed\"}\n\n\
                             event: response.completed\n\
                             data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-2\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"replayed\"}]}]}}\n\n",
                        );
                    }
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        body,
                    )
                        .into_response()
                }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let raw = format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
        );
        let server = Server::start(&raw);
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header("originator", "codex_cli_rs")
            .json(&json!({"model": "Native", "input": "hi", "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let text = response.text().await.unwrap();
        let expected = if metadata_frames == 18 { 2 } else { 1 };
        assert_eq!(
            *seen.lock().unwrap(),
            expected,
            "{metadata_frames} metadata frames: {text}"
        );
        let trace = fs::read_to_string(server.dir.path().join("server.log")).unwrap_or_default();
        if metadata_frames == 18 {
            assert!(
                trace.contains("responses_context_truncation_fallback_start"),
                "{trace}"
            );
        } else {
            assert!(
                !trace.contains("responses_context_truncation_fallback_start"),
                "{trace}"
            );
        }
        task.abort();
    }
}

#[tokio::test]
async fn responses_start_buffer_trace_waits_for_outer_release_and_reports_fields() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| async move {
            if body["input"] == "thinking" {
                return (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    concat!(
                        "event: response.created\n",
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-thinking\",\"status\":\"in_progress\"}}\n\n",
                        "event: response.reasoning_summary_text.delta\n",
                        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"visible thought\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-thinking\",\"status\":\"completed\",\"output\":[{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"visible thought\"}]}]}}\n\n",
                    ),
                )
                    .into_response();
            }
            let mut body = String::from(
                "event: response.created\n\
                 data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-answer\",\"status\":\"in_progress\"}}\n\n",
            );
            for index in 0..19 {
                body.push_str(&format!(
                    "event: response.metadata\ndata: {{\"type\":\"response.metadata\",\"sequence\":{index}}}\n\n"
                ));
            }
            body.push_str(
                "event: response.output_text.delta\n\
                 data: {\"type\":\"response.output_text.delta\",\"delta\":\"answer\"}\n\n\
                 event: response.completed\n\
                 data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-answer\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"answer\"}]}]}}\n\n",
            );
            (
                StatusCode::OK,
                [("content-type", "text/event-stream")],
                body,
            )
                .into_response()
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);

    let answer = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .json(&json!({
            "model": "Native",
            "input": "answer",
            "stream": true,
            "litellm_metadata": {"request_id": "trace-answer"},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    let answer = answer.text().await.unwrap();
    assert!(answer.contains("\"answer\""), "{answer}");

    let thinking = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .json(&json!({
            "model": "Native",
            "input": "thinking",
            "stream": true,
            "reasoning": {"summary": "auto"},
            "litellm_metadata": {"request_id": "trace-thinking"},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(thinking.status(), 200);
    let thinking = thinking.text().await.unwrap();
    assert!(thinking.contains("visible thought"), "{thinking}");

    let traces = route_trace_records(&server);
    let answer_trace = traces
        .iter()
        .find(|row| {
            row["event"] == "responses_start_buffer_released" && row["request_id"] == "trace-answer"
        })
        .expect("missing answer start-buffer release trace");
    assert_eq!(answer_trace["released_by"], "response.output_text.delta");
    assert_eq!(answer_trace["buffered_chunks"], 21);
    assert_eq!(
        answer_trace["buffered_types"],
        json!([
            "response.created",
            "response.metadata",
            "response.output_text.delta",
        ])
    );
    assert_eq!(answer_trace["answer_started"], true);
    assert_eq!(answer_trace["thinking_seen"], false);

    let thinking_trace = traces
        .iter()
        .find(|row| {
            row["event"] == "responses_start_buffer_released"
                && row["request_id"] == "trace-thinking"
        })
        .expect("missing thinking start-buffer release trace");
    assert_eq!(
        thinking_trace["released_by"],
        "response.reasoning_summary_text.delta"
    );
    assert_eq!(thinking_trace["buffered_chunks"], 2);
    assert_eq!(
        thinking_trace["buffered_types"],
        json!(["response.created", "response.reasoning_summary_text.delta",])
    );
    assert_eq!(thinking_trace["answer_started"], false);
    assert_eq!(thinking_trace["thinking_seen"], true);
    task.abort();
}

#[tokio::test]
async fn responses_start_buffer_trace_counts_a_coalesced_messages_transport_chunk_once() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = Bytes::from_static(
        concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg-coalesced\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"coalesced answer\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        )
        .as_bytes(),
    );
    let app = Router::new().route(
        "/v1/messages",
        post(move || {
            let body = body.clone();
            async move {
                let stream =
                    futures_util::stream::once(async move { Ok::<_, std::io::Error>(body) });
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    Body::from_stream(stream),
                )
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Messages\n   litellm_params: {{model: anthropic/claude-test, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Messages",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "metadata": {"request_id": "trace-messages-coalesced"},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("coalesced answer"), "{text}");
    assert!(text.contains("message_stop"), "{text}");

    let trace = route_trace_records(&server)
        .into_iter()
        .find(|row| {
            row["event"] == "responses_start_buffer_released"
                && row["request_id"] == "trace-messages-coalesced"
        })
        .expect("missing Messages start-buffer release trace");
    assert_eq!(trace["released_by"], "message_stop");
    assert_eq!(trace["buffered_chunks"], 1);
    assert_eq!(trace["buffered_types"], json!(["message_stop"]));
    assert_eq!(trace["answer_started"], true);
    assert_eq!(trace["thinking_seen"], false);
    task.abort();
}

#[tokio::test]
async fn responses_start_buffer_trace_counts_bridge_emitted_response_events() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = Bytes::from_static(
        concat!(
            "data: {\"id\":\"chat-bridge\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chat-bridge\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        )
        .as_bytes(),
    );
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let body = body.clone();
            async move {
                let stream =
                    futures_util::stream::once(async move { Ok::<_, std::io::Error>(body) });
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    Body::from_stream(stream),
                )
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Bridge",
            "input": "hi",
            "stream": true,
            "metadata": {"request_id": "trace-bridge-events"},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("answer"), "{text}");
    assert!(text.contains("response.completed"), "{text}");

    let traces = route_trace_records(&server);
    let trace = traces
        .iter()
        .find(|row| {
            row["event"] == "responses_start_buffer_released"
                && row["request_id"] == "trace-bridge-events"
        })
        .unwrap_or_else(|| panic!("missing bridge start-buffer release trace: {traces:#?}"));
    assert_eq!(trace["released_by"], "response.output_text.delta");
    assert_eq!(trace["buffered_chunks"], 4);
    assert_eq!(
        trace["buffered_types"],
        json!([
            "response.created",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_text.delta",
        ])
    );
    assert_eq!(trace["answer_started"], true);
    assert_eq!(trace["thinking_seen"], false);
    task.abort();
}

#[tokio::test]
async fn minimax_input_shape_refusal_retries_chat_without_internal_metadata() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri, body: Bytes| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            capture.lock().unwrap().push((path.clone(), value));
            if path.ends_with("/responses") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"Invalid request: input is neither string nor array of items: Mismatch type string with value at index 2116007: mismatched type with value lestly continue the work."}})),
                )
                    .into_response();
            }
            Json(json!({
                "id":"chat-1",
                "choices":[{"index":0,"message":{"role":"assistant","content":"recovered"},"finish_reason":"stop"}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Mini\n   litellm_params: {{model: openai/DeepSeek-Flash, api_key: k, api_base: http://{addr}/a}}\n   model_info: {{provider: minimax, upstream_url_surface: openai/chat, upstream_protocol_mode: fallback}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Mini",
            "metadata":{"trace":"client"},
            "input":[{"role":"user","content":[{"type":"input_text","text":"hello"}]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].0.contains("/a/") && calls[0].0.ends_with("/responses"));
    assert!(calls[1].0.contains("/a/") && calls[1].0.ends_with("/chat/completions"));
    assert!(calls[0].1.get("litellm_metadata").is_none(), "{calls:?}");
    assert!(calls[1].1.get("litellm_metadata").is_none(), "{calls:?}");
    assert!(
        calls[1].1["messages"][0]["content"]
            .to_string()
            .contains("hello"),
        "{calls:?}"
    );
    task.abort();
}

#[tokio::test]
async fn failed_chat_bridge_fallback_moves_to_the_next_deployment() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri, body: Bytes| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            capture.lock().unwrap().push((path.clone(), value));
            if path.contains("/a/") && path.ends_with("/responses") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"Invalid request: input is neither string nor array of items: Mismatch type string with value at index 2116007: mismatched type with value lestly continue the work."}})),
                )
                    .into_response();
            }
            if path.contains("/a/") && path.ends_with("/chat/completions") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"chat bridge rejected the request"}})),
                )
                    .into_response();
            }
            Json(json!({
                "id":"resp-backup",
                "status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"backup"}]}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Mini\n   litellm_params: {{model: openai/DeepSeek-Flash, api_key: k, api_base: http://{addr}/a, order: 0}}\n   model_info: {{provider: minimax, upstream_url_surface: openai/chat, upstream_protocol_mode: fallback}}\n - model_name: Mini\n   litellm_params: {{model: openai/backup, api_key: k, api_base: http://{addr}/b, order: 1}}\n   model_info: {{provider: backup, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Mini","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let calls = seen.lock().unwrap();
    let paths: Vec<_> = calls.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "/a/v1/responses",
            "/a/v1/chat/completions",
            "/b/v1/responses"
        ]
    );
    task.abort();
}

#[tokio::test]
async fn upstream_403_moves_to_the_next_deployment() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: axum::http::Uri| {
        let capture = capture.clone();
        async move {
            let path = uri.path().to_owned();
            capture.lock().unwrap().push(path.clone());
            if path.contains("/a/") {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({"error":{"message":"Request rejected by upstream policy","type":"permission_error"}})),
                )
                    .into_response();
            }
            Json(json!({
                "id":"resp-backup",
                "status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"backup"}]}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Mini\n   litellm_params: {{model: openai/first, api_key: k, api_base: http://{addr}/a, order: 0}}\n   model_info: {{provider: first, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: Mini\n   litellm_params: {{model: openai/backup, api_key: k, api_base: http://{addr}/b, order: 1}}\n   model_info: {{provider: backup, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Mini","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["/a/v1/responses", "/b/v1/responses"]
    );
    task.abort();
}
