use super::Server;
use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, Uri, header},
    response::IntoResponse,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

type Seen = Arc<Mutex<Vec<(String, Value)>>>;

fn sse_values(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect()
}

fn config(addr: std::net::SocketAddr) -> String {
    format!(
        r#"general_settings: {{master_key: client}}
model_list:
 - model_name: Chat
   litellm_params: {{model: openai/chat-model, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 11111111, max_concurrency: 1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
 - model_name: Image
   litellm_params: {{model: openai/gpt-image-1, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 22222222, mode: image_generation}}
 - model_name: Video
   litellm_params: {{model: openai/MF-MuseVideo2, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 33333333, mode: video_generation}}
 - model_name: Audio
   litellm_params: {{model: openai/MF-SeedAudio-1.5, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 44444444, mode: audio_generation}}
 - model_name: Codex
   litellm_params: {{model: openai/codex-model, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 55555555, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, supports_responses_client_tools: true, supports_responses_function_tools: true}}
"#
    )
}

async fn upstream(
    State(seen): State<Seen>,
    uri: axum::http::Uri,
    Json(body): Json<Value>,
) -> axum::response::Response {
    seen.lock().unwrap().push((uri.path().to_owned(), body));
    let seen_now = seen.lock().unwrap();
    let call_number = seen_now.len();
    let followup = call_number > 1;
    let streaming = seen_now[call_number - 1].1["stream"] == true;
    drop(seen_now);
    if uri.path() == "/v1/responses" {
        return Json(json!({
            "id":"resp_codex",
            "object":"response",
            "status":"completed",
            "output":[{
                "type":"message",
                "id":"msg_codex",
                "role":"assistant",
                "status":"completed",
                "content":[{"type":"output_text","text":"ok","annotations":[]}]
            }]
        }))
        .into_response();
    }
    let tool = if followup {
        json!({
            "index":0,
            "id":"call_docs",
            "type":"function",
            "function":{"name":"read_docs","arguments":"{}"}
        })
    } else {
        json!({
            "index":0,
            "id":"call_image",
            "type":"function",
            "function":{"name":"image_generation","arguments":"{}"}
        })
    };
    let payload = json!({
        "id":"chatcmpl-owned",
        "object":"chat.completion",
        "model":"chat-model",
        "choices":[{
            "index":0,
            "message":{
                "role":"assistant",
                "content": if followup { json!("ready") } else { Value::Null },
                "tool_calls":[tool]
            },
            "finish_reason":"tool_calls"
        }]
    });
    if streaming {
        let tool = &payload["choices"][0]["message"]["tool_calls"][0];
        let first = json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,
            "id":tool["id"],
            "type":"function",
            "function":{"name":tool["function"]["name"],"arguments":"{"}
        }]}}]});
        let continuation = json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,
            "function":{"arguments":"}"}
        }]}}]});
        let finish = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
        let usage = json!({"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":4}});
        return (
            [("content-type", "text/event-stream")],
            format!(
                "data: {first}\n\ndata: {continuation}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n"
            ),
        )
            .into_response();
    }
    Json(payload).into_response()
}

async fn start_upstream() -> (std::net::SocketAddr, Seen, tokio::task::JoinHandle<()>) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(upstream).with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, seen, task)
}

