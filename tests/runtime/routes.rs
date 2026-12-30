use super::*;

#[tokio::test]
async fn clearing_a_whitespace_route_remark_removes_the_saved_metadata_field() {
    let config = r#"
general_settings: {master_key: client}
providers:
  primary:
    api_base: https://example.test/v1
    api_keys: [{name: default, value: fixture-key}]
model_list:
  - model_name: sol
    litellm_params:
      model: openai/sol
      api_base: https://example.test/v1
      api_key: fixture-key
      order: 1
    model_info:
      id: '00000001'
      provider: primary
      remark: First route
"#;
    let server = Server::start(config);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let patched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "providers_models",
                    "type": "model.patch",
                    "payload": {
                        "provider_id": "primary",
                        "model_id": "00000001",
                        "patch": {"remark": "   \n  "}
                    }
                }
            }),
        )
        .await;
    assert_eq!(patched["ok"], true, "{patched}");
    let revision = patched["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain": "providers_models", "revision": revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");

    let saved: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert!(saved["model_list"][0]["model_info"].get("remark").is_none());
}

#[tokio::test]
async fn route_remark_rejects_non_text_and_over_limit_values_without_staging_them() {
    let server = Server::start(
        r#"
general_settings: {master_key: client}
providers:
  primary:
    api_base: https://example.test/v1
model_list:
  - model_name: sol
    litellm_params: {model: openai/sol, api_base: https://example.test/v1}
    model_info: {id: '00000001', provider: primary, remark: keep}
"#,
    );
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    for remark in [json!(20260101), json!("x".repeat(2001))] {
        let reply = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision": revision,
                    "action": {
                        "domain":"providers_models",
                        "type":"model.patch",
                        "payload": {
                            "provider_id":"primary",
                            "model_id":"00000001",
                            "patch":{"remark":remark}
                        }
                    }
                }),
            )
            .await;
        assert_eq!(reply["ok"], false, "{reply}");
    }
    let saved = fs::read_to_string(server.dir.path().join("router.yaml")).unwrap();
    assert!(saved.contains("remark: keep"), "{saved}");
}

#[tokio::test]
async fn a_new_model_stays_unbound_until_the_user_selects_a_provider_key() {
    use axum::{Json, Router, http::HeaderMap, routing::post};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = tokio::sync::oneshot::channel::<String>();
    let sender = std::sync::Arc::new(std::sync::Mutex::new(Some(sender)));
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap| {
            let sender = sender.clone();
            async move {
                let authorization = headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                if let Ok(mut sender) = sender.lock()
                    && let Some(sender) = sender.take()
                {
                    let _ = sender.send(authorization);
                }
                Json(json!({
                    "id":"chatcmpl-fixture",
                    "object":"chat.completion",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
                }))
            }
        }),
    );
    let upstream_task = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });
    let raw = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  novai:\n    api_base: {origin}/v1\n    api_keys: [{{name: x, value: fixture-key}}]\nmodel_list: []\n"
    );
    let server = Server::start(&raw);
    let cookie = server.login_cookie().await;
    let added = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{
                "domain":"providers_models","type":"model.add","payload":{
                    "provider_id":"novai",
                    "model":{"name":"novai-model","upstream_model":"novai-model","enabled":true,"order":0}
                }
            }}),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
    let revision = added["result"]["revision"].as_u64().unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    let model = &provider["models"][0];
    let model_id = model["id"].as_str().unwrap().to_owned();
    let key_id = provider["key_states"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(model["api_key_name"], "");
    assert_eq!(model["provider_key_id"], "");

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let current = server.ipc(&cookie, "snapshot", json!({})).await;
    let bound = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":current["result"]["snapshot"]["revision"],"action":{
                "domain":"providers_models","type":"model.patch","payload":{
                    "provider_id":"novai","model_id":model_id,"patch":{"api_key_name":"x"}
                }
            }}),
        )
        .await;
    assert_eq!(bound["ok"], true, "{bound}");
    let bound_snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let bound_model = &bound_snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        [0]["models"][0];
    assert_eq!(bound_model["provider_key_id"], key_id);
    assert_eq!(bound_model["api_key_name"], "x");
    let unbound = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":bound["result"]["revision"],"action":{
                "domain":"providers_models","type":"model.patch","payload":{
                    "provider_id":"novai","model_id":model_id,"patch":{"provider_key_id":"","api_key_name":""}
                }
            }}),
        )
        .await;
    assert_eq!(unbound["ok"], true, "{unbound}");
    let unbound_snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let unbound_model = &unbound_snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        [0]["models"][0];
    assert_eq!(unbound_model["api_key_name"], "");
    assert_eq!(unbound_model["provider_key_id"], "");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":unbound["result"]["revision"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"novai-model","messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "ok"
    );
    assert_eq!(receiver.await.unwrap(), "Bearer fixture-key");
    upstream_task.abort();
}

#[tokio::test]
async fn route_remark_preserves_written_text_and_accepts_the_character_limit() {
    let server = Server::start(
        r#"
general_settings: {master_key: client}
providers:
  primary: {api_base: https://example.test/v1}
model_list:
  - model_name: sol
    litellm_params: {model: openai/sol, api_base: https://example.test/v1}
    model_info: {id: '00000001', provider: primary}
"#,
    );
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let current = initial["result"]["snapshot"]["revision"].as_u64().unwrap();
    let written = "  第一条备份线路\n2026-01 开通  ";
    let patch = |revision, remark: Value| {
        json!({
            "revision": revision,
            "action": {
                "domain":"providers_models",
                "type":"model.patch",
                "payload": {
                    "provider_id":"primary",
                    "model_id":"00000001",
                    "patch":{"remark":remark}
                }
            }
        })
    };
    let written_reply = server
        .ipc(&cookie, "dispatch", patch(current, json!(written)))
        .await;
    assert_eq!(written_reply["ok"], true, "{written_reply}");
    let staged = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        staged["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"][0]["remark"],
        written,
        "{staged}"
    );
    let at_limit = server
        .ipc(
            &cookie,
            "dispatch",
            patch(
                written_reply["result"]["revision"].as_u64().unwrap(),
                json!("y".repeat(2000)),
            ),
        )
        .await;
    assert_eq!(at_limit["ok"], true, "{at_limit}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "domain":"providers_models",
                "revision":at_limit["result"]["revision"]
            }),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        saved["model_list"][0]["model_info"]["remark"],
        "y".repeat(2000)
    );
    let listing = server.catalog().await;
    let row = listing["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "sol")
        .unwrap();
    assert!(row.get("remark").is_none());
    assert!(row.get("description").is_none());
}
