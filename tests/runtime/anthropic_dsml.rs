use super::*;
use axum::{Json, Router, http::Uri, response::IntoResponse};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

const CALL: &str = "<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"Bash\">\n<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">echo hi</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

fn sse(payload: &Value) -> String {
    format!(
        "event: {}\ndata: {}\n\n",
        payload["type"].as_str().unwrap_or("message"),
        serde_json::to_string(payload).unwrap()
    )
}

fn messages_frames(text: &str) -> String {
    [
        json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[]}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ]
    .iter()
    .map(sse)
    .collect()
}

fn parsed_events(text: &str) -> Vec<Value> {
    text.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .filter_map(|block| {
            block
                .lines()
                .find_map(|line| line.strip_prefix("data:"))
                .and_then(|data| serde_json::from_str::<Value>(data.trim()).ok())
        })
        .collect()
}

fn traces(server: &Server) -> Vec<Value> {
    std::fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

async fn start_messages_upstream(
    stream: bool,
    text: String,
) -> (String, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<Value>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let capture = sent.clone();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        let text = text.clone();
        async move {
            capture.lock().unwrap().push(body.clone());
            if uri.path().ends_with("/messages") {
                if stream {
                    return ([("content-type", "text/event-stream")], text).into_response();
                }
                return Json(json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "text", "text": text}],
                    "stop_reason": "end_turn",
                    "stop_sequence": null,
                    "usage": {"input_tokens": 3, "output_tokens": 2},
                }))
                .into_response();
            }
            ([("content-type", "text/event-stream")], String::new()).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    (format!("http://{addr}/v1"), task, sent)
}

