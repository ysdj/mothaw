use super::Server;
use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone)]
struct CapturedRequest {
    uri: String,
    body: Value,
}

type Seen = Arc<Mutex<Vec<CapturedRequest>>>;

fn config(addr: std::net::SocketAddr) -> String {
    format!(
        r#"general_settings: {{master_key: client}}
model_list:
 - model_name: LogModel
   litellm_params: {{model: openai/log-upstream, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: a1010101, provider: provider-log, api_key_name: key-log, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
 - model_name: StreamErrorModel
   litellm_params: {{model: openai/stream-error-upstream, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: b2020202, provider: provider-stream-error, api_key_name: key-stream-error, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
 - model_name: ErrorModel
   litellm_params: {{model: openai/error-upstream, api_key: k, api_base: http://{addr}/v1}}
   model_info: {{id: c3030303, provider: provider-error, api_key_name: key-error, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
"#
    )
}

async fn upstream(State(seen): State<Seen>, uri: Uri, Json(body): Json<Value>) -> Response {
    seen.lock().unwrap().push(CapturedRequest {
        uri: uri.to_string(),
        body: body.clone(),
    });
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if model == "error-upstream" {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": {
                    "message": "SECRET_RATE_LIMIT_MESSAGE",
                    "type": "rate_limit_error",
                    "param": null,
                    "code": "rate_limit_exceeded"
                }
            })),
        )
            .into_response();
    }

    if model == "stream-error-upstream" {
        let frame = json!({
            "error": {
                "message": "SECRET_STREAM_ERROR_MESSAGE",
                "type": "upstream_error",
                "code": "stream_failed"
            }
        });
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {frame}\n\n"),
        )
            .into_response();
    }

    if body.get("stream").and_then(Value::as_bool) == Some(true) {
        let content = json!({
            "id": "chatcmpl-gemini-log-stream",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Hello trace"}}]
        });
        let finish = json!({
            "id": "chatcmpl-gemini-log-stream",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        });
        let usage = json!({
            "id": "chatcmpl-gemini-log-stream",
            "object": "chat.completion.chunk",
            "choices": [],
            "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}
        });
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {content}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n"),
        )
            .into_response();
    }

    Json(json!({
        "id": "chatcmpl-gemini-log",
        "object": "chat.completion",
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "Hello trace"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}
    }))
    .into_response()
}

async fn start_upstream() -> (std::net::SocketAddr, Seen, tokio::task::JoinHandle<()>) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(upstream).with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, seen, task)
}

fn payload() -> Value {
    json!({
        "model": "BodyModelIgnoredByPath",
        "contents": [{"role": "user", "parts": [{"text": "look for alpha"}]}],
        "tools": [
            {"function_declarations": [{"name": "lookup", "parameters": {"type": "object"}}]},
            {"function_declarations": [{"name": "fetch", "parameters": {"type": "object"}}]}
        ],
        "generationConfig": {"temperature": 0.2}
    })
}

fn request_records(server: &Server) -> Vec<Value> {
    super::runtime_store::read_records(&server.dir.path().join("recent-requests.jsonl"), 10_000)
        .unwrap()
        .into_iter()
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect()
}

