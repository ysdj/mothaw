use super::*;
use axum::{Json, Router, response::IntoResponse};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn route_trace_records(server: &Server) -> Vec<Value> {
    fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

#[tokio::test]
async fn codex_fast_default_service_tier_injects_priority_and_respects_explicit_tier() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = captured.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let service_tier = body.get("service_tier").cloned().unwrap_or(Value::Null);
            seen.lock().unwrap().push(body);
            Json(json!({
                "id":"resp-fast",
                "object":"response",
                "status":"completed",
                "service_tier": service_tier,
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: FastTier\n   litellm_params: {{model: openai/fast-tier, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let codex_home = server.dir.path().join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    let config = codex_home.join("config.toml");
    fs::write(
        &config,
        "service_tier = \"fast\"\n[features]\nfast_mode = true\n",
    )
    .unwrap();

    let request = |tier: Option<Value>| {
        let mut body = json!({
            "model":"FastTier",
            "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}]
        });
        if let Some(tier) = tier {
            body["service_tier"] = tier;
        }
        body
    };
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .header("user-agent", "Codex Desktop/1.0")
        .header("cookie", "test-cookie=local-only")
        .json(&request(None))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    {
        let requests = captured.lock().unwrap();
        let body = requests.last().unwrap();
        assert!(body.get("proxy_server_request").is_none());
        assert!(!body.to_string().contains("Bearer client"));
        assert!(!body.to_string().contains("local-only"));
    }
    assert_eq!(
        captured.lock().unwrap().last().unwrap()["service_tier"],
        "priority"
    );
    assert!(
        captured
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .get("litellm_metadata")
            .is_none()
    );
    let traces = route_trace_records(&server);
    let injected = traces
        .iter()
        .find(|row| row["event"] == "codex_fast_default_service_tier_injected")
        .expect("missing codex fast-tier injection trace");
    assert_eq!(injected["model_group"], "FastTier");
    assert_eq!(injected["service_tier"], "priority");
    assert_eq!(injected["requested_service_tier"], "priority");
    assert_eq!(injected["codex_fast_default_injected"], true);
    assert_eq!(injected["source"], "codex_config_fast_default");
    let result = traces
        .iter()
        .find(|row| row["event"] == "codex_fast_default_service_tier_result")
        .expect("missing codex fast-tier result trace");
    assert_eq!(result["outcome"], "success");
    assert_eq!(result["upstream_service_tier"], "priority");
    assert_eq!(result["upstream_priority_confirmed"], true);
    assert_eq!(result["priority_rejected_or_unconfirmed"], false);

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .header("user-agent", "Codex Desktop/1.0")
        .json(&request(Some(json!("standard"))))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        captured.lock().unwrap().last().unwrap()["service_tier"],
        "standard"
    );
    assert!(
        captured.lock().unwrap().last().unwrap()["litellm_metadata"]
            .get("codex_fast_default_service_tier")
            .is_none()
    );

    fs::write(
        &config,
        "service_tier = \"fast\"\n[features]\nfast_mode = false\n",
    )
    .unwrap();
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .header("user-agent", "Codex Desktop/1.0")
        .json(&request(None))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        captured
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .get("service_tier")
            .is_none()
    );

    task.abort();
}

#[tokio::test]
async fn codex_fast_default_service_tier_records_stream_completed_result() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(|Json(body): Json<Value>| async move {
        let completed = json!({
            "type": "response.completed",
            "response": {
                "id": "resp-fast-stream",
                "status": "completed",
                "service_tier": body["service_tier"].clone(),
                "output": [{"type":"message","role":"assistant","content":[{"type":"output_text","text":"streamed"}]}]
            }
        });
        ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], format!("data: {completed}\n\n"))
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: FastTierStream\n   litellm_params: {{model: openai/fast-tier-stream, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b2c3d4e5, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let codex_home = server.dir.path().join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(
        codex_home.join("config.toml"),
        "service_tier = \"fast\"\n[features]\nfast_mode = true\n",
    )
    .unwrap();

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .header("user-agent", "Codex Desktop/1.0")
        .json(&json!({"model":"FastTierStream","input":"hello","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("response.completed"));

    let traces = route_trace_records(&server);
    let result = traces
        .iter()
        .find(|row| row["event"] == "codex_fast_default_service_tier_result")
        .expect("missing stream result trace");
    assert_eq!(result["outcome"], "stream_completed");
    assert_eq!(result["upstream_service_tier"], "priority");
    assert_eq!(result["upstream_priority_confirmed"], true);
    assert_eq!(result["priority_rejected_or_unconfirmed"], false);

    task.abort();
}

#[tokio::test]
async fn codex_fast_default_service_tier_records_stream_failure_result() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(|| async {
        let failed = json!({
            "type": "response.failed",
            "response": {"id": "resp-fast-failed", "status": "failed", "error": {"message": "failed"}}
        });
        ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], format!("data: {failed}\n\n"))
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: FastTierStreamFailure\n   litellm_params: {{model: openai/fast-tier-stream-failure, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: d4e5f6a7, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let codex_home = server.dir.path().join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(
        codex_home.join("config.toml"),
        "service_tier = \"fast\"\n[features]\nfast_mode = true\n",
    )
    .unwrap();

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .header("user-agent", "Codex Desktop/1.0")
        .json(&json!({"model":"FastTierStreamFailure","input":"hello","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("response.failed"));

    let traces = route_trace_records(&server);
    let result = traces
        .iter()
        .find(|row| row["event"] == "codex_fast_default_service_tier_result")
        .expect("missing stream failure result trace");
    assert_eq!(result["outcome"], "stream_failure");
    assert_eq!(result["priority_rejected_or_unconfirmed"], true);

    task.abort();
}

#[tokio::test]
async fn codex_fast_default_service_tier_records_failure_result() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(|| async {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":{"message":"SECRET_UPSTREAM_BODY"}})),
        )
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: FastTierFailure\n   litellm_params: {{model: openai/fast-tier-failure, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c3d4e5f6, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let codex_home = server.dir.path().join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(
        codex_home.join("config.toml"),
        "service_tier = \"fast\"\n[features]\nfast_mode = true\n",
    )
    .unwrap();

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .header("user-agent", "Codex Desktop/1.0")
        .json(&json!({"model":"FastTierFailure","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500);

    let traces = route_trace_records(&server);
    let result = traces
        .iter()
        .find(|row| row["event"] == "codex_fast_default_service_tier_result")
        .expect("missing failure result trace");
    assert_eq!(result["outcome"], "failure");
    assert_eq!(result["priority_rejected_or_unconfirmed"], true);
    assert!(!format!("{result:?}").contains("SECRET_UPSTREAM_BODY"));

    task.abort();
}
