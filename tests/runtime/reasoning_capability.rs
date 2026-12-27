use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse};
use std::sync::{Arc, Mutex};

fn route_trace_records(server: &Server) -> Vec<Value> {
    std::fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

fn has_reasoning_fields(body: &Value) -> bool {
    if body.get("reasoning").is_some() || body.get("reasoning_effort").is_some() {
        return true;
    }
    if body
        .get("output_config")
        .and_then(Value::as_object)
        .is_some_and(|config| config.contains_key("effort"))
    {
        return true;
    }
    ["extra_body", "litellm_params"].into_iter().any(|key| {
        body.get(key)
            .and_then(Value::as_object)
            .is_some_and(|container| {
                container.contains_key("reasoning")
                    || container.contains_key("reasoning_effort")
                    || container
                        .get("output_config")
                        .and_then(Value::as_object)
                        .is_some_and(|config| config.contains_key("effort"))
            })
    })
}

fn chat_completion_ok() -> Value {
    json!({
        "id": "chatcmpl-reasoning-compat",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
}

fn google_thinking_level(body: &Value) -> Option<&str> {
    body["extra_body"]["extra_body"]["google"]["thinking_config"]["thinking_level"].as_str()
}

#[tokio::test]
async fn configured_unknown_route_accepts_reasoning_without_a_cost_map_entry() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send(body).unwrap();
            Json(json!({
                "id":"chatcmpl-reasoning-capability",
                "object":"chat.completion",
                "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: UnknownReasoner\n   litellm_params: {{model: openai/deepseek-v4.1-flash, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"UnknownReasoner",
            "input":"hi",
            "reasoning":{"effort":"high","summary":"auto"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let forwarded = rx.recv().await.unwrap();
    assert_eq!(forwarded["reasoning_effort"], "high");
    task.abort();
}

#[tokio::test]
async fn glm_flash_relay_ladder_is_published_and_high_is_forwarded_as_max() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send(body).unwrap();
            Json(json!({
                "id":"chatcmpl-glm-reasoning",
                "object":"chat.completion",
                "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: glm-5.3-flash\n    litellm_params: {{model: openai/glm-5.3-flash, api_base: http://{addr}, custom_llm_provider: sisct2}}\n    model_info: {{id: a1b2c3d4, provider: sisct2, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);

    let models: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "glm-5.3-flash")
        .unwrap_or_else(|| panic!("missing glm row: {models}"));
    assert_eq!(row["supported_efforts"], json!(["low", "high", "max"]));
    assert_eq!(row["default_reasoning_level"], "low");

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "glm-5.3-flash",
            "input": "hi",
            "reasoning": {"effort": "high", "summary": "auto"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let forwarded = rx.recv().await.unwrap();
    assert_eq!(forwarded["reasoning_effort"], "max");

    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "glm-5.3-flash",
            "messages": [{"role":"user","content":"hi"}],
            "reasoning_effort": "off"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let forwarded = rx.recv().await.unwrap();
    assert_eq!(forwarded["reasoning_effort"], "low");

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "glm-5.3-flash",
            "input": "hi",
            "reasoning": {"effort": "disabled", "summary": "auto"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let forwarded = rx.recv().await.unwrap();
    assert!(forwarded.get("reasoning_effort").is_none(), "{forwarded}");
    assert!(
        !serde_json::to_string(&forwarded)
            .unwrap()
            .contains("disabled")
    );

    let audit = server
        .ipc(
            &server.login_cookie().await,
            "logs",
            json!({"tab":"route-trace"}),
        )
        .await;
    let records = audit["result"]["log"]["records"].as_array().unwrap();
    assert!(records.iter().any(|row| {
        row["event"] == "reasoning_unspecified_effort_normalized"
            && row["public_model"] == "glm-5.3-flash"
    }));
    task.abort();
}

#[tokio::test]
async fn reasoning_configuration_rejection_replays_strip_and_remembers_shape() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body.clone());
            if has_reasoning_fields(&body) {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"invalid_request_error: model plain-model does not have a known thinking configuration"}})),
                )
                    .into_response()
            } else {
                Json(chat_completion_ok()).into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: PlainReasoner\n   litellm_params: {{model: openai/plain-model, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 1234abcd, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start_with_env(
        &raw,
        &[(
            "YOUNG_ROUTER_REASONING_COMPAT_TTL_SECONDS".to_owned(),
            "1800".to_owned(),
        )],
    );

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "PlainReasoner",
            "input": "hi",
            "reasoning": {"effort": "high", "summary": "auto"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:#?}");
    assert!(has_reasoning_fields(&seen[0]), "{:#?}", seen[0]);
    assert_eq!(seen[0]["reasoning_effort"], "high");
    assert!(!has_reasoning_fields(&seen[1]), "{:#?}", seen[1]);

    let document = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    let saved = &document["reasoning_parameters_compat"]["id:1234abcd"];
    assert_eq!(saved["status"], "compat");
    assert_eq!(saved["mode"], "strip");
    assert_eq!(saved["deployment_id"], "1234abcd");
    assert!(saved["expires_at"].as_f64().unwrap() > saved["detected_at"].as_f64().unwrap());

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "PlainReasoner",
            "input": "again",
            "reasoning": {"effort": "high", "summary": "auto"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "{seen:#?}");
    assert!(!has_reasoning_fields(&seen[2]), "{:#?}", seen[2]);

    let traces = route_trace_records(&server);
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_retry_start"
            && row["deployment_id"] == "1234abcd"
            && row["mode"] == "strip"
    }));
    assert_eq!(
        traces
            .iter()
            .filter(|row| row["event"] == "reasoning_parameters_compat_recorded")
            .count(),
        1
    );
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_recorded"
            && row["deployment_id"] == "1234abcd"
            && row["cache_key"] == "id:1234abcd"
            && row["mode"] == "strip"
            && row["ttl_seconds"] == 1800.0
    }));
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_cache_hit"
            && row["deployment_id"] == "1234abcd"
            && row["cache_key"] == "id:1234abcd"
    }));
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_applied"
            && row["deployment_id"] == "1234abcd"
            && row["mode"] == "strip"
    }));
    task.abort();
}