fn route_trace_records(server: &Server) -> Vec<Value> {
    std::fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

async fn wait_for_requests(
    server: &Server,
    description: &str,
    ready: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let records = request_records(server);
        if ready(&records) {
            return records;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {description}: {records:#?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_trace(server: &Server, event: &str) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let records = route_trace_records(server);
        if records.iter().any(|row| row["event"] == event) {
            return records;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for route trace {event}: {records:#?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn terminal_success(records: &[Value]) -> &Value {
    records
        .iter()
        .rev()
        .find(|record| record["status"] == "success")
        .expect("terminal success request log row")
}

fn assert_gemini_log_identity(
    record: &Value,
    call_type: &str,
    upstream_surface: &str,
    stream: bool,
) {
    assert_eq!(record["call_type"], call_type, "{record}");
    assert_eq!(record["client_surface"], "responses", "{record}");
    assert_eq!(record["upstream_surface"], upstream_surface, "{record}");
    assert_eq!(record["stream"], stream, "{record}");
    assert_eq!(record["model_group"], "LogModel", "{record}");
    assert_eq!(record["public_model"], "LogModel", "{record}");
}

#[tokio::test]
async fn non_stream_generate_content_logs_gemini_wire_usage_tools_and_route_trace() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!(
            "{}/v1beta/models/LogModel:generateContent",
            server.base
        ))
        .bearer_auth("client")
        .json(&payload())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["candidates"][0]["content"]["parts"],
        json!([{"text": "Hello trace"}])
    );
    assert_eq!(
        body["usageMetadata"],
        json!({
            "promptTokenCount": 2,
            "candidatesTokenCount": 3,
            "totalTokenCount": 5
        })
    );

    let records = wait_for_requests(&server, "non-stream Gemini terminal row", |rows| {
        rows.iter()
            .any(|row| row["status"] == "success" && row["call_type"] == "agenerate_content")
    })
    .await;
    let terminal = terminal_success(&records);
    assert_gemini_log_identity(terminal, "agenerate_content", "chat", false);
    assert_eq!(terminal["status"], "success", "{terminal}");
    assert_eq!(terminal["deployment_id"], "a1010101", "{terminal}");
    assert_eq!(terminal["provider"], "provider-log", "{terminal}");
    assert_eq!(terminal["api_key_name"], "key-log", "{terminal}");
    assert_eq!(
        terminal["upstream_model"], "openai/log-upstream",
        "{terminal}"
    );
    assert_eq!(terminal["routing_state"], "selected", "{terminal}");
    assert_eq!(terminal["attempt_outcome"], "direct_delivery", "{terminal}");
    assert_eq!(terminal["tool_count"], 2, "{terminal}");
    assert_eq!(terminal["top_level_tool_count"], 2, "{terminal}");
    assert_eq!(terminal["additional_tools_count"], 0, "{terminal}");
    assert_eq!(terminal["tool_origins"], json!(["top_level"]), "{terminal}");
    assert!(terminal.get("tool_types").is_none(), "{terminal}");
    assert_eq!(
        terminal["usage"],
        json!({"input_tokens": 2, "output_tokens": 3, "total_tokens": 5}),
        "{terminal}"
    );

    let traces = wait_for_trace(&server, "selected_deployment").await;
    let selected = traces
        .iter()
        .rev()
        .find(|row| row["event"] == "selected_deployment")
        .expect("selected_deployment trace");
    let request = &selected["request"];
    assert_eq!(request["model"], "LogModel", "{request}");
    assert_eq!(request["model_group"], "LogModel", "{request}");
    assert_eq!(request["deployment_id"], "a1010101", "{request}");
    assert_eq!(request["preview"]["source"], "unknown", "{request}");
    assert_eq!(request["preview"]["latest_user"], "", "{request}");
    assert_eq!(request["tools"]["count"], 2, "{request}");
    assert_eq!(request["tools"]["top_level_count"], 2, "{request}");
    assert_eq!(request["tools"]["additional_tools_count"], 0, "{request}");
    assert_eq!(
        request["tools"]["origins"],
        json!(["top_level"]),
        "{request}"
    );
    assert_eq!(request["tools"]["types"], json!([]), "{request}");
    assert_eq!(request["tools"]["names"], json!([]), "{request}");
    assert_eq!(request["tools"]["has_image_input"], false, "{request}");
    let interface = &request["interface"];
    assert_eq!(interface["client_surface"], "responses", "{request}");
    assert_eq!(interface["effective_upstream_surface"], "chat", "{request}");
    assert!(interface["requested_endpoint"].is_null(), "{request}");
    assert_eq!(interface["call_type"], "agenerate_content", "{request}");
    assert_eq!(interface["stream"], false, "{request}");
    assert_eq!(interface["is_responses_api"], false, "{request}");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].uri, "/v1/chat/completions");
    assert_eq!(seen[0].body["model"], "log-upstream");
    task.abort();
}

