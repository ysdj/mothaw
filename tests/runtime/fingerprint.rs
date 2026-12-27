use super::*;

fn route_trace_records(server: &Server) -> Vec<Value> {
    std::fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

#[tokio::test]
async fn claude_client_gate_is_remembered_and_marked_on_later_attempts() {
    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::post,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    let seen = Arc::new(Mutex::new(Vec::<(HeaderMap, Value)>::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/v1/messages",
            post(
                |State((capture, count)): State<
                    (
                        Arc<Mutex<Vec<(HeaderMap, Value)>>>,
                        Arc<AtomicUsize>,
                    ),
                >,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let index = count.fetch_add(1, Ordering::SeqCst);
                    capture.lock().unwrap().push((headers, body));
                    let response: Response = if index < 2 {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({
                                "error":{
                                    "message":"No available accounts: this group only allows Claude Code clients",
                                    "type":"api_error"
                                },
                                "type":"error"
                            })),
                        )
                            .into_response()
                    } else {
                        Json(json!({
                            "id":"msg_1",
                            "type":"message",
                            "role":"assistant",
                            "model":"claude-test",
                            "content":[{"type":"text","text":"ok"}],
                            "stop_reason":"end_turn",
                            "usage":{"input_tokens":1,"output_tokens":1}
                        }))
                        .into_response()
                    };
                    response
                },
            ),
        )
        .with_state((seen.clone(), calls.clone()));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: claude-test\n",
            "    litellm_params:\n",
            "      model: anthropic/claude-test\n",
            "      api_key: fixture\n",
            "      api_base: http://{addr}/v1\n",
            "    model_info:\n",
            "      provider: demo\n",
            "      id: a1b2c3d4\n",
            "      route_key: demo / claude\n",
            "      forward_metadata_to_upstream: true\n",
            "      upstream_url_surface: anthropic\n",
            "      upstream_protocol_mode: fixed\n",
        ),
        addr = addr
    );
    let server = Server::start_with_env(
        &raw,
        &[(
            "YOUNG_ROUTER_CLIENT_FINGERPRINT_TTL_SECONDS".into(),
            "60".into(),
        )],
    );
    let payload = json!({
        "model":"claude-test",
        "request_id":"req-fingerprint",
        "max_tokens":32,
        "messages":[{"role":"user","content":"hello"}],
        "metadata":{"session_id":"session-fingerprint"}
    });
    for expected in [503, 503, 200] {
        let response = server
            .http
            .post(format!("{}/v1/messages", server.base))
            .bearer_auth("client")
            .header("user-agent", "Mozilla/5.0")
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }

    let traces = route_trace_records(&server);
    let recorded = traces
        .iter()
        .find(|row| row["event"] == "client_fingerprint_recorded")
        .expect("missing client_fingerprint_recorded trace");
    assert_eq!(recorded["request_id"], "req-fingerprint");
    assert_eq!(recorded["session"]["id"], "session-fingerprint");
    assert_eq!(recorded["deployment_id"], "a1b2c3d4");
    assert_eq!(recorded["route_key"], "demo / claude");
    assert_eq!(recorded["profile"], "claude-code");
    assert_eq!(recorded["expires_in_seconds"].as_f64(), Some(60.0));

    let applied = traces
        .iter()
        .filter(|row| row["event"] == "client_fingerprint_applied")
        .collect::<Vec<_>>();
    assert_eq!(applied.len(), 2, "{traces:#?}");
    let first_applied = applied[0];
    assert_eq!(first_applied["request_id"], "req-fingerprint");
    assert_eq!(first_applied["session"]["id"], "session-fingerprint");
    assert_eq!(first_applied["deployment_id"], "a1b2c3d4");
    assert_eq!(first_applied["route_key"], "demo / claude");
    assert_eq!(first_applied["profile"], "claude-code");
    assert_eq!(
        first_applied["header_marks"],
        json!(["User-Agent", "anthropic-beta", "x-app"])
    );
    assert_eq!(first_applied["body_marks"], json!(["system", "metadata"]));
    assert_eq!(first_applied["anthropic_wire"], true);

    let gate_exception = traces
        .iter()
        .find(|row| {
            row["event"] == "deployment_failover_marked"
                && row["exception"]["reason"] == "upstream-client-identity-required"
        })
        .expect("missing client identity refusal trace");
    assert_eq!(gate_exception["exception"]["recovery_policy"], "recovery");

    // A real client that already carries every mark is left alone and must not
    // manufacture another applied trace.
    let already_marked = json!({
        "model":"claude-test",
        "request_id":"req-fingerprint",
        "max_tokens":32,
        "messages":[{"role":"user","content":"hello"}],
        "system":[{"type":"text","text":"You are Claude Code."}],
        "metadata":{
            "model_info":{"forward_metadata_to_upstream":true},
            "session_id":"session-fingerprint",
            "user_id":"{\"device_id\":\"real\"}"
        }
    });
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .header("user-agent", "claude-cli/9.9.9 (external, cli)")
        .header("x-app", "cli")
        .header("anthropic-beta", "claude-code-20250219")
        .json(&already_marked)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let after_marks = route_trace_records(&server);
    let applied_after = after_marks
        .iter()
        .filter(|row| row["event"] == "client_fingerprint_applied")
        .collect::<Vec<_>>();
    assert_eq!(applied_after.len(), applied.len(), "{applied_after:#?}");

    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[0].0["user-agent"], "Mozilla/5.0");
    assert!(seen[0].0.get("x-app").is_none());
    for (headers, body) in &seen[1..3] {
        assert_eq!(headers["user-agent"], "claude-cli/2.1.309 (external, cli)");
        assert_eq!(headers["x-app"], "cli");
        assert_eq!(headers["anthropic-beta"], "claude-code-20250219");
        assert!(
            body["system"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("x-anthropic-billing-header:")
        );
        let user_id: Value =
            serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(user_id["device_id"].as_str().unwrap().len(), 64);
    }
    task.abort();
}
