use super::Server;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    response::Response,
    routing::post,
};
use futures_util::StreamExt;
use serde_json::json;
use std::fs;
use std::time::Duration;

#[tokio::test]
async fn snapshot_and_actions_expose_the_log_workspace_contract() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    for tab in [
        "service",
        "actions",
        "requests",
        "route-trace",
        "recovery",
        "online-usage",
        "scheduled-tasks",
    ] {
        assert_eq!(snapshot["result"]["snapshot"]["logs"][tab]["tab"], tab);
        assert_eq!(
            snapshot["result"]["snapshot"]["domains"]["logs"]["tabs"][tab]["tab"],
            tab
        );
    }
    assert!(snapshot["result"]["snapshot"]["action_summaries"].is_object());
    assert_eq!(
        snapshot["result"]["snapshot"]["projected_revision"],
        snapshot["result"]["snapshot"]["revision"]
    );
    for domain in ["codex", "claude", "clients"] {
        assert_eq!(
            snapshot["result"]["snapshot"]["domains"][domain]["domain"], domain,
            "missing {domain} domain snapshot"
        );
        assert!(snapshot["result"]["snapshot"]["domains"][domain]["revision"].is_u64());
    }
    for key in [
        "auto_start_state",
        "auto_update_enabled",
        "launch_background_state",
        "port_conflict",
        "route_recovery",
        "state",
        "webdav",
    ] {
        assert!(
            snapshot["result"]["snapshot"]["service"].get(key).is_some(),
            "missing service.{key}"
        );
    }
    for key in [
        "api_mode",
        "client_available",
        "config_exists",
        "custom_models_exists",
        "default_model",
        "gateway_enabled",
        "gateway_url",
        "raw_editor_available",
        "validation_errors",
        "warnings",
    ] {
        assert!(
            snapshot["result"]["snapshot"]["domains"]["antigravity"]
                .get(key)
                .is_some(),
            "missing domains.antigravity.{key}"
        );
    }

    for menu_action in ["open-general-settings", "open-providers-models"] {
        let reply = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "action": {
                        "domain": "logs",
                        "type": "logs.record_menu_action",
                        "payload": {"tab": "actions", "menu_action": menu_action}
                    }
                }),
            )
            .await;
        assert_eq!(reply["ok"], true, "{reply}");
    }

    let filtered = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action": {
                    "domain": "logs",
                    "type": "logs.set_filter",
                    "payload": {"tab": "actions", "filter": "providers"}
                }
            }),
        )
        .await;
    assert_eq!(filtered["ok"], true, "{filtered}");

    let actions = server.ipc(&cookie, "logs", json!({"tab": "actions"})).await;
    assert_eq!(actions["result"]["log"]["filter"], "providers");
    let records = actions["result"]["log"]["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert!(
        records[0]
            .as_str()
            .unwrap()
            .ends_with("[INFO] open-providers-models")
    );

    let paused = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action": {
                    "domain": "logs",
                    "type": "logs.pause",
                    "payload": {"tab": "requests"}
                }
            }),
        )
        .await;
    assert_eq!(paused["ok"], true, "{paused}");
    let requests = server
        .ipc(&cookie, "logs", json!({"tab": "requests"}))
        .await;
    assert_eq!(requests["result"]["log"]["paused"], true);
    assert!(requests["result"]["log"].get("has_older").is_none());
}