#[tokio::test]
async fn stream_generate_content_logs_terminal_success_usage_and_stream_trace() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!(
            "{}/models/LogModel:streamGenerateContent",
            server.base
        ))
        .bearer_auth("client")
        .json(&payload())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("[DONE]"), "{text}");
    let frames = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str::<Value>(data).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 2, "{text}");
    assert_eq!(
        frames[0]["candidates"][0]["content"]["parts"][0]["text"],
        "Hello trace"
    );
    assert_eq!(frames[1]["candidates"][0]["finishReason"], "STOP");
    assert_eq!(frames[1]["usageMetadata"]["totalTokenCount"], 5);

    let records = wait_for_requests(&server, "stream Gemini terminal row", |rows| {
        rows.iter()
            .any(|row| row["status"] == "success" && row["call_type"] == "agenerate_content_stream")
    })
    .await;
    let terminal = terminal_success(&records);
    assert_gemini_log_identity(terminal, "agenerate_content_stream", "chat", true);
    assert_eq!(terminal["status"], "success", "{terminal}");
    assert_eq!(terminal["attempt_outcome"], "direct_delivery", "{terminal}");
    assert_eq!(
        terminal["usage"],
        json!({"input_tokens": 2, "output_tokens": 3, "total_tokens": 5}),
        "{terminal}"
    );
    assert_eq!(
        terminal["time_to_first_token_source"], "stream_output_observed",
        "{terminal}"
    );
    assert!(
        terminal["first_stream_output_at"].as_str().is_some(),
        "{terminal}"
    );
    assert!(
        records
            .iter()
            .all(|record| record["error"]["reason"] != "upstream_stream_empty"),
        "{records:#?}"
    );

    let traces = wait_for_trace(&server, "selected_deployment").await;
    let selected = traces
        .iter()
        .rev()
        .find(|row| row["event"] == "selected_deployment")
        .expect("selected_deployment trace");
    let request = &selected["request"];
    assert_eq!(request["model"], "LogModel", "{request}");
    assert_eq!(request["tools"]["count"], 2, "{request}");
    assert_eq!(
        request["interface"]["call_type"],
        "agenerate_content_stream"
    );
    assert_eq!(request["interface"]["stream"], true);
    assert_eq!(request["interface"]["client_surface"], "responses");
    assert_eq!(request["interface"]["effective_upstream_surface"], "chat");
    assert!(request["interface"]["requested_endpoint"].is_null());

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].body["model"], "log-upstream");
    assert_eq!(seen[0].body["stream"], true);
    task.abort();
}

#[tokio::test]
async fn gemini_recovery_keeps_original_wire_until_max_tokens_without_chat_continuation() {
    for native in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let app = Router::new().fallback(move |State(calls): State<Seen>, uri: Uri, Json(body): Json<Value>| {
            let gate = gate.clone();
            async move {
                let first = {
                    let mut calls = calls.lock().unwrap();
                    calls.push(CapturedRequest { uri: uri.to_string(), body });
                    calls.len() == 1
                };
                if first {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":{"message":"temporarily unavailable"}}))).into_response();
                }
                gate.notified().await;
                let answer = if native {
                    let delta = json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"Recovered"}]}}]});
                    let stop = json!({"candidates":[{"index":0,"finishReason":"MAX_TOKENS"}]});
                    format!("data: {delta}\n\ndata: {stop}\n\n")
                } else {
                    let delta = json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"Recovered"}}]});
                    let stop = json!({"choices":[{"index":0,"delta":{},"finish_reason":"length"}]});
                    format!("data: {delta}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
                };
                ([(header::CONTENT_TYPE, "text/event-stream")], answer).into_response()
            }
        }).with_state(seen.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let raw = if native {
            format!(
                "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: LogModel\n   litellm_params: {{model: gemini/gemini-2.5-flash, api_key: k, api_base: http://{addr}/v1beta}}\n   model_info: {{id: a1010101}}\n"
            )
        } else {
            config(addr)
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("router.yaml"), raw).unwrap();
        std::fs::write(
            dir.path().join("runtime-settings.env"),
            concat!(
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=1\n",
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=0.2\n",
                "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=5\n",
                "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS=0.05\n",
                "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=4\n",
            ),
        )
        .unwrap();
        let server = Server::launch(dir);
        let mut response = server
            .http
            .post(format!(
                "{}/v1beta/models/LogModel:streamGenerateContent?alt=sse",
                server.base
            ))
            .bearer_auth("client")
            .json(&payload())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "native={native}");
        let first = response.chunk().await.unwrap().unwrap();
        let path = server
            .dir
            .path()
            .join(".litellm-runtime/route-recovery-state.json");
        let read_record = || {
            super::runtime_document(&path)["recoveries"]
                .as_object()
                .unwrap()
                .values()
                .next()
                .unwrap()
                .clone()
        };
        let opening = read_record();
        tokio::time::timeout(Duration::from_secs(5), async {
            while seen.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("missing recovery attempt");
        let polling = read_record();
        release.notify_one();
        assert_eq!(opening["exception"]["status_code"], 503, "{opening}");
        assert_eq!(polling["attempt"], 1, "{polling}");
        for record in [&opening, &polling] {
            let request = &record["request"];
            assert_eq!(request["model"], "LogModel", "{record}");
            assert_eq!(request["deployment_id"], "a1010101");
            assert_eq!(
                request["interface"]["call_type"],
                "agenerate_content_stream"
            );
            assert_eq!(request["interface"]["stream"], true);
            assert_eq!(request["interface"]["client_surface"], "responses");
            assert!(request["interface"]["requested_endpoint"].is_null());
            assert_eq!(request["preview"]["source"], "unknown");
            assert_eq!(request["preview"]["latest_user"], "");
            assert_eq!(request["tools"]["count"], 2);
            assert_eq!(request["tools"]["names"], json!([]));
        }
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&first),
            response.text().await.unwrap()
        );
        let data: Vec<Value> = text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        assert_eq!(data.len(), 2, "native={native} {text}");
        assert_eq!(
            data[0]["candidates"][0]["content"]["parts"][0]["text"],
            "Recovered"
        );
        assert_eq!(data[1]["candidates"][0]["finishReason"], "MAX_TOKENS");
        let records = wait_for_requests(&server, "recovered Gemini stream", |rows| {
            rows.iter().any(|row| row["status"] == "success")
        })
        .await;
        let terminal = terminal_success(&records);
        assert_eq!(terminal["call_type"], "agenerate_content_stream");
        assert_eq!(terminal["deployment_id"], "a1010101");
        assert_eq!(terminal["tool_count"], 2);
        let traces = wait_for_trace(&server, "route_recovery_poll_success").await;
        assert!(
            !traces
                .iter()
                .any(|row| row["event"] == "native_stream_continuation_start")
        );
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].uri,
            if native {
                "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
            } else {
                "/v1/chat/completions"
            }
        );
        assert_eq!(calls[0].uri, calls[1].uri);
        assert_eq!(calls[0].body, calls[1].body);
        task.abort();
    }
}