#[tokio::test]
async fn gemini_reasoning_rejection_remembers_google_thinking_level() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body.clone());
            if has_reasoning_fields(&body) {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"OpenAIException - model \"[次]gemini-3.8-flash\" does not have a known gemini thinking configuration"}})),
                )
                    .into_response()
            } else if google_thinking_level(&body).is_some() {
                Json(chat_completion_ok()).into_response()
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"missing google thinking config"}})),
                )
                    .into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3.8-flash\n   litellm_params: {{model: openai/gemini-3.8-flash, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: baa28073, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3.8-flash",
            "input": "hi",
            "reasoning": {"effort": "high", "summary": "auto"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:#?}");
    assert_eq!(seen[0]["reasoning_effort"], "high");
    assert!(!has_reasoning_fields(&seen[1]), "{:#?}", seen[1]);
    assert_eq!(google_thinking_level(&seen[1]), Some("high"));

    let document = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert_eq!(
        document["reasoning_parameters_compat"]["id:baa28073"]["mode"],
        "google_thinking_level"
    );

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3.8-flash",
            "input": "again",
            "reasoning": {"effort": "low", "summary": "auto"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "{seen:#?}");
    assert!(!has_reasoning_fields(&seen[2]), "{:#?}", seen[2]);
    assert_eq!(google_thinking_level(&seen[2]), Some("low"));

    let traces = route_trace_records(&server);
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_retry_start"
            && row["mode"] == "google_thinking_level"
    }));
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_recorded"
            && row["mode"] == "google_thinking_level"
    }));
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_cache_hit"
            && row["deployment_id"] == "baa28073"
    }));
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_applied"
            && row["mode"] == "google_thinking_level"
    }));
    task.abort();
}