#[tokio::test]
async fn a_messages_stream_turns_dsml_markup_into_a_tool_use_block() {
    let (base, upstream, _) =
        start_messages_upstream(true, messages_frames(&format!("Checking that.{CALL}"))).await;
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4-pro\n    litellm_params: {{model: anthropic/claude-test, api_key: k, api_base: {base}}}\n    model_info: {{id: 11111111, provider: local, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "deepseek-v4-pro",
            "max_tokens": 100,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("DSML"), "{text}");
    assert!(text.contains("Checking that."), "{text}");
    let events = parsed_events(&text);
    let tool_start = events
        .iter()
        .find(|event| {
            event["type"] == "content_block_start" && event["content_block"]["type"] == "tool_use"
        })
        .unwrap_or_else(|| panic!("{events:#?}"));
    assert_eq!(tool_start["index"], 900);
    assert_eq!(tool_start["content_block"]["name"], "Bash");
    let partial = events
        .iter()
        .find(|event| {
            event["type"] == "content_block_delta" && event["delta"]["type"] == "input_json_delta"
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(partial["delta"]["partial_json"].as_str().unwrap()).unwrap(),
        json!({"command": "echo hi"})
    );
    let delta = events
        .iter()
        .find(|event| event["type"] == "message_delta")
        .unwrap();
    assert_eq!(delta["delta"]["stop_reason"], "tool_use");
    let trace = traces(&server)
        .into_iter()
        .find(|row| row["event"] == "anthropic_dsml_rewritten")
        .unwrap_or_else(|| panic!("missing trace"));
    assert_eq!(trace["model"], "deepseek-v4-pro");
    assert_eq!(trace["marker"], true);
    assert_eq!(trace["calls"], 1);
    upstream.abort();
}

#[tokio::test]
async fn a_messages_stream_without_markup_is_unchanged() {
    let body = messages_frames("Just prose, no call here.");
    let (base, upstream, _) = start_messages_upstream(true, body.clone()).await;
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4-pro\n    litellm_params: {{model: anthropic/claude-test, api_key: k, api_base: {base}}}\n    model_info: {{id: 22222222, provider: local, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "deepseek-v4-pro",
            "max_tokens": 100,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), body);
    assert!(
        !traces(&server)
            .iter()
            .any(|row| row["event"] == "anthropic_dsml_rewritten")
    );
    upstream.abort();
}

#[tokio::test]
async fn a_non_streaming_messages_markup_answer_becomes_a_tool_use_block() {
    let (base, upstream, _) = start_messages_upstream(false, format!("Checking that.{CALL}")).await;
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4-pro\n    litellm_params: {{model: anthropic/claude-test, api_key: k, api_base: {base}}}\n    model_info: {{id: 33333333, provider: local, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "deepseek-v4-pro",
            "max_tokens": 100,
            "stream": false,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.unwrap();
    assert!(!answer.to_string().contains("DSML"), "{answer}");
    let content = answer["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "{answer}");
    assert_eq!(content[0]["type"], "text");
    assert!(
        content[0]["text"]
            .as_str()
            .unwrap()
            .contains("Checking that.")
    );
    assert_eq!(content[1]["type"], "tool_use");
    assert_eq!(content[1]["name"], "Bash");
    assert_eq!(answer["stop_reason"], "tool_use");
    let trace = traces(&server)
        .into_iter()
        .find(|row| row["event"] == "anthropic_dsml_rewritten")
        .unwrap_or_else(|| panic!("missing trace"));
    assert_eq!(trace["stream"], false);
    assert_eq!(trace["calls"], 1);
    upstream.abort();
}

#[tokio::test]
async fn a_messages_stream_with_a_search_lead_keeps_both_rewrites() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let searches = Arc::new(AtomicUsize::new(0));
    let search_capture = searches.clone();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let search_capture = search_capture.clone();
        async move {
            if uri.path().ends_with("/alpha/search") {
                search_capture.fetch_add(1, Ordering::SeqCst);
                assert_eq!(body["commands"]["search_query"][0]["q"], "ruby 3.4 release");
                return Json(json!({
                    "output": "search",
                    "results": [{
                        "type": "text_result",
                        "domain": "ruby-lang.org",
                        "ref_id": "turn1search0",
                        "title": "Ruby 3.4 Released",
                        "url": "https://www.ruby-lang.org/en/news/2024/12/25/ruby-3-4-0-released/",
                        "snippet": "Ruby 3.4.0 has been released.",
                    }],
                }))
                .into_response();
            }
            let mut stream = String::new();
            stream.push_str(&format!(
                "data: {}\n\n",
                json!({"id":"c1","choices":[{"delta":{"role":"assistant","content":format!("hello{CALL}")}}]})
            ));
            stream.push_str(&format!(
                "data: {}\n\n",
                json!({"id":"c1","choices":[{"delta":{},"finish_reason":"stop"}]})
            ));
            stream.push_str("data: [DONE]\n\n");
            ([("content-type", "text/event-stream")], stream).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4-pro\n    litellm_params: {{model: openai/gpt-test, api_key: k, api_base: http://{addr}/v1}}\n    model_info: {{id: 44444444, provider: local, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "deepseek-v4-pro",
            "max_tokens": 100,
            "stream": true,
            "system": "You are an assistant for performing a web search tool use",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "Perform a web search for the query: ruby 3.4 release"}]}],
            "tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 8}],
            "tool_choice": {"type": "tool", "name": "web_search"},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(searches.load(Ordering::SeqCst), 1);
    assert!(!text.contains("DSML"), "{text}");
    let events = parsed_events(&text);
    let starts = events
        .iter()
        .filter(|event| event["type"] == "content_block_start")
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), 4, "{events:#?}");
    assert_eq!(starts[0]["index"], 0);
    assert_eq!(starts[0]["content_block"]["type"], "server_tool_use");
    assert_eq!(starts[1]["index"], 1);
    assert_eq!(starts[1]["content_block"]["type"], "web_search_tool_result");
    assert_eq!(starts[2]["index"], 2);
    assert_eq!(starts[2]["content_block"]["type"], "text");
    assert_eq!(starts[3]["index"], 900);
    assert_eq!(starts[3]["content_block"]["type"], "tool_use");
    assert_eq!(starts[3]["content_block"]["name"], "Bash");
    let delta = events
        .iter()
        .find(|event| event["type"] == "message_delta")
        .unwrap();
    assert_eq!(delta["delta"]["stop_reason"], "tool_use");
    assert_eq!(
        delta["usage"]["server_tool_use"],
        json!({"web_search_requests": 1})
    );
    task.abort();
}