#[tokio::test]
async fn requests_log_load_older_prepends_one_history_page_over_ipc() {
    // Migrated from young-router/tests/test_core_logs.py::
    // test_request_tab_opens_on_one_page_and_loads_older_pages_on_request.
    let dir = tempfile::tempdir().unwrap();
    let mut history = String::new();
    for index in 0..1200 {
        history.push_str(
            &json!({
                "time":format!("2026-08-01T{:02}:{:02}:00Z", index / 60, index % 60),
                "request_id":format!("row-{index}"),
                "status":"success"
            })
            .to_string(),
        );
        history.push('\n');
    }
    fs::write(dir.path().join("recent-requests.jsonl"), history).unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let first = server.ipc(&cookie, "logs", json!({"tab":"requests"})).await;
    assert_eq!(first["ok"], true, "{first}");
    let first_log = &first["result"]["log"];
    assert_eq!(first_log["line_count"], 300, "{first_log}");
    assert_eq!(first_log["page_rows"], 300, "{first_log}");
    assert_eq!(first_log["has_older"], true, "{first_log}");
    let first_records = first_log["records"].as_array().unwrap().clone();
    assert_eq!(first_records[0]["request_id"], "row-900");
    assert_eq!(first_records[299]["request_id"], "row-1199");

    let loaded = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.load_older",
                    "payload":{"tab":"requests"}
                }
            }),
        )
        .await;
    assert_eq!(loaded["ok"], true, "{loaded}");

    let second = server.ipc(&cookie, "logs", json!({"tab":"requests"})).await;
    assert_eq!(second["ok"], true, "{second}");
    let second_log = &second["result"]["log"];
    assert_eq!(second_log["line_count"], 600, "{second_log}");
    assert_eq!(second_log["page_rows"], 600, "{second_log}");
    assert_eq!(second_log["has_older"], false, "{second_log}");
    let second_records = second_log["records"].as_array().unwrap();
    assert_eq!(second_records[0]["request_id"], "row-600");
    assert_eq!(second_records[599]["request_id"], "row-1199");

    assert_eq!(&second_records[300..], first_records.as_slice());
}

#[tokio::test]
async fn log_search_uses_each_browser_clock_and_keeps_sessions_independent() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("recent-requests.jsonl"),
        concat!(
            r#"{"time":"2026-08-01T11:59:00Z","request_id":"early","status":"success"}"#,
            "\n",
            r#"{"time":"2026-08-01T19:59:00Z","request_id":"late","status":"success"}"#,
            "\n",
        ),
    )
    .unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let server = Server::launch(dir);
    let shanghai = server.login_cookie().await;
    let new_york = server.login_cookie().await;
    for (cookie, filter) in [(&shanghai, "19:59:00"), (&new_york, "08-01 15:59:00")] {
        let filtered = server
            .ipc(
                cookie,
                "dispatch",
                json!({"action":{
                    "domain":"logs", "type":"logs.set_filter",
                    "payload":{"tab":"requests", "filter":filter}
                }}),
            )
            .await;
        assert_eq!(filtered["ok"], true, "{filtered}");
    }
    let mut revision = None;
    for (cookie, zone, expected) in [
        (&shanghai, "Asia/Shanghai", "early"),
        (&new_york, "America/New_York", "late"),
        (&shanghai, "UTC", "late"),
    ] {
        let mut params = json!({"tab":"requests", "time_zone":zone});
        if cookie == &shanghai
            && let Some(previous) = revision
        {
            params["revision"] = json!(previous);
        }
        let view = server.ipc(cookie, "logs", params).await;
        assert_eq!(view["ok"], true, "{view}");
        let rows = view["result"]["log"]["records"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{zone}");
        assert_eq!(rows[0]["request_id"], expected, "{zone}");
        if cookie == &shanghai {
            revision = view["result"]["revision"].as_u64();
        }
    }
}