#[tokio::test]
async fn gemini_native_reasoning_refusal_falls_back_to_strip_replay() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body.clone());
            if has_reasoning_fields(&body) {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"OpenAIException - model \"gemini-3.9-flash\" does not have a known gemini thinking configuration"}})),
                )
                    .into_response()
            } else if google_thinking_level(&body).is_some() {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"unsupported reasoning effort: \"high\""}})),
                )
                    .into_response()
            } else {
                Json(chat_completion_ok()).into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3.9-flash\n   litellm_params: {{model: openai/gemini-3.9-flash, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: c1d2e3f4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3.9-flash",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "{seen:#?}");
    assert!(has_reasoning_fields(&seen[0]));
    assert_eq!(google_thinking_level(&seen[1]), Some("high"));
    assert!(!has_reasoning_fields(&seen[2]), "{:#?}", seen[2]);
    assert!(seen[2].get("extra_body").is_none(), "{:#?}", seen[2]);

    let document = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert_eq!(
        document["reasoning_parameters_compat"]["id:c1d2e3f4"]["mode"],
        "strip"
    );
    let traces = route_trace_records(&server);
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_retry_error"
            && row["mode"] == "google_thinking_level"
    }));
    assert_eq!(
        traces
            .iter()
            .filter(|row| row["event"] == "reasoning_parameters_compat_retry_start")
            .map(|row| row["mode"].as_str().unwrap_or_default())
            .collect::<Vec<_>>(),
        vec!["google_thinking_level", "strip"]
    );
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_recorded" && row["mode"] == "strip"
    }));
    task.abort();
}

#[tokio::test]
async fn reasoning_effort_refusal_is_replayed_and_traced_as_request_error() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body.clone());
            if has_reasoning_fields(&body) {
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error":{"message":"OpenAIException - invalid requested reasoning effort: ***.***.effort has invalid value \"disabled\" (request id: 20261214140842)"}})),
                )
                    .into_response()
            } else {
                Json(chat_completion_ok()).into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: EffortReasoner\n   litellm_params: {{model: openai/effort-model, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: e84be291, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "EffortReasoner",
            "input": "hi",
            "reasoning": {"effort": "max", "summary": "detailed"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:#?}");
    assert!(has_reasoning_fields(&seen[0]), "{:#?}", seen[0]);
    assert!(!has_reasoning_fields(&seen[1]), "{:#?}", seen[1]);

    let traces = route_trace_records(&server);
    let retry = traces
        .iter()
        .find(|row| row["event"] == "reasoning_parameters_compat_retry_start")
        .unwrap_or_else(|| panic!("{traces:#?}"));
    assert_eq!(retry["mode"], "strip");
    assert_eq!(retry["exception"]["reason"], "reasoning-effort-unsupported");
    assert_eq!(retry["exception"]["recovery_policy"], "error");
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_recorded" && row["mode"] == "strip"
    }));
    task.abort();
}

#[tokio::test]
async fn reasoning_parameter_replays_stop_after_one_strip_and_keep_last_error() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body);
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"invalid_request_error: model plain-model does not have a known thinking configuration"}})),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: AlwaysRefuses\n   litellm_params: {{model: openai/plain-model, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: d4e5f6a7, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "AlwaysRefuses",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:#?}");
    assert!(has_reasoning_fields(&seen[0]));
    assert!(!has_reasoning_fields(&seen[1]));
    let traces = route_trace_records(&server);
    assert_eq!(
        traces
            .iter()
            .filter(|row| row["event"] == "reasoning_parameters_compat_retry_start")
            .count(),
        1
    );
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_retry_error" && row["mode"] == "strip"
    }));
    assert!(
        !traces
            .iter()
            .any(|row| { row["event"] == "reasoning_parameters_compat_recorded" })
    );
    task.abort();
}