async fn registry_upstream(
    State(seen): State<Seen>,
    uri: Uri,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let streaming = body["stream"] == true;
    seen.lock().unwrap().push((uri.path().to_owned(), body));
    let exec = json!({"type":"function_call","id":"fc_exec","call_id":"run","name":"exec","arguments":"{\"input\":\"text(42)\"}","status":"completed"});
    let lookup = json!({"type":"function_call","id":"fc_search","call_id":"search","name":"tool_search","arguments":"{\"query\":\"docs\"}","status":"completed"});
    let read = json!({"type":"function_call","id":"fc_read","call_id":"read","name":"read_docs","arguments":"{}","status":"completed"});
    let response = json!({"id":"resp_registry","object":"response","status":"completed","output":[exec,lookup,read]});
    if !streaming {
        return Json(response).into_response();
    }
    let mut added = exec.clone();
    added["status"] = "in_progress".into();
    added["arguments"] = "".into();
    let events = [
        json!({"type":"response.created","response":{"id":"resp_registry","object":"response","status":"in_progress","output":[]}}),
        json!({"type":"response.output_item.added","output_index":0,"item":added}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_exec","delta":"{\"input\":\""}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_exec","delta":"text("}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_exec","delta":"42)\"}"}),
        json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_exec","arguments":exec["arguments"]}),
        json!({"type":"response.output_item.done","output_index":0,"item":exec}),
        json!({"type":"response.output_item.done","output_index":1,"item":lookup}),
        json!({"type":"response.output_item.done","output_index":2,"item":read}),
        json!({"type":"response.completed","response":response}),
    ];
    let stream = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect::<String>();
    ([(header::CONTENT_TYPE, "text/event-stream")], stream).into_response()
}

