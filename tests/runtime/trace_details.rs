use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse};
use serde_json::json;

fn route_trace_records(server: &Server) -> Vec<Value> {
    std::fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

#[tokio::test]
async fn claude_history_reuses_full_prefix_spans_without_moving_cache_marks() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new().route(
        "/v1/messages",
        axum::routing::post(move |Json(body): Json<Value>| {
            send.send(body).unwrap();
            async {
                Json(json!({
                    "id":"msg-history", "type":"message", "role":"assistant",
                    "content":[{"type":"text", "text":"ok"}], "stop_reason":"end_turn",
                    "usage":{"input_tokens":50, "output_tokens":1}
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: History\n   litellm_params: {{model: anthropic/claude-opus-5-5, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let mut histories = Vec::new();
    for (count, sizes) in [(33, vec![8, 8, 8, 11]), (34, vec![8, 8, 8, 8, 4])] {
        let mut blocks: Vec<_> = (0..count)
            .map(|i| json!({"type":"text","text":i.to_string()}))
            .collect();
        blocks[count - 2]["cache_control"] = json!({"type":"ephemeral","ttl":"1h"});
        blocks[count - 1]["cache_control"] = json!({"type":"ephemeral"});
        blocks.extend(["end", "review"].map(|text| json!({"type":"text", "text":text})));
        let response = server.http.post(format!("{}/v1/messages", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"History", "max_tokens":16, "messages":[{"role":"user", "content":blocks}]}))
            .send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.json::<Value>().await.unwrap()["content"][0]["text"],
            "ok"
        );
        let body = recv.try_recv().unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert!(messages.iter().all(|m| m["role"] == "user"));
        let parts = messages.iter().map(|m| m["content"].as_array().unwrap());
        assert_eq!(parts.clone().map(Vec::len).collect::<Vec<_>>(), sizes);
        assert!(parts.flatten().eq(blocks.iter()));
        histories.push(messages.clone());
    }
    assert_eq!(histories[0][..3], histories[1][..3]);
    task.abort();
}

#[tokio::test]
async fn messages_trace_reports_early_cache_marks_without_copying_text_into_input_shape() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/messages",
        axum::routing::post(|| async {
            Json(json!({
                "id":"msg-trace", "type":"message", "role":"assistant",
                "content":[{"type":"text", "text":"ok"}], "stop_reason":"end_turn",
                "usage":{"input_tokens":50, "output_tokens":1}
            }))
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: TraceBlocks\n   litellm_params: {{model: anthropic/claude-test, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1b2c3d4, supports_vision: true, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let mut blocks = vec![json!({"type":"text", "text":"private"}); 50];
    blocks[4]["text"] = json!("privateprivate");
    blocks[5]["cache_control"] = json!({"type":"ephemeral"});
    blocks[49] = json!({"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"YWJj"}});
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"TraceBlocks", "max_tokens":100,
            "messages":[{"role":"user", "content":blocks}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["content"][0]["text"],
        "ok"
    );
    let traces = route_trace_records(&server);
    let event = traces
        .iter()
        .find(|row| row["event"] == "selected_deployment")
        .unwrap();
    assert_eq!(event["deployment"]["id"], "a1b2c3d4");
    let shape = &event["request"]["input_shape"];
    let sample = &shape["sample_items"][0];
    assert_eq!(sample["part_count"], 50);
    assert_eq!(
        sample["cache_breakpoints"],
        json!([{"index":5, "prefix_chars":49}])
    );
    assert_eq!(sample["tail_text_lengths"], json!([7, 7, 7, 7, 7, 0]));
    assert_eq!(sample["largest_text_index"], 4);
    assert!(!shape.to_string().contains("private"));
    task.abort();
}

#[tokio::test]
async fn deployment_failover_trace_carries_original_exception_and_request_summary() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| async move {
        if body.get("model").and_then(Value::as_str) == Some("trace-upstream-two") {
            Json(json!({
                "id":"resp-ok",
                "object":"response",
                "status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"recovered"}]}]
            }))
            .into_response()
        } else {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error":{"message":"please retry after 30 seconds"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: TraceFailover\n   litellm_params: {{model: openai/trace-upstream-one, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, order: 1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: TraceFailover\n   litellm_params: {{model: openai/trace-upstream-two, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b2c3d4e5, order: 2, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    server
        .apply_runtime_setting("YOUNG_ROUTER_ROUTE_TRACE_PREVIEW_CHARS", "80")
        .await;
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"TraceFailover",
            "request_id":"req-trace-detail",
            "metadata":{"session_id":"session-trace-detail","responses_chat_bridge_attempted":true},
            "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"测".repeat(90)}]}],
            "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
            "reasoning":{"effort":"high"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let traces = route_trace_records(&server);
    let event = traces
        .iter()
        .find(|row| row["event"] == "deployment_failover_marked")
        .expect("missing deployment_failover_marked trace");
    assert_eq!(event["request_id"], "req-trace-detail");
    assert_eq!(event["session"]["id"], "session-trace-detail");
    assert_eq!(event["deployment_id"], "a1b2c3d4");
    assert_eq!(event["deployment_order"], 1.0);
    assert!(event.as_object().unwrap().contains_key("route_key"));

    let exception = &event["exception"];
    assert_eq!(exception["status_code"], 500);
    assert_eq!(exception["reason"], "upstream-status-500");
    assert_eq!(exception["failed_deployment_id"], "a1b2c3d4");
    assert_eq!(exception["failed_deployment_order"], 1.0);
    assert_eq!(exception["failed_deployment_surface"], "openai/responses");
    assert!(
        exception["failed_deployment_route_key"].is_null()
            || exception["failed_deployment_route_key"].as_str().is_some()
    );
    assert_eq!(exception["recovery_policy"], "recovery_cooldown");
    assert_eq!(exception["retry_after_seconds"], 30.0);
    assert!(
        exception["text"]
            .as_str()
            .unwrap()
            .contains("retry after 30 seconds")
    );

    let request = &event["request"];
    assert_eq!(request["model"], "TraceFailover");
    assert_eq!(request["model_group"], "TraceFailover");
    assert_eq!(request["deployment_id"], "a1b2c3d4");
    assert_eq!(request["preview"]["source"], "input");
    assert_eq!(request["preview"]["latest_user"], "测".repeat(80));
    assert_eq!(request["preview"]["scan_direction"], "tail");
    assert_eq!(request["preview"]["preview_limit"], 80);
    assert_eq!(request["preview"]["latest_user_truncated"], true);
    assert_eq!(request["preview"]["internal_context_block_count"], 0);
    assert_eq!(request["preview"]["tool_types"], json!(["function"]));
    assert_eq!(request["tools"]["count"], 1);
    assert_eq!(request["tools"]["origins"], json!(["top_level"]));
    assert_eq!(request["tools"]["types"], json!(["function"]));
    assert_eq!(request["tools"]["names"], json!(["lookup"]));
    assert_eq!(
        request["tools"]["exposed"],
        json!([{"type": "function", "name": "lookup"}])
    );
    assert_eq!(request["tools"]["has_image_generation_tool"], false);
    assert_eq!(request["tools"]["has_image_input"], false);
    assert_eq!(request["tools"]["has_web_search_options"], false);
    assert_eq!(request["interface"]["client_surface"], "responses");
    assert_eq!(request["interface"]["requested_endpoint"], "/v1/responses");
    assert_eq!(request["interface"]["is_responses_api"], true);
    assert_eq!(
        request["interface"]["effective_upstream_surface"],
        "responses"
    );
    assert_eq!(request["reasoning"]["effort"], "high");
    assert_eq!(
        request["metadata_flags"]["responses_chat_bridge_attempted"],
        true
    );
    assert_eq!(request["timeouts"]["stream_start_seconds"], 1.0);
    assert!(request["timeouts"]["recovery_max_seconds"].is_number());
    assert_eq!(request["input_shape"]["kind"], "list");
    assert_eq!(request["input_shape"]["item_count"], 1);
    assert_eq!(request["input_shape"]["top_type_counts"]["message"], 1);
    assert_eq!(request["input_shape"]["role_counts"]["user"], 1);
    assert_eq!(request["input_shape"]["content_type_counts"]["list"], 1);
    assert_eq!(
        request["input_shape"]["content_part_type_counts"]["input_text"],
        1
    );
    assert_eq!(request["input_shape"]["total_text_len"], 100);
    assert_eq!(request["input_shape"]["longest_text_len"], 100);
    assert_eq!(request["input_shape"]["p95_text_len"], 100);
    assert_eq!(request["input_shape"]["inline_image_count"], 0);
    assert_eq!(
        request["input_shape"]["sample_items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let selected = traces
        .iter()
        .find(|row| row["event"] == "selected_deployment")
        .expect("missing selected_deployment trace");
    assert_eq!(selected["request_id"], "req-trace-detail");
    assert_eq!(selected["session"]["id"], "session-trace-detail");
    assert_eq!(selected["deployment"]["id"], "a1b2c3d4");
    assert_eq!(selected["deployment"]["surface"], "openai/responses");
    assert_eq!(selected["deployment"]["route_key"], event["route_key"]);
    assert_eq!(selected["target_order"], 1.0);
    assert_eq!(
        selected["request"]["interface"]["requested_endpoint"],
        "/v1/responses"
    );
    assert_eq!(selected["request"]["tools"]["exposed"][0]["name"], "lookup");
    let filtered = traces
        .iter()
        .find(|row| row["event"] == "filter_deployments")
        .expect("missing filter_deployments trace");
    assert_eq!(filtered["model_group"], "TraceFailover");
    assert_eq!(filtered["has_image_generation_tool"], false);
    assert_eq!(filtered["has_web_search_tool"], false);
    assert_eq!(filtered["has_image_input"], false);
    assert_eq!(filtered["healthy"].as_array().unwrap().len(), 2);
    assert_eq!(filtered["after_constraints"].as_array().unwrap().len(), 2);
    assert_eq!(filtered["after_addresses"].as_array().unwrap().len(), 2);
    assert_eq!(filtered["after_cooldown"].as_array().unwrap().len(), 2);
    assert_eq!(filtered["selected_candidates"].as_array().unwrap().len(), 2);
    assert_eq!(filtered["deployment_cooldown_filtered"], false);
    assert_eq!(filtered["deployment_cooldown_deployments"], json!([]));
    assert_eq!(filtered["request"]["model"], "TraceFailover");
    assert_eq!(filtered["request_preview"]["latest_user"], "测".repeat(80));
    assert_eq!(filtered["request"]["input_shape"]["item_count"], 1);
    task.abort();
}

#[tokio::test]
async fn filter_deployments_reports_responses_image_input_filtering() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let app = Router::new().fallback(|| async {
            Json(json!({
                "id":"resp-image-filter",
                "object":"response",
                "status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
            }))
        });
        axum::serve(listener, app).await.unwrap()
    });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: ImageFilterTrace\n   litellm_params: {{model: openai/image-a, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 11111111, order: 1, supports_vision: true, supports_responses_image_input: false, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: ImageFilterTrace\n   litellm_params: {{model: openai/image-b, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 22222222, order: 2, supports_vision: true, supports_responses_image_input: false, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"ImageFilterTrace",
            "input":[{"role":"user","content":[
                {"type":"input_text","text":"read this"},
                {"type":"input_image","image_url":"data:image/png;base64,abc"}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let traces = route_trace_records(&server);
    let filtered = traces
        .iter()
        .find(|row| row["event"] == "filter_deployments")
        .expect("missing filter_deployments trace");
    assert_eq!(filtered["has_image_input"], true);
    assert_eq!(filtered["responses_image_input_filtered"], true);
    assert_eq!(filtered["after_constraints"].as_array().unwrap().len(), 2);
    assert_eq!(filtered["selected_candidates"].as_array().unwrap().len(), 2);
    assert_eq!(filtered["request_preview"]["latest_user"], "read this");
    task.abort();
}

#[tokio::test]
async fn filter_deployments_reports_unresolved_managed_addresses() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let app = Router::new().fallback(|| async {
            Json(json!({
                "id":"resp-address-filter",
                "object":"response",
                "status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
            }))
        });
        axum::serve(listener, app).await.unwrap()
    });
    let env_name = "YR_TRACE_UNRESOLVED_ADDRESS_4F91";
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: AddressFilterTrace\n   litellm_params: {{model: openai/address-a, api_key: k, api_base: os.environ/{env_name}, order: 1}}\n   model_info: {{id: aaaa1111, order: 1, route_key: 'model=AddressFilterTrace / provider=wb / host=os.environ / order=1', upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: AddressFilterTrace\n   litellm_params: {{model: openai/address-b, api_key: k, order: 2}}\n   model_info: {{id: bbbb2222, order: 2, route_key: 'model=AddressFilterTrace / provider=wb / host=os.environ / order=2', upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: AddressFilterTrace\n   litellm_params: {{model: openai/address-c, api_key: k, api_base: 'http://{addr}', order: 3}}\n   model_info: {{id: cccc3333, order: 3, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start_with_env(&raw, &[(env_name.to_owned(), String::new())]);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"AddressFilterTrace","input":"hello address trace"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let traces = route_trace_records(&server);
    let filtered = traces
        .iter()
        .find(|row| row["event"] == "filter_deployments")
        .expect("missing filter_deployments trace");
    assert_eq!(filtered["healthy"].as_array().unwrap().len(), 3);
    assert_eq!(filtered["after_constraints"].as_array().unwrap().len(), 3);
    assert_eq!(filtered["unresolved_address_filtered"], true);
    assert_eq!(filtered["unresolved_address_all_candidates"], false);
    let unresolved = filtered["unresolved_address_deployments"]
        .as_array()
        .unwrap();
    assert_eq!(unresolved.len(), 2);
    assert_eq!(unresolved[0]["id"], "aaaa1111");
    assert_eq!(unresolved[0]["unresolved_environment"], env_name);
    assert_eq!(unresolved[1]["id"], "bbbb2222");
    assert_eq!(unresolved[1]["unresolved_environment"], "");
    assert_eq!(filtered["after_addresses"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["selected_candidates"][0]["id"], "cccc3333");
    task.abort();
}

#[tokio::test]
async fn filter_deployments_reports_saturated_route_concurrency() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let app = Router::new().fallback(|| async {
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-concurrency\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n")
        });
        axum::serve(listener, app).await.unwrap()
    });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: ConcurrencyTrace\n   litellm_params: {{model: openai/concurrency-a, api_key: k, api_base: 'http://{addr}', order: 1}}\n   model_info: {{id: 11111111, order: 1, max_concurrency: 1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: ConcurrencyTrace\n   litellm_params: {{model: openai/concurrency-b, api_key: k, api_base: 'http://{addr}', order: 2}}\n   model_info: {{id: 22222222, order: 2, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/deployment-concurrency.json");
    runtime_store::update_document(&path, |document| {
        document.insert("schema_version".into(), 1.into());
        document.insert(
            "leases".into(),
            json!({"saturated": {"deployment": "id:11111111", "claimed_at": now, "pid": std::process::id() as i64}}),
        );
        document.insert("waiters".into(), json!({}));
    })
    .unwrap();
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"ConcurrencyTrace","stream":true,"input":"hello concurrency trace"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("response.completed"), "{body}");
    let traces = route_trace_records(&server);
    let filtered = traces
        .iter()
        .find(|row| row["event"] == "filter_deployments")
        .expect("missing filter_deployments trace");
    assert_eq!(filtered["after_cooldown"].as_array().unwrap().len(), 2);
    assert_eq!(filtered["concurrency_filtered"], true);
    assert_eq!(filtered["concurrency_all_candidates"], false);
    let saturated = filtered["concurrency_saturated"].as_array().unwrap();
    assert_eq!(saturated.len(), 1);
    assert_eq!(saturated[0]["id"], "11111111");
    assert_eq!(saturated[0]["concurrency_limit"], 1);
    assert_eq!(saturated[0]["concurrency_in_flight"], 1);
    assert_eq!(filtered["selected_candidates"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["selected_candidates"][0]["id"], "22222222");
    task.abort();
}

#[tokio::test]
async fn route_owned_refusal_reason_is_written_to_the_route_trace() {
    use std::sync::{Arc, Mutex};

    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let app = Router::new().fallback(|Json(body): Json<Value>| async move {
            capture
                .lock()
                .unwrap()
                .push(body["model"].as_str().unwrap_or_default().to_owned());
            if body["model"] == "unpriced-a" {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": {
                            "message": "Model demo has not been priced by the administrator yet"
                        }
                    })),
                )
                    .into_response();
            }
            Json(json!({
                "id": "resp-unpriced-failover",
                "object": "response",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "sibling answered"}]
                }]
            }))
            .into_response()
        });
        axum::serve(listener, app).await.unwrap()
    });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: UnpricedTrace\n   litellm_params: {{model: openai/unpriced-a, api_key: k, api_base: 'http://{addr}', order: 1}}\n   model_info: {{id: a1a2a3a4, order: 1, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n - model_name: UnpricedTrace\n   litellm_params: {{model: openai/unpriced-b, api_key: k, api_base: 'http://{addr}', order: 2}}\n   model_info: {{id: b1b2b3b4, order: 2, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"UnpricedTrace","request_id":"req-unpriced-trace","input":"hello"}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    let traces = route_trace_records(&server);
    assert_eq!(status, 200, "{body}\n{traces:#?}");
    assert!(body.contains("sibling answered"), "{body}");
    let event = traces
        .iter()
        .find(|row| row["exception"]["reason"] == "upstream-model-unpriced")
        .unwrap_or_else(|| panic!("missing unpriced exception trace: {traces:#?}"));
    assert_eq!(event["exception"]["failed_deployment_id"], "a1a2a3a4");
    assert_eq!(
        event["exception"]["failed_deployment_surface"],
        "openai/responses"
    );
    assert_eq!(event["request_id"], "req-unpriced-trace");

    // The default failure threshold is two: after the second refusal the
    // unpriced route is parked and the third request goes straight to its
    // sibling.
    let second = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"UnpricedTrace",
            "request_id":"req-unpriced-trace-2",
            "input":"hello"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    let _ = second.text().await.unwrap();
    let cooldowns = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert_eq!(
        cooldowns["cooldowns"]["id:a1a2a3a4"]["last_failure_reason"],
        "request_error"
    );
    let before = calls.lock().unwrap().clone();
    let third = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"UnpricedTrace",
            "request_id":"req-unpriced-trace-3",
            "input":"hello"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(third.status(), 200);
    let _ = third.text().await.unwrap();
    let after = calls.lock().unwrap().clone();
    assert_eq!(after.len(), before.len() + 1, "{after:?}");
    assert_eq!(after.last().map(String::as_str), Some("unpriced-b"));
    task.abort();
}