#[tokio::test]
async fn messages_output_config_effort_uses_the_served_ladder_and_forwards_the_mapped_tier() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send(body).unwrap();
            Json(chat_completion_ok()).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: glm-5.3-flash\n    litellm_params: {{model: openai/glm-5.3-flash, api_base: http://{addr}, custom_llm_provider: sisct2}}\n    model_info: {{id: a1b2c3d4, provider: sisct2, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);

    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "glm-5.3-flash",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "output_config": {"effort": "high"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let forwarded = rx.recv().await.unwrap();
    assert_eq!(forwarded["reasoning_effort"], "max", "{forwarded}");
    assert!(forwarded.get("output_config").is_none(), "{forwarded}");

    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "glm-5.3-flash",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "output_config": {"effort": "medium"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let forwarded = rx.recv().await.unwrap();
    assert_eq!(forwarded["reasoning_effort"], "max", "{forwarded}");

    // The same reconciliation reads the OpenAI-style tier spelling on this
    // wire too, and the mapped tier reaches the Chat upstream unchanged.
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "glm-5.3-flash",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let forwarded = rx.recv().await.unwrap();
    assert_eq!(forwarded["reasoning_effort"], "max", "{forwarded}");
    task.abort();
}

#[tokio::test]
async fn messages_gemini_reasoning_rejection_replays_google_then_strip_and_caches_the_shape() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body.clone());
            if has_reasoning_fields(&body) {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"OpenAIException - model \"[次]gemini-3.8-flash\" does not have a known gemini thinking configuration"}})),
                )
                    .into_response()
            } else if google_thinking_level(&body).is_some() {
                Json(chat_completion_ok()).into_response()
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"missing google thinking config"}})),
                )
                    .into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: gemini-3.8-flash\n   litellm_params: {{model: openai/gemini-3.8-flash, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: baa28073, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);

    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3.8-flash",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "output_config": {"effort": "high"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:#?}");
    assert!(has_reasoning_fields(&seen[0]), "{:#?}", seen[0]);
    assert!(!has_reasoning_fields(&seen[1]), "{:#?}", seen[1]);
    assert_eq!(google_thinking_level(&seen[1]), Some("high"));

    let document = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert_eq!(
        document["reasoning_parameters_compat"]["id:baa28073"]["mode"],
        "google_thinking_level"
    );

    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "gemini-3.8-flash",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "again"}],
            "output_config": {"effort": "low"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "{seen:#?}");
    assert!(!has_reasoning_fields(&seen[2]), "{:#?}", seen[2]);
    assert_eq!(google_thinking_level(&seen[2]), Some("low"));

    let traces = route_trace_records(&server);
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_cache_hit"
            && row["deployment_id"] == "baa28073"
    }));
    task.abort();
}

#[tokio::test]
async fn messages_reasoning_configuration_rejection_strips_output_config_and_remembers_it() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body.clone());
            if has_reasoning_fields(&body) {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"message":"invalid_request_error: model plain-model does not have a known thinking configuration"}})),
                )
                    .into_response()
            } else {
                Json(chat_completion_ok()).into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: MessagesPlain\n   litellm_params: {{model: openai/plain-model, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: 2234abcd, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start_with_env(
        &raw,
        &[(
            "YOUNG_ROUTER_REASONING_COMPAT_TTL_SECONDS".to_owned(),
            "1800".to_owned(),
        )],
    );

    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "MessagesPlain",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "output_config": {"effort": "high"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:#?}");
    assert!(has_reasoning_fields(&seen[0]), "{:#?}", seen[0]);
    assert!(!has_reasoning_fields(&seen[1]), "{:#?}", seen[1]);
    assert!(seen[1].get("output_config").is_none(), "{:#?}", seen[1]);

    let document = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-cooldowns.json"),
    );
    assert_eq!(
        document["reasoning_parameters_compat"]["id:2234abcd"]["mode"],
        "strip"
    );

    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "MessagesPlain",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "again"}],
            "output_config": {"effort": "high"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "{seen:#?}");
    assert!(!has_reasoning_fields(&seen[2]), "{:#?}", seen[2]);

    let traces = route_trace_records(&server);
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_cache_hit"
            && row["deployment_id"] == "2234abcd"
    }));
    assert!(traces.iter().any(|row| {
        row["event"] == "reasoning_parameters_compat_applied"
            && row["deployment_id"] == "2234abcd"
            && row["mode"] == "strip"
    }));
    task.abort();
}