#[tokio::test]
async fn responses_registry_restores_json_and_sse_without_media_routes() {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(registry_upstream)
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server::start(&format!(
        r#"general_settings: {{master_key: client}}
model_list:
 - model_name: Codex
   litellm_params: {{model: openai/codex-model, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: 55555555, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}
"#
    ));
    for stream in [false, true] {
        let response = server.http.post(format!("{}/v1/responses",server.base))
            .bearer_auth("client").header("x-codex-turn-metadata","{}")
            .json(&json!({"model":"Codex","stream":stream,"input":[
                {"type":"additional_tools","tools":[
                    {"type":"namespace","name":"functions","tools":[{"type":"custom","name":"exec"}]},
                    {"type":"tool_search","execution":"client"}
                ]},
                {"type":"tool_search_call","call_id":"previous","execution":"client","arguments":{}},
                {"type":"tool_search_output","call_id":"previous","tools":[{"type":"namespace","name":"docs","tools":[{"type":"function","name":"read_docs","parameters":{"type":"object"}}]}]},
                {"role":"user","content":"read"}
            ]})).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let answer = if stream {
            let raw = response.text().await.unwrap();
            assert!(!raw.contains("response.function_call_arguments."), "{raw}");
            assert!(
                raw.contains("event: response.custom_tool_call_input.delta\n"),
                "{raw}"
            );
            let events = sse_values(&raw);
            let deltas = events
                .iter()
                .filter(|e| e["type"] == "response.custom_tool_call_input.delta")
                .map(|e| {
                    assert_eq!(e["item_id"], "ctc_exec");
                    e["delta"].as_str().unwrap()
                })
                .collect::<Vec<_>>();
            assert_eq!(deltas, ["text(", "42)"]);
            assert!(
                events
                    .iter()
                    .any(|e| e["type"] == "response.custom_tool_call_input.done"
                        && e["item_id"] == "ctc_exec"
                        && e["input"] == "text(42)"
                        && e.get("arguments").is_none()),
                "{raw}"
            );
            assert!(
                events
                    .iter()
                    .any(|e| e["type"] == "response.output_item.added"
                        && e["item"]["type"] == "custom_tool_call"
                        && e["item"]["namespace"] == "functions"),
                "{raw}"
            );
            let answer = &events
                .iter()
                .find(|e| e["type"] == "response.completed")
                .unwrap()["response"];
            for (i, item) in answer["output"].as_array().unwrap().iter().enumerate() {
                assert!(
                    events
                        .iter()
                        .any(|e| e["type"] == "response.output_item.done"
                            && e["output_index"] == i
                            && &e["item"] == item),
                    "{raw}"
                );
            }
            answer.clone()
        } else {
            response.json::<Value>().await.unwrap()
        };
        let output = &answer["output"];
        assert_eq!(output[0]["type"], "custom_tool_call", "{answer}");
        assert_eq!(output[0]["namespace"], "functions");
        assert_eq!(output[0]["id"], "ctc_exec");
        assert_eq!(output[0]["input"], "text(42)");
        assert_eq!(output[1]["type"], "tool_search_call");
        assert_eq!(output[1]["arguments"], json!({"query":"docs"}));
        assert_eq!(output[2]["namespace"], "docs");
    }
    let captured = seen.lock().unwrap();
    assert_eq!(captured.len(), 2);
    for (path, body) in captured.iter() {
        assert_eq!(path, "/v1/responses");
        let tools = body["tools"].as_array().unwrap();
        assert!(!tools.iter().any(|tool| tool["name"] == "tool_search"));
        for name in ["exec", "read_docs"] {
            assert!(
                tools
                    .iter()
                    .any(|tool| tool["type"] == "function" && tool["name"] == name),
                "{body}"
            );
        }
    }
    task.abort();
}

#[tokio::test]
async fn chat_media_tool_returns_the_manual_without_a_second_model_call() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "messages":[{"role":"user","content":"draw a picture"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    let names: Vec<String> = seen.lock().unwrap()[0].1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        names,
        ["image_generation", "video_generation", "audio_generation"]
    );
    let message = &body["choices"][0]["message"];
    assert!(message["tool_calls"].is_null());
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
    let text = message["content"].as_str().unwrap();
    assert!(text.contains("Image model IDs: Image."), "{text}");
    assert!(text.contains("/v1/images/generations"), "{text}");
    assert!(!text.contains("image_generation"));
    task.abort();
}

#[tokio::test]
async fn chat_media_tool_returns_the_followup_client_tool_without_media_helpers() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "messages":[{"role":"user","content":"read and draw"}],
            "tools":[{"type":"function","function":{"name":"read_docs","parameters":{"type":"object"}}}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let first_tools: Vec<&str> = seen[0].1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        first_tools,
        [
            "read_docs",
            "image_generation",
            "video_generation",
            "audio_generation"
        ]
    );
    let second_tools: Vec<&str> = seen[1].1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(second_tools, ["read_docs"]);
    assert_eq!(seen[1].1["stream"], false);
    let messages = seen[1].1["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["role"], "tool");
    assert!(
        messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("Image model IDs: Image.")
    );
    let message = &body["choices"][0]["message"];
    assert_eq!(message["content"], "ready");
    assert_eq!(message["tool_calls"][0]["function"]["name"], "read_docs");
    assert_eq!(message["tool_calls"][0]["id"], "call_docs");
    assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
    task.abort();
}

#[tokio::test]
async fn messages_media_tool_becomes_text_without_a_second_model_call() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .header("x-api-key", "client")
        .json(&json!({
            "model":"Chat",
            "max_tokens":64,
            "messages":[{"role":"user","content":"draw a picture"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    let seen_guard = seen.lock().unwrap();
    let upstream_tools = seen_guard[0].1["tools"].as_array().unwrap();
    assert!(
        upstream_tools
            .iter()
            .any(|tool| tool["function"]["name"] == "image_generation")
    );
    assert_eq!(body["stop_reason"], "end_turn");
    let content = body["content"].as_array().unwrap();
    assert!(content.iter().all(|block| block["type"] != "tool_use"));
    assert!(
        body["content"]
            .to_string()
            .contains("Image model IDs: Image.")
    );
    task.abort();
}

#[tokio::test]
async fn responses_media_tool_becomes_a_completed_message_without_a_second_model_call() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "input":"draw a picture"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    let seen_guard = seen.lock().unwrap();
    let upstream_tools = seen_guard[0].1["tools"].as_array().unwrap();
    assert!(
        upstream_tools
            .iter()
            .any(|tool| tool["function"]["name"] == "image_generation")
    );
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["type"], "message");
    assert!(
        body["output"]
            .to_string()
            .contains("Image model IDs: Image.")
    );
    assert!(!body["output"].to_string().contains("image_generation"));
    task.abort();
}

#[tokio::test]
async fn chat_streaming_media_tool_returns_manual_and_preserves_usage_done() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "stream":true,
            "messages":[{"role":"user","content":"draw a picture"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    let values = sse_values(&text);
    assert!(!text.contains("\"name\":\"image_generation\""), "{text}");
    assert!(
        values.iter().any(|event| {
            event["choices"][0]["delta"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("Image model IDs: Image."))
        }),
        "{text}"
    );
    assert!(
        values.iter().any(|event| {
            event["choices"].as_array().is_some_and(|choices| {
                choices
                    .iter()
                    .any(|choice| choice["finish_reason"] == "stop")
            })
        }),
        "{text}"
    );
    assert!(
        values
            .iter()
            .any(|event| event["usage"]["prompt_tokens"] == 3),
        "{text}"
    );
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    task.abort();
}

#[tokio::test]
async fn chat_streaming_media_tool_dispatches_followup_and_returns_client_tool() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "stream":true,
            "messages":[{"role":"user","content":"read and draw"}],
            "tools":[{"type":"function","function":{"name":"read_docs","parameters":{"type":"object"}}}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].1["stream"], false);
    assert_eq!(seen[1].1["tools"].as_array().unwrap().len(), 1);
    assert_eq!(seen[1].1["tools"][0]["function"]["name"], "read_docs");
    assert_eq!(
        seen[1].1["messages"].as_array().unwrap().last().unwrap()["role"],
        "tool"
    );
    assert!(!text.contains("\"name\":\"image_generation\""), "{text}");
    assert!(text.contains("\"name\":\"read_docs\""), "{text}");
    let values = sse_values(&text);
    assert!(
        values.iter().any(|event| {
            event["choices"].as_array().is_some_and(|choices| {
                choices
                    .iter()
                    .any(|choice| choice["finish_reason"] == "tool_calls")
            })
        }),
        "{text}"
    );
    assert!(
        values
            .iter()
            .any(|event| event["usage"]["prompt_tokens"] == 3),
        "{text}"
    );
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    task.abort();
}

#[tokio::test]
async fn messages_streaming_media_tool_becomes_text_and_ends_turn() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .header("x-api-key", "client")
        .json(&json!({
            "model":"Chat",
            "stream":true,
            "max_tokens":64,
            "messages":[{"role":"user","content":"draw a picture"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(!text.contains("\"name\":\"image_generation\""), "{text}");
    assert!(text.contains("Image model IDs: Image."), "{text}");
    let values = sse_values(&text);
    assert!(
        values
            .iter()
            .any(|event| event["delta"]["stop_reason"] == "end_turn"),
        "{text}"
    );
    assert!(
        values.iter().all(|event| event["type"] != "error"),
        "{text}"
    );
    assert!(text.contains("event: message_stop"), "{text}");
    task.abort();
}

#[tokio::test]
async fn messages_streaming_media_tool_dispatches_followup_and_returns_client_tool() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .header("x-api-key", "client")
        .json(&json!({
            "model":"Chat",
            "stream":true,
            "max_tokens":64,
            "messages":[{"role":"user","content":"read and draw"}],
            "tools":[{"name":"read_docs","description":"read","input_schema":{"type":"object"}}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].1["stream"], false);
    assert_eq!(seen[1].1["tools"].as_array().unwrap().len(), 1);
    assert_eq!(seen[1].1["tools"][0]["function"]["name"], "read_docs");
    assert!(!text.contains("\"name\":\"image_generation\""), "{text}");
    assert!(text.contains("\"name\":\"read_docs\""), "{text}");
    let values = sse_values(&text);
    assert!(
        values
            .iter()
            .any(|event| event["delta"]["stop_reason"] == "tool_use"),
        "{text}"
    );
    assert!(
        values.iter().all(|event| event["type"] != "error"),
        "{text}"
    );
    task.abort();
}

#[tokio::test]
async fn responses_streaming_media_tool_becomes_completed_message() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "stream":true,
            "input":"draw a picture"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    let values = sse_values(&text);
    assert!(!text.contains("\"name\":\"image_generation\""), "{text}");
    let completed = values
        .iter()
        .find(|event| event["type"] == "response.completed")
        .unwrap_or_else(|| panic!("missing response.completed: {text}"));
    assert_eq!(completed["response"]["status"], "completed");
    assert_eq!(completed["response"]["output"][0]["type"], "message");
    assert!(
        completed["response"]["output"]
            .to_string()
            .contains("Image model IDs: Image.")
    );
    assert!(
        values
            .iter()
            .all(|event| event["type"] != "response.failed"),
        "{text}"
    );
    task.abort();
}

#[tokio::test]
async fn responses_streaming_media_tool_dispatches_followup_and_returns_client_tool() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "stream":true,
            "input":"read and draw",
            "tools":[{"type":"function","name":"read_docs","parameters":{"type":"object"}}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].1["stream"], false);
    assert_eq!(seen[1].1["tools"].as_array().unwrap().len(), 1);
    assert_eq!(seen[1].1["tools"][0]["function"]["name"], "read_docs");
    let values = sse_values(&text);
    let completed = values
        .iter()
        .find(|event| event["type"] == "response.completed")
        .unwrap_or_else(|| panic!("missing response.completed: {text}"));
    assert_eq!(completed["response"]["status"], "completed");
    let output = completed["response"]["output"].as_array().unwrap();
    assert_eq!(output.len(), 2, "{text}");
    assert_eq!(output[0]["type"], "message");
    assert_eq!(output[0]["content"][0]["text"], "ready");
    assert_eq!(output[1]["type"], "function_call");
    assert_eq!(output[1]["name"], "read_docs");
    assert_eq!(output[1]["call_id"], "call_docs");
    assert!(!text.contains("\"name\":\"image_generation\""), "{text}");
    assert!(
        values.iter().any(|event| {
            event["type"] == "response.output_item.done" && event["item"]["name"] == "read_docs"
        }),
        "{text}"
    );
    task.abort();
}

#[tokio::test]
async fn codex_gets_media_guide_without_registering_proxy_only_tools() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .header("originator", "Codex Desktop")
        .bearer_auth("client")
        .json(&json!({
            "model":"Codex",
            "instructions":"brief",
            "input":[
                {"type":"additional_tools","tools":[{"type":"namespace","name":"functions","tools":[]}]},
                {"role":"user","content":"draw a picture"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    let seen = seen.lock().unwrap();
    let sent = &seen[0].1;
    assert!(sent.get("tools").is_none(), "{sent}");
    assert_eq!(sent["instructions"], "brief");
    assert_eq!(sent["input"][0]["type"], "additional_tools", "{sent}");
    assert_eq!(sent["input"][1]["role"], "developer");
    let guidance = sent["input"][1]["content"][0]["text"].as_str().unwrap();
    assert_eq!(guidance.matches("Media tool API guide").count(), 1);
    assert_eq!(
        guidance
            .matches("config.toml (default ~/.codex/config.toml)")
            .count(),
        1
    );
    assert!(guidance.contains("Image model IDs: Image."));
    assert!(guidance.contains("Video model IDs: Video."));
    assert!(guidance.contains("Audio model IDs: Audio."));
    assert_eq!(sent["input"][2]["role"], "user");
    task.abort();
}

fn prompt_marker(body: &Value) -> Option<String> {
    let text = body.to_string();
    let start = text.find("SYSVERIFY-")?;
    Some(
        text[start..]
            .chars()
            .take("SYSVERIFY-".len() + 16)
            .collect(),
    )
}

async fn guard_upstream(
    State(seen): State<Seen>,
    uri: Uri,
    Json(body): Json<Value>,
) -> axum::response::Response {
    seen.lock()
        .unwrap()
        .push((uri.path().to_owned(), body.clone()));
    let content = prompt_marker(&body)
        .map(|marker| format!("{marker}\nplain answer"))
        .unwrap_or_else(|| "plain answer".to_owned());
    Json(json!({
        "choices":[{
            "index":0,
            "message":{"role":"assistant","content":content},
            "finish_reason":"stop"
        }]
    }))
    .into_response()
}

#[tokio::test]
async fn system_prompt_guard_allows_gateway_owned_media_tools() {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(guard_upstream)
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server::start(&config(addr));

    let gateway_only = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "messages":[
                {"role":"system","content":"Reply with one word."},
                {"role":"user","content":"Hello"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(gateway_only.status(), 200);
    let gateway_only_body: Value = gateway_only.json().await.unwrap();
    assert_eq!(
        gateway_only_body["choices"][0]["message"]["content"], "plain answer",
        "{gateway_only_body}"
    );

    let client_tool = json!({
        "type":"function",
        "function":{"name":"read_docs","parameters":{"type":"object"}}
    });
    let with_client_tool = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "messages":[
                {"role":"system","content":"Reply with one word."},
                {"role":"user","content":"Hello"}
            ],
            "tools":[client_tool]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(with_client_tool.status(), 200);
    let with_client_tool_body: Value = with_client_tool.json().await.unwrap();
    assert_eq!(
        with_client_tool_body["choices"][0]["message"]["content"], "plain answer",
        "{with_client_tool_body}"
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter().all(|(_, body)| !body
            .to_string()
            .contains("_young_router_system_prompt_guard")),
        "guard state leaked upstream: {seen:?}"
    );
    let gateway_tools = seen[0].1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        gateway_tools,
        ["image_generation", "video_generation", "audio_generation"]
    );
    assert!(
        seen[0].1["messages"][0]["content"]
            .as_str()
            .is_some_and(|content| content.contains("SYSVERIFY-")),
        "gateway-owned media tools should leave the system guard enabled: {}",
        seen[0].1
    );

    let mixed_tools = seen[1].1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        mixed_tools,
        [
            "read_docs",
            "image_generation",
            "video_generation",
            "audio_generation"
        ]
    );
    assert_eq!(
        seen[1].1["messages"][0]["content"], "Reply with one word.",
        "{}",
        seen[1].1
    );
    task.abort();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FollowupFailureMode {
    Http429,
    InvalidJson,
}

impl FollowupFailureMode {
    const ALL: [Self; 2] = [Self::Http429, Self::InvalidJson];

    fn expected_status(self) -> u16 {
        match self {
            Self::Http429 => 429,
            Self::InvalidJson => 500,
        }
    }
}

#[derive(Clone)]
struct FailureUpstream {
    seen: Seen,
    mode: FollowupFailureMode,
}

async fn failing_followup_upstream(
    State(state): State<FailureUpstream>,
    uri: Uri,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let call_number = {
        let mut seen = state.seen.lock().unwrap();
        seen.push((uri.path().to_owned(), body));
        seen.len()
    };
    if call_number > 1 {
        return match state.mode {
            FollowupFailureMode::Http429 => (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error":{
                        "message":"followup rate limited",
                        "type":"rate_limit_error",
                        "param":null,
                        "code":"rate_limit_exceeded"
                    }
                })),
            )
                .into_response(),
            FollowupFailureMode::InvalidJson => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                "{not-json",
            )
                .into_response(),
        };
    }
    Json(json!({
        "id":"chatcmpl-owned",
        "object":"chat.completion",
        "model":"chat-model",
        "choices":[{
            "index":0,
            "message":{
                "role":"assistant",
                "content":null,
                "tool_calls":[{
                    "index":0,
                    "id":"call_image",
                    "type":"function",
                    "function":{"name":"image_generation","arguments":"{}"}
                }]
            },
            "finish_reason":"tool_calls"
        }]
    }))
    .into_response()
}

#[derive(Clone, Copy, Debug)]
enum ClientProtocol {
    Chat,
    Messages,
    Responses,
}

impl ClientProtocol {
    fn request(self) -> (&'static str, Value) {
        match self {
            Self::Chat => (
                "/v1/chat/completions",
                json!({
                    "model":"Chat",
                    "messages":[{"role":"user","content":"read and draw"}],
                    "tools":[{
                        "type":"function",
                        "function":{"name":"read_docs","parameters":{"type":"object"}}
                    }]
                }),
            ),
            Self::Messages => (
                "/v1/messages",
                json!({
                    "model":"Chat",
                    "max_tokens":64,
                    "messages":[{"role":"user","content":"read and draw"}],
                    "tools":[{
                        "name":"read_docs",
                        "description":"read",
                        "input_schema":{"type":"object"}
                    }]
                }),
            ),
            Self::Responses => (
                "/v1/responses",
                json!({
                    "model":"Chat",
                    "input":"read and draw",
                    "tools":[{
                        "type":"function",
                        "name":"read_docs",
                        "parameters":{"type":"object"}
                    }]
                }),
            ),
        }
    }
}

async fn exercise_followup_failure(
    protocol: ClientProtocol,
    mode: FollowupFailureMode,
) -> (u16, Value, Vec<(String, Value)>) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(failing_followup_upstream)
        .with_state(FailureUpstream {
            seen: seen.clone(),
            mode,
        });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server::start(&config(addr));
    let (path, payload) = protocol.request();
    let request = server
        .http
        .post(format!("{}{path}", server.base))
        .json(&payload);
    let request = match protocol {
        ClientProtocol::Messages => request.header("x-api-key", "client"),
        ClientProtocol::Chat | ClientProtocol::Responses => request.bearer_auth("client"),
    };
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap();
    let seen = seen.lock().unwrap().clone();
    task.abort();
    (status, body, seen)
}

fn assert_followup_failure_contract(
    protocol: ClientProtocol,
    mode: FollowupFailureMode,
    status: u16,
    body: &Value,
) {
    assert_eq!(
        status,
        mode.expected_status(),
        "{protocol:?} {mode:?}: {body}"
    );
    match protocol {
        ClientProtocol::Messages => {
            assert_eq!(body["type"], "error", "{body}");
            assert!(body["error"].is_object(), "{body}");
            assert_eq!(
                body["error"]["type"],
                if mode == FollowupFailureMode::Http429 {
                    "rate_limit_error"
                } else {
                    "api_error"
                },
                "{body}"
            );
            assert!(
                body["error"]["message"]
                    .as_str()
                    .is_some_and(|message| !message.trim().is_empty()),
                "{body}"
            );
        }
        ClientProtocol::Chat | ClientProtocol::Responses => {
            assert!(body["error"].is_object(), "{body}");
            assert_eq!(
                body["error"]["type"],
                if mode == FollowupFailureMode::Http429 {
                    "rate_limit_error"
                } else {
                    "internal_server_error"
                },
                "{body}"
            );
            assert!(
                body["error"]["message"]
                    .as_str()
                    .is_some_and(|message| !message.trim().is_empty()),
                "{body}"
            );
            assert!(body.get("choices").is_none(), "{body}");
            assert!(body.get("output").is_none(), "{body}");
        }
    }
    if mode == FollowupFailureMode::Http429 {
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("followup rate limited")),
            "{body}"
        );
    }
}

async fn assert_non_stream_followup_failures(protocol: ClientProtocol) {
    for mode in FollowupFailureMode::ALL {
        let (status, body, seen) = exercise_followup_failure(protocol, mode).await;
        assert_eq!(
            seen.len(),
            2,
            "{protocol:?} {mode:?} should perform follow-up"
        );
        assert_eq!(seen[1].1["stream"], false);
        let tools = seen[1].1["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1, "{}", seen[1].1);
        assert_eq!(tools[0]["function"]["name"], "read_docs");
        assert_followup_failure_contract(protocol, mode, status, &body);
    }
}

#[tokio::test]
async fn chat_non_stream_followup_failures_match_wire_contract() {
    assert_non_stream_followup_failures(ClientProtocol::Chat).await;
}

#[tokio::test]
async fn messages_non_stream_followup_failures_match_wire_contract() {
    assert_non_stream_followup_failures(ClientProtocol::Messages).await;
}

#[tokio::test]
async fn responses_non_stream_followup_failures_match_wire_contract() {
    assert_non_stream_followup_failures(ClientProtocol::Responses).await;
}