#[tokio::test]
async fn unauthorized_request_logs_gateway_auth_rejected_routing_state() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("not-the-master-key")
        .json(&json!({"model":"any","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let view = server.ipc(&cookie, "logs", json!({"tab":"requests"})).await;
    assert_eq!(view["ok"], true, "{view}");
    let records = view["result"]["log"]["records"].as_array().unwrap();
    let record = records.last().expect("unauthorized request log row");
    assert_eq!(record["routing_state"], "gateway_auth_rejected", "{record}");
    assert_eq!(record["status"], "failure", "{record}");
    assert_eq!(
        record["error"]["reason"], "local-gateway-auth-rejected",
        "{record}"
    );
}

#[tokio::test]
async fn unknown_model_request_logs_model_not_configured_routing_state() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("sk-young-router")
        .json(&json!({"model":"definitely-not-configured","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let view = server.ipc(&cookie, "logs", json!({"tab":"requests"})).await;
    assert_eq!(view["ok"], true, "{view}");
    let records = view["result"]["log"]["records"].as_array().unwrap();
    let record = records.last().expect("unknown model request log row");
    assert_eq!(record["routing_state"], "model_not_configured", "{record}");
    assert_eq!(record["status"], "failure", "{record}");
    assert_eq!(
        record["error"]["reason"], "model-not-configured",
        "{record}"
    );
}

#[tokio::test]
async fn fully_cooled_down_group_logs_no_available_deployment_routing_state() {
    let cooldown_file =
        std::env::temp_dir().join(format!("yr-cooldowns-{}.json", std::process::id()));
    let server = Server::start_with_env(
        include_str!("../../config.example.yaml"),
        &[
            (
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FILE".to_string(),
                cooldown_file.to_string_lossy().into_owned(),
            ),
            (
                "YOUNG_ROUTER_RECOVERY_MAX_SECONDS".to_string(),
                "0".to_string(),
            ),
        ],
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    super::runtime_store::update_document(&cooldown_file, |doc| {
        doc.insert(
            "cooldowns".into(),
            json!({
                "id:a1b2c3d4": {
                    "deployment_id": "a1b2c3d4",
                    "cooldown_until": now + 300.0,
                    "failures": 2,
                    "last_failure_at": now,
                    "last_failure_reason": "server"
                }
            }),
        );
    })
    .unwrap();
    let cookie = server.login_cookie().await;
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("sk-young-router")
        .json(&json!({"model":"default-chat","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert!(!response.status().is_success(), "{}", response.status());
    let _ = response.text().await;
    let view = server.ipc(&cookie, "logs", json!({"tab":"requests"})).await;
    assert_eq!(view["ok"], true, "{view}");
    let records = view["result"]["log"]["records"].as_array().unwrap();
    let record = records
        .iter()
        .rev()
        .find(|row| row["routing_state"].is_string())
        .expect("cooldown request log row");
    assert_eq!(
        record["routing_state"], "no_available_deployment",
        "{record}"
    );
    assert_eq!(
        record["error"]["reason"], "no-available-deployment",
        "{record}"
    );
    let _ = std::fs::remove_file(&cooldown_file);
}

pub(super) fn request_records(server: &Server) -> Vec<serde_json::Value> {
    super::runtime_store::read_records(&server.dir.path().join("recent-requests.jsonl"), 10_000)
        .unwrap()
        .into_iter()
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect()
}

#[tokio::test]
async fn successful_non_streaming_request_logs_terminal_usage_and_route_fields() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            Json(json!({
                "id":"chat-1",
                "object":"chat.completion",
                "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                "usage":{
                    "prompt_tokens":900,
                    "completion_tokens":4,
                    "total_tokens":904,
                    "prompt_tokens_details":{"cached_tokens":640}
                }
            }))
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: public-chat\n   litellm_params: {{model: openai/upstream-chat, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1111111, provider: provider-a, api_key_name: key-a, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"public-chat","messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let _ = response.text().await.unwrap();

    let records = request_records(&server);
    let pending = records
        .iter()
        .find(|record| record["status"] == "pending")
        .expect("pending pre-call row");
    assert_eq!(pending["request_id"], records.last().unwrap()["request_id"]);
    assert_eq!(pending["started_at"], pending["ts"]);
    assert_eq!(pending["stream"], false);
    assert_eq!(pending["upstream_stream"], true);
    let terminal = records.last().expect("terminal request row");
    assert_eq!(terminal["upstream_stream"], true);
    assert_eq!(terminal["upstream_format"], "json");
    assert_eq!(terminal["status"], "success");
    assert_eq!(terminal["deployment_id"], "a1111111");
    assert_eq!(terminal["provider"], "provider-a");
    assert_eq!(terminal["upstream_model"], "openai/upstream-chat");
    assert_eq!(terminal["client_surface"], "chat");
    assert_eq!(terminal["upstream_surface"], "chat");
    assert_eq!(terminal["routing_state"], "selected");
    assert_eq!(terminal["attempt_outcome"], "direct_delivery");
    assert!(terminal["duration_ms"].as_u64().is_some());
    assert_eq!(terminal["usage"]["input_tokens"], 900);
    assert_eq!(terminal["usage"]["output_tokens"], 4);
    assert_eq!(terminal["usage"]["cache_read_tokens"], 640);
    task.abort();
}

#[tokio::test]
async fn messages_stream_combines_cache_and_incremental_usage() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route("/v1/messages", post(|| async {
        let events = [
            json!({"type":"message_start","message":{"type":"message","role":"assistant","content":[],"usage":{"input_tokens":4,"cache_read_input_tokens":185800,"cache_creation_input_tokens":3600,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ];
        let body = events.iter().map(|e| format!("event: {}\ndata: {e}\n\n",e["type"].as_str().unwrap())).collect::<String>();
        ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], body)
    }));
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: anthropic/claude-opus-5-6, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b2222222}}\n"
    ));
    let response = server.http.post(format!("{}/v1/messages",server.base)).bearer_auth("client")
        .json(&json!({"model":"Native","stream":true,"max_tokens":32,"messages":[{"role":"user","content":"hello"}]})).send().await.unwrap();
    assert!(response.text().await.unwrap().contains("message_stop"));
    let records = request_records(&server);
    let row = records.last().unwrap();
    assert_eq!(row["status"], "success");
    let stages = [
        "dispatch_ms",
        "upstream_headers_ms",
        "upstream_first_chunk_ms",
        "time_to_first_token_ms",
    ]
    .map(|key| row[key].as_u64().unwrap());
    assert!(stages.is_sorted());
    assert_eq!(
        row["usage"],
        json!({"input_tokens":189404,"cache_read_tokens":185800,"cache_write_tokens":3600,"output_tokens":7,"total_tokens":189411})
    );
    task.abort();
}

#[tokio::test]
async fn streaming_request_logs_progress_ttft_and_terminal_usage() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/responses",
        post(|| async {
            let body = concat!(
                "event: response.created\n",
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\",\"object\":\"response\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-1\",\"object\":\"response\",\"status\":\"completed\",\"output\":[{\"id\":\"msg-1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":12,\"output_tokens\":1,\"total_tokens\":13}}}\n\n"
            );
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], body)
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/native, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b2222222, provider: provider-a, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Native",
            "stream":true,
            "input":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let _ = response.text().await.unwrap();

    let records = request_records(&server);
    assert!(records.iter().any(|record| record["status"] == "pending"));
    assert!(
        records
            .iter()
            .any(|record| { record["status"] == "stream" && record["heartbeat"] == true })
    );
    let terminal = records.last().expect("terminal stream row");
    assert_eq!(terminal["status"], "success");
    assert_eq!(terminal["stream"], true);
    assert_eq!(terminal["client_surface"], "responses");
    assert_eq!(terminal["upstream_surface"], "responses");
    assert_eq!(terminal["usage"]["input_tokens"], 12);
    assert_eq!(terminal["usage"]["output_tokens"], 1);
    assert_eq!(
        terminal["time_to_first_token_source"],
        "stream_output_observed"
    );
    assert!(terminal["time_to_first_token_ms"].as_u64().is_some());
    assert!(terminal["first_stream_output_at"].as_str().is_some());
    task.abort();
}

#[tokio::test]
async fn chat_bridge_logs_the_raw_upstream_generation_window() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let chunks = vec![
        (0, Bytes::from_static(b"data: {\"id\":\"chat-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"hidden\"},\"finish_reason\":null}]}\n\n")),
        (60, Bytes::from_static(b"data: {\"id\":\"chat-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":null}]}\n\n")),
        (60, Bytes::from_static(b"data: {\"id\":\"chat-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" more\"},\"finish_reason\":null}]}\n\n")),
        (10, Bytes::from_static(b"data: {\"id\":\"chat-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n")),
        (0, Bytes::from_static(b"data: {\"id\":\"chat-1\",\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":24,\"total_tokens\":34}}\n\n")),
        (0, Bytes::from_static(b"data: [DONE]\n\n")),
    ];
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let stream =
                futures_util::stream::iter(chunks.clone()).then(|(delay, chunk)| async move {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    Ok::<Bytes, axum::Error>(chunk)
                });
            async move {
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Bridge\n   litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1111111, provider: provider-a, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Bridge",
            "stream": true,
            "input": [{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let _ = response.text().await.unwrap();

    let records = request_records(&server);
    let terminal = records.last().expect("terminal request row");
    assert_eq!(terminal["status"], "success", "{terminal}");
    assert_eq!(terminal["client_surface"], "responses");
    assert_eq!(terminal["upstream_surface"], "chat");
    assert_eq!(terminal["usage"]["output_tokens"], 24);
    let start = terminal["token_generation_start_ms"].as_u64().unwrap();
    let end = terminal["token_generation_end_ms"].as_u64().unwrap();
    assert!(start < end, "{terminal}");
    // Hidden reasoning begins upstream generation well before the Responses
    // client can see the bridge's first visible text.
    assert!(
        terminal["time_to_first_token_ms"].as_u64().unwrap() > start,
        "{terminal}"
    );
    task.abort();
}

#[tokio::test]
async fn client_dropped_stream_is_closed_as_aborted() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let stream = futures_util::stream::once(async {
                Ok::<Bytes, axum::Error>(Bytes::from_static(
                    b"data: {\"id\":\"chat-1\",\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                ))
            })
            .chain(futures_util::stream::pending());
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap()
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Chat\n   litellm_params: {{model: openai/demo, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: c3333333, provider: provider-a, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let mut response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Chat",
            "stream":true,
            "messages":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.chunk().await.unwrap().is_some());
    drop(response);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let records = request_records(&server);
        if let Some(last) = records.last()
            && last["status"] == "aborted"
        {
            assert_eq!(last["aborted"]["reason"], "client_disconnect");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{records:#?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    task.abort();
}

#[tokio::test]
async fn failed_request_logs_route_error_without_the_upstream_message_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error":{
                        "type":"rate_limit_error",
                        "code":"rate_limit_exceeded",
                        "message":"SECRET_ERROR_BODY rate limit"
                    }
                })),
            )
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Chat\n   litellm_params: {{model: openai/demo, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: e5555555, provider: provider-a, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Chat","messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let _ = response.text().await.unwrap();
    let lines = super::runtime_store::read_records(
        &server.dir.path().join("recent-requests.jsonl"),
        10_000,
    )
    .unwrap();
    assert!(lines.iter().all(|line| !line.contains("SECRET_ERROR_BODY")));
    let terminal: serde_json::Value = lines
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .last()
        .expect("failure request row");
    assert_eq!(terminal["status"], "failure");
    assert_eq!(terminal["attempt_outcome"], "failed");
    assert_eq!(terminal["error"]["status_code"], 429);
    assert_eq!(terminal["error"]["code"], "rate_limit_exceeded");
    assert_eq!(terminal["error"]["reason"], "upstream-status-429");
    task.abort();
}

#[tokio::test]
async fn output_limit_compatibility_trace_carries_reason_and_response_summary() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/responses",
        post(|| async {
            let body = concat!(
                "event: response.created\n",
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\",\"object\":\"response\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                "event: response.incomplete\n",
                "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp-1\",\"object\":\"response\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[{\"id\":\"msg-1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"partial\"}]},{\"id\":\"fc-1\",\"type\":\"function_call\",\"call_id\":\"call-1\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"/private/a.js\\\",\\\"line_start\\\":20,\\\"limit\\\":29}\"}]}}\n\n"
            );
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], body)
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Native\n   litellm_params: {{model: openai/native, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: d4444444, provider: provider-a, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Native",
            "stream":true,
            "input":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let _ = response.text().await.unwrap();

    let log = fs::read_to_string(server.dir.path().join("server.log")).unwrap();
    let trace = log
        .lines()
        .filter_map(|line| {
            line.split_once("litellm_route_trace ")
                .map(|(_, tail)| tail)
        })
        .filter_map(|body| serde_json::from_str::<serde_json::Value>(body).ok())
        .find(|row| row["event"] == "responses_stream_output_limit_incomplete_completed_compat")
        .expect("output-limit compatibility trace");
    assert_eq!(trace["reason"], "max_output_tokens");
    assert_eq!(trace["response"]["tool_calls"]["count"], 1);
    assert_eq!(
        trace["response"]["tool_calls"]["calls"][0]["name"],
        "read_file"
    );
    assert_eq!(
        trace["response"]["tool_calls"]["calls"][0]["numeric_ranges"],
        json!({"line_start": 20, "limit": 29})
    );
    assert_eq!(trace["response"]["tool_calls"]["truncated"], false);
    task.abort();
}