#[tokio::test]
async fn registered_routes_stay_native_and_only_the_explicit_non_streaming_model_is_faked() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let capture = capture.clone();
        async move {
            capture.lock().unwrap().push(body.clone());
            if body["model"] == "gpt-5-pro" {
                Json(json!({
                    "id": "resp_fake",
                    "object": "response",
                    "created_at": 1,
                    "status": "completed",
                    "model": "gpt-5-pro",
                    "output": [{
                        "id": "msg_fake",
                        "type": "message",
                        "status": "completed",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "Hello world, this is a test."}]
                    }],
                    "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
                }))
                .into_response()
            } else {
                (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_native\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
                        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_native\",\"output_index\":0,\"content_index\":0,\"delta\":\"native answer\"}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_native\",\"status\":\"completed\",\"output\":[{\"id\":\"msg_native\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"native answer\"}]}]}}\n\n",
                        "data: [DONE]\n\n"
                    ),
                )
                    .into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: NativeRoute\n    litellm_params: {{model: openai/deepseek-v4.1-flash, api_base: http://{addr}}}\n    model_info: {{id: 11a2b3c4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n  - model_name: Gpt5Pro\n    litellm_params: {{model: openai/gpt-5-pro, api_base: http://{addr}}}\n    model_info: {{id: 22a2b3c4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model": "NativeRoute", "input": "hi", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response
            .headers()
            .get("content-type")
            .is_some_and(|value| value.to_str().unwrap().contains("text/event-stream"))
    );
    let native_text = response.text().await.unwrap();
    assert!(
        native_text.contains("response.output_text.delta"),
        "{native_text}"
    );
    assert!(native_text.contains("native answer"), "{native_text}");

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model": "Gpt5Pro", "input": "hi", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response
            .headers()
            .get("content-type")
            .is_some_and(|value| value.to_str().unwrap().contains("text/event-stream"))
    );
    let fake_text = response.text().await.unwrap();
    let frames: Vec<&str> = fake_text.trim_end().split("\n\n").collect();
    assert_eq!(frames.last(), Some(&"data: [DONE]"));
    let deltas: Vec<String> = frames[..frames.len() - 2]
        .iter()
        .filter_map(|frame| serde_json::from_str::<Value>(frame.strip_prefix("data: ")?).ok())
        .filter(|event| event["type"] == "response.output_text.delta")
        .map(|event| event["delta"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        deltas,
        vec!["Hello", " worl", "d, th", "is is", " a te", "st."]
    );
    let completed: Value =
        serde_json::from_str(frames[frames.len() - 2].strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(completed["type"], "response.completed");
    assert_eq!(completed["response"]["id"], "resp_fake");

    let seen = calls.lock().unwrap().clone();
    let native = seen
        .iter()
        .find(|body| body["model"] == "deepseek-v4.1-flash")
        .unwrap_or_else(|| panic!("{seen:#?}"));
    assert_eq!(native["stream"], true, "{native:#?}");
    let fake = seen
        .iter()
        .find(|body| body["model"] == "gpt-5-pro")
        .unwrap_or_else(|| panic!("{seen:#?}"));
    assert!(fake.get("stream").is_none(), "{fake:#?}");

    let traces = route_trace_records(&server);
    assert!(
        traces.iter().any(|row| {
            row["event"] == "openai_responses_fake_stream"
                && row["model"] == "openai/deepseek-v4.1-flash"
                && row["provider"] == "openai"
                && row["fake"] == false
                && row["source"] == "registered-native-streaming"
        }),
        "{traces:#?}"
    );
    assert!(
        traces.iter().any(|row| {
            row["event"] == "openai_responses_fake_stream"
                && row["model"] == "openai/gpt-5-pro"
                && row["provider"] == "openai"
                && row["fake"] == true
                && row["source"] == "litellm"
        }),
        "{traces:#?}"
    );
    task.abort();
}