#[tokio::test]
async fn gemini_stream_error_frame_logs_failure_without_leaking_the_upstream_message() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!(
            "{}/v1beta/models/StreamErrorModel:streamGenerateContent",
            server.base
        ))
        .bearer_auth("client")
        .json(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("error"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");

    let records = wait_for_requests(&server, "stream error terminal row", |rows| {
        rows.iter()
            .any(|row| row["status"] == "failure" && row["call_type"] == "agenerate_content_stream")
    })
    .await;
    let terminal = records
        .iter()
        .rev()
        .find(|record| {
            record["status"] == "failure" && record["call_type"] == "agenerate_content_stream"
        })
        .expect("stream failure row");
    assert_eq!(terminal["client_surface"], "responses", "{terminal}");
    assert_eq!(terminal["upstream_surface"], "chat", "{terminal}");
    assert_eq!(terminal["stream"], true, "{terminal}");
    assert_eq!(terminal["attempt_outcome"], "failed", "{terminal}");
    assert_eq!(
        terminal["error"]["reason"], "upstream_stream_error",
        "{terminal}"
    );
    assert!(
        records
            .iter()
            .all(|record| !record.to_string().contains("SECRET_STREAM_ERROR_MESSAGE")),
        "{records:#?}"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
    task.abort();
}

#[tokio::test]
async fn gemini_upstream_http_failure_logs_selected_route_and_error_status() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let response = server
        .http
        .post(format!(
            "{}/v1beta/models/ErrorModel:generateContent",
            server.base
        ))
        .bearer_auth("client")
        .json(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "tools": [{"function_declarations": [{"name": "lookup", "parameters": {}}]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let _ = response.text().await.unwrap();

    let records = wait_for_requests(&server, "upstream failure terminal row", |rows| {
        rows.iter()
            .any(|row| row["status"] == "failure" && row["error"]["status_code"] == 429)
    })
    .await;
    let terminal = records
        .iter()
        .rev()
        .find(|row| row["status"] == "failure" && row["error"]["status_code"] == 429)
        .expect("upstream failure row");
    assert_eq!(terminal["call_type"], "agenerate_content", "{terminal}");
    assert_eq!(terminal["client_surface"], "responses", "{terminal}");
    assert_eq!(terminal["upstream_surface"], "chat", "{terminal}");
    assert_eq!(terminal["stream"], false, "{terminal}");
    assert_eq!(terminal["model_group"], "ErrorModel", "{terminal}");
    assert_eq!(terminal["public_model"], "ErrorModel", "{terminal}");
    assert_eq!(terminal["deployment_id"], "c3030303", "{terminal}");
    assert_eq!(terminal["routing_state"], "selected", "{terminal}");
    assert_eq!(terminal["attempt_outcome"], "failed", "{terminal}");
    assert_eq!(terminal["error"]["type"], "rate_limit_error", "{terminal}");
    assert_eq!(
        terminal["error"]["code"], "rate_limit_exceeded",
        "{terminal}"
    );
    assert_eq!(
        terminal["error"]["reason"], "upstream-status-429",
        "{terminal}"
    );
    assert_eq!(terminal["tool_count"], 1, "{terminal}");
    assert!(
        records
            .iter()
            .all(|record| !record.to_string().contains("SECRET_RATE_LIMIT_MESSAGE")),
        "{records:#?}"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
    task.abort();
}

#[tokio::test]
async fn early_failures_keep_gemini_identity_and_do_not_dispatch() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    for (index, (stream, key, body, status)) in [
        (true, "invalid-local-key", payload(), 401u16),
        (false, "client", json!({"model":42}), 400),
        (false, "client", json!({}), 400),
        (true, "client", json!({}), 500),
        (
            false,
            "client",
            json!({"contents":[],"generationConfig":"bad"}),
            400,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let action = if stream {
            "streamGenerateContent"
        } else {
            "generateContent"
        };
        let response = server
            .http
            .post(format!("{}/models/LogModel:{action}", server.base))
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        let records = wait_for_requests(&server, action, |rows| rows.len() > index).await;
        assert_eq!(records.len(), index + 1);
        let row = records.last().unwrap();
        assert_gemini_log_identity(
            row,
            if stream {
                "agenerate_content_stream"
            } else {
                "agenerate_content"
            },
            "responses",
            stream,
        );
        assert_eq!(row["error"]["status_code"], status);
        assert_eq!(
            row["routing_state"],
            if status == 401 {
                "gateway_auth_rejected"
            } else {
                "unselected"
            }
        );
        assert!(!row.to_string().contains("invalid-local-key"));
    }
    assert!(seen.lock().unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn unselected_gemini_failures_log_original_wire_without_adapted_tool_counts() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let cookie = server.login_cookie().await;

    for (model, action, call_type, stream) in [
        (
            "MissingUnaryModel",
            "generateContent",
            "agenerate_content",
            false,
        ),
        (
            "MissingStreamModel",
            "streamGenerateContent",
            "agenerate_content_stream",
            true,
        ),
    ] {
        let mut request = payload();
        request.as_object_mut().unwrap().remove("model");
        let response = server
            .http
            .post(format!("{}/v1beta/models/{model}:{action}", server.base))
            .bearer_auth("client")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let _ = response.json::<Value>().await.unwrap();
        assert!(
            seen.lock().unwrap().is_empty(),
            "an unconfigured model reached upstream"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let record = loop {
            let view = server.ipc(&cookie, "logs", json!({"tab":"requests"})).await;
            assert_eq!(view["ok"], true, "{view}");
            let found = view["result"]["log"]["records"]
                .as_array()
                .and_then(|rows| {
                    rows.iter()
                        .rev()
                        .find(|row| row["model_group"] == model || row["public_model"] == model)
                        .cloned()
                });
            if let Some(record) = found {
                break record;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "missing unselected request log for {model}: {view:#?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(record["status"], "failure", "{record}");
        assert_eq!(record["call_type"], call_type, "{record}");
        assert_eq!(record["client_surface"], "responses", "{record}");
        assert_eq!(record["upstream_surface"], "responses", "{record}");
        assert_eq!(record["stream"], stream, "{record}");
        assert_eq!(record["model_group"], model, "{record}");
        assert_eq!(record["public_model"], model, "{record}");
        assert_eq!(record["tool_count"], 0, "{record}");
        assert_eq!(record["top_level_tool_count"], 0, "{record}");
        assert_eq!(record["additional_tools_count"], 0, "{record}");
        assert!(record.get("tool_origins").is_none(), "{record}");
        assert!(record.get("tool_types").is_none(), "{record}");
        assert!(record.get("tool_names").is_none(), "{record}");
        assert_eq!(record["routing_state"], "model_not_configured", "{record}");
        assert_eq!(
            record["error"]["reason"], "model-not-configured",
            "{record}"
        );
        assert!(
            record["request_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
    }
    assert!(seen.lock().unwrap().is_empty());
    task.abort();
}
