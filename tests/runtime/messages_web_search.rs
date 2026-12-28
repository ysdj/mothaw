use super::*;
use axum::{
    Json, Router,
    http::{StatusCode, Uri},
    response::IntoResponse,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

fn declaration() -> Value {
    json!({"type": "web_search_20250305", "name": "web_search", "max_uses": 8})
}

fn side_query_request(stream: bool) -> Value {
    json!({
        "model": "deepseek-v4-pro",
        "max_tokens": 32000,
        "stream": stream,
        "system": "You are an assistant for performing a web search tool use",
        "messages": [{
            "role": "user",
            "content": [{"type": "text", "text": "Perform a web search for the query: ruby 3.4 release"}],
        }],
        "tools": [declaration()],
        "tool_choice": {"type": "tool", "name": "web_search"},
    })
}

fn sse_payloads(text: &str) -> Vec<Value> {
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

fn search_answer() -> Value {
    json!({
        "output": "The web search for \"ruby 3.4 release\" returned pages.",
        "results": [{
            "type": "text_result",
            "domain": "ruby-lang.org",
            "ref_id": "turn1search0",
            "title": "Ruby 3.4 Released",
            "url": "https://www.ruby-lang.org/en/news/2024/12/25/ruby-3-4-0-released/",
            "snippet": "Ruby 3.4.0 has been released.",
        }],
    })
}

#[tokio::test]
async fn a_messages_side_query_runs_through_the_search_backend_and_streams_the_blocks() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let forwarded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let searches = Arc::new(AtomicUsize::new(0));
    let capture = forwarded.clone();
    let search_capture = searches.clone();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        let search_capture = search_capture.clone();
        async move {
            let path = uri.path();
            if path.ends_with("/alpha/search") {
                search_capture.fetch_add(1, Ordering::SeqCst);
                assert_eq!(body["commands"]["search_query"][0]["q"], "ruby 3.4 release");
                assert!(
                    body["input"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("Perform a web search for the query: ruby 3.4 release")
                );
                return Json(search_answer()).into_response();
            }
            assert!(path.ends_with("/chat/completions"), "unexpected path {path}");
            capture.lock().unwrap().push(body);
            let mut stream = String::new();
            stream.push_str(&format!(
                "data: {}\n\n",
                json!({"id":"c1","choices":[{"delta":{"role":"assistant","content":"hello"}}]})
            ));
            stream.push_str(&format!(
                "data: {}\n\n",
                json!({"id":"c1","choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}})
            ));
            stream.push_str("data: [DONE]\n\n");
            ([("content-type", "text/event-stream")], stream).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4-pro\n    litellm_params: {{model: openai/gpt-test, api_key: k, api_base: http://{addr}/v1}}\n    model_info: {{id: 11111111, provider: local, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&side_query_request(true))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(searches.load(Ordering::SeqCst), 1);
    let sent = forwarded.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    let sent = &sent[0];
    assert!(
        !serde_json::to_string(&sent["tools"])
            .unwrap()
            .contains("web_search_20250305"),
        "{sent}"
    );
    let prompt = sent["messages"][1]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(prompt.contains("Ruby 3.4 Released"), "{sent}");
    assert!(prompt.contains("Sources:"), "{sent}");
    assert!(sent.get("tool_choice").is_none(), "{sent}");

    let events = sse_payloads(&text);
    let starts: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "content_block_start")
        .collect();
    assert_eq!(starts.len(), 3, "{events:#?}");
    assert_eq!(starts[0]["index"], 0);
    assert_eq!(starts[0]["content_block"]["type"], "server_tool_use");
    assert_eq!(starts[1]["index"], 1);
    assert_eq!(starts[1]["content_block"]["type"], "web_search_tool_result");
    assert_eq!(starts[2]["index"], 2);
    assert_eq!(starts[2]["content_block"]["type"], "text");
    let lead_id = starts[0]["content_block"]["id"].as_str().unwrap();
    assert!(lead_id.starts_with("srvtoolu_"), "{lead_id}");
    let result = &starts[1]["content_block"]["content"][0];
    assert_eq!(result["title"], "Ruby 3.4 Released");
    assert_eq!(
        result["url"],
        "https://www.ruby-lang.org/en/news/2024/12/25/ruby-3-4-0-released/"
    );
    let partial = events
        .iter()
        .find(|event| {
            event["type"] == "content_block_delta"
                && event["index"] == 0
                && event["delta"]["type"] == "input_json_delta"
        })
        .expect("search input delta");
    let input: Value =
        serde_json::from_str(partial["delta"]["partial_json"].as_str().unwrap()).unwrap();
    assert_eq!(input, json!({"query": "ruby 3.4 release"}));
    let answer_delta = events
        .iter()
        .find(|event| {
            event["type"] == "content_block_delta" && event["delta"]["type"] == "text_delta"
        })
        .expect("answer delta");
    assert_eq!(answer_delta["index"], 2);
    assert_eq!(answer_delta["delta"]["text"], "hello");
    let delta = events
        .iter()
        .find(|event| event["type"] == "message_delta")
        .expect("message_delta");
    assert_eq!(
        delta["usage"]["server_tool_use"],
        json!({"web_search_requests": 1})
    );
    task.abort();
}

#[tokio::test]
async fn a_non_streaming_messages_side_query_prepends_the_blocks_and_search_count() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let searches = Arc::new(AtomicUsize::new(0));
    let search_capture = searches.clone();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let search_capture = search_capture.clone();
        async move {
            let path = uri.path();
            if path.ends_with("/alpha/search") {
                search_capture.fetch_add(1, Ordering::SeqCst);
                return Json(search_answer()).into_response();
            }
            assert!(path.ends_with("/chat/completions"), "unexpected path {path}");
            assert_eq!(body["stream"], true);
            let event = json!({
                "id": "c1",
                "choices": [{"index":0, "delta": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 2},
            });
            ([("content-type", "text/event-stream")], format!("data: {event}\n\ndata: [DONE]\n\n")).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4-pro\n    litellm_params: {{model: openai/gpt-test, api_key: k, api_base: http://{addr}/v1}}\n    model_info: {{id: 22222222, provider: local, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&side_query_request(false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.unwrap();
    assert_eq!(searches.load(Ordering::SeqCst), 1);
    let content = answer["content"].as_array().unwrap();
    assert_eq!(content.len(), 3, "{answer}");
    assert_eq!(content[0]["type"], "server_tool_use");
    assert_eq!(content[1]["type"], "web_search_tool_result");
    assert_eq!(content[2]["type"], "text");
    assert_eq!(content[2]["text"], "hello");
    assert_eq!(
        answer["usage"]["server_tool_use"],
        json!({"web_search_requests": 1})
    );
    task.abort();
}

#[tokio::test]
async fn a_claude_first_deployment_keeps_its_own_search_declaration() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let searches = Arc::new(AtomicUsize::new(0));
    let search_capture = searches.clone();
    let forwarded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = forwarded.clone();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let search_capture = search_capture.clone();
        let capture = capture.clone();
        async move {
            let path = uri.path();
            if path.ends_with("/alpha/search") {
                search_capture.fetch_add(1, Ordering::SeqCst);
                return Json(search_answer()).into_response();
            }
            assert!(path.ends_with("/messages"), "unexpected path {path}");
            capture.lock().unwrap().push(body);
            let mut stream = String::new();
            for event in [
                json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":"claude-test","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ] {
                stream.push_str(&format!(
                    "event: {}\ndata: {}\n\n",
                    event["type"].as_str().unwrap(),
                    event
                ));
            }
            ([("content-type", "text/event-stream")], stream).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4-pro\n    litellm_params: {{model: anthropic/claude-test, api_key: k, api_base: http://{addr}/v1}}\n    model_info: {{id: 33333333, provider: local, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&side_query_request(true))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(searches.load(Ordering::SeqCst), 0);
    let sent = forwarded.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0]["tools"][0]["type"], "web_search_20250305",
        "{sent:?}"
    );
    let prompt = sent[0]["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(!prompt.contains("Ruby 3.4 Released"), "{sent:?}");
    assert!(text.contains("hello"), "{text}");
    assert!(!text.contains("srvtoolu_"), "{text}");
    task.abort();
}

#[tokio::test]
async fn a_route_without_a_search_backend_leaves_the_declaration_alone() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let forwarded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = forwarded.clone();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let path = uri.path();
            if path.ends_with("/alpha/search") {
                return StatusCode::NOT_FOUND.into_response();
            }
            assert!(
                path.ends_with("/chat/completions"),
                "unexpected path {path}"
            );
            capture.lock().unwrap().push(body);
            let mut stream = String::new();
            stream.push_str(&format!(
                "data: {}\n\n",
                json!({"id":"c1","choices":[{"delta":{"role":"assistant","content":"hello"}}]})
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
    // The first deployment is not Claude, but it has no search backend either.
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4-pro\n    litellm_params: {{model: openai/gpt-test, api_key: k, api_base: http://{addr}/v1}}\n    model_info: {{id: 44444444, provider: local, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&side_query_request(true))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("srvtoolu_"), "{text}");
    let sent = forwarded.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    // prepare declined to rewrite the body, so the client's declaration and
    // forced choice still reach the route exactly as they were sent.
    assert_eq!(
        sent[0]["tools"][0]["type"], "web_search_20250305",
        "{:?}",
        sent[0]
    );
    assert_eq!(sent[0]["tool_choice"]["function"]["name"], "web_search");
    task.abort();
}

#[tokio::test]
async fn a_native_messages_route_with_a_proxy_search_rewrites_and_emits_raw_sse() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let forwarded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let searches = Arc::new(AtomicUsize::new(0));
    let capture = forwarded.clone();
    let search_capture = searches.clone();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        let search_capture = search_capture.clone();
        async move {
            let path = uri.path();
            if path.ends_with("/alpha/search") {
                search_capture.fetch_add(1, Ordering::SeqCst);
                assert_eq!(body["commands"]["search_query"][0]["q"], "ruby 3.4 release");
                return Json(search_answer()).into_response();
            }
            assert!(path.ends_with("/messages"), "unexpected path {path}");
            capture.lock().unwrap().push(body);
            let mut stream = String::new();
            for event in [
                json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":"claude-test"}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":3,"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ] {
                stream.push_str(&format!(
                    "event: {}\ndata: {}\n\n",
                    event["type"].as_str().unwrap(),
                    event
                ));
            }
            ([("content-type", "text/event-stream")], stream).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4-pro\n    litellm_params: {{model: openai/gpt-test, api_key: k, api_base: http://{addr}/v1}}\n    model_info: {{id: 55555555, provider: local, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&side_query_request(true))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(searches.load(Ordering::SeqCst), 1);
    let sent = forwarded.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].get("tools").is_none(), "{:?}", sent[0]);
    assert!(sent[0].get("tool_choice").is_none(), "{:?}", sent[0]);
    let prompt = sent[0]["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(prompt.contains("Ruby 3.4 Released"), "{:?}", sent[0]);
    let events = sse_payloads(&text);
    let starts: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "content_block_start")
        .collect();
    assert_eq!(starts.len(), 3, "{events:#?}");
    assert_eq!(starts[0]["content_block"]["type"], "server_tool_use");
    assert_eq!(starts[1]["content_block"]["type"], "web_search_tool_result");
    assert_eq!(starts[2]["index"], 2);
    assert_eq!(starts[2]["content_block"]["type"], "text");
    let answer_delta = events
        .iter()
        .find(|event| {
            event["type"] == "content_block_delta" && event["delta"]["type"] == "text_delta"
        })
        .unwrap();
    assert_eq!(answer_delta["index"], 2);
    assert_eq!(answer_delta["delta"]["text"], "hello");
    let delta = events
        .iter()
        .find(|event| event["type"] == "message_delta")
        .unwrap();
    assert_eq!(
        delta["usage"]["server_tool_use"],
        json!({"web_search_requests": 1})
    );
    task.abort();
}

#[tokio::test]
async fn a_native_messages_route_with_a_proxy_search_prepends_blocks_to_json() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let forwarded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = forwarded.clone();
    let upstream = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            let path = uri.path();
            if path.ends_with("/alpha/search") {
                return Json(search_answer()).into_response();
            }
            assert!(path.ends_with("/messages"), "unexpected path {path}");
            capture.lock().unwrap().push(body);
            Json(json!({
                "id": "m",
                "type": "message",
                "role": "assistant",
                "model": "gpt-test",
                "content": [{"type": "text", "text": "hello"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 3, "output_tokens": 2},
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: deepseek-v4-pro\n    litellm_params: {{model: openai/gpt-test, api_key: k, api_base: http://{addr}/v1}}\n    model_info: {{id: 66666666, provider: local, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&side_query_request(false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.unwrap();
    let sent = forwarded.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].get("tools").is_none(), "{:?}", sent[0]);
    let prompt = sent[0]["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(prompt.contains("Ruby 3.4 Released"), "{:?}", sent[0]);
    let content = answer["content"].as_array().unwrap();
    assert_eq!(content.len(), 3, "{answer}");
    assert_eq!(content[0]["type"], "server_tool_use");
    assert_eq!(content[1]["type"], "web_search_tool_result");
    assert_eq!(content[2]["text"], "hello");
    assert_eq!(
        answer["usage"]["server_tool_use"],
        json!({"web_search_requests": 1})
    );
    task.abort();
}
