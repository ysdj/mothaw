use super::*;
use axum::{Json, Router, routing::post};

fn login_config() -> String {
    r#"providers:
  codex:
    enabled: true
    api_base: https://chatgpt.com/backend-api/codex
    x-young-router-provider-auth:
      kind: openai_login
      credential_ref: acct-1
    auth_accounts:
      - ref: acct-1
        label: primary
        enabled: true
model_list:
  - model_name: codex-model
    litellm_params:
      model: chatgpt/gpt-6
      api_base: https://chatgpt.com/backend-api/codex
      api_key: young-router-auth:acct-1
    model_info:
      id: 1234abcd
      provider: codex
      auth_account_ref: acct-1
      upstream_url_surface: openai/responses
      upstream_protocol_mode: fixed
general_settings:
  master_key: sk-router-test
"#
    .to_owned()
}

#[tokio::test]
async fn provider_auth_status_is_session_bound_and_never_returns_tokens() {
    let server = Server::start(&login_config());
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_kind"], "openai_login");
    assert_eq!(provider["auth_accounts"][0]["ref"], "acct-1");
    assert!(provider["auth_accounts"][0].get("access_token").is_none());
    let status = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.auth_status",
                    "payload":{"provider_id":"codex","account_ref":"acct-1"}
                }
            }),
        )
        .await;
    assert_eq!(status["ok"], true, "{status}");
    let summary = &status["result"]["action_summary"];
    assert_eq!(summary["operation"], "service_provider_auth_status");
    assert_eq!(summary["auth_status"], "signed_out");
    assert_eq!(summary["configured"], false);
    assert!(summary.get("access_token").is_none());

    let forbidden = server
        .http
        .post(format!("{}/ipc", server.base))
        .json(&json!({
            "protocol_version":1,
            "request_id":"no-cookie",
            "method":"dispatch",
            "params":{
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.auth_status",
                    "payload":{"provider_id":"codex","account_ref":"acct-1"}
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn provider_auth_rejects_unowned_accounts_without_network_access() {
    let server = Server::start(&login_config());
    let cookie = server.login_cookie().await;
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.auth_status",
                    "payload":{"provider_id":"codex","account_ref":"other-account"}
                }
            }),
        )
        .await;
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["error"]["code"], "provider_auth_failed");
}

#[tokio::test]
async fn provider_auth_logout_removes_only_the_selected_account() {
    let raw = r#"providers:
  codex-one:
    enabled: true
    api_base: https://chatgpt.com/backend-api/codex
    x-young-router-provider-auth: {kind: openai_login, credential_ref: acct-one}
    auth_accounts: [{ref: acct-one, enabled: true}]
  codex-two:
    enabled: true
    api_base: https://chatgpt.com/backend-api/codex
    x-young-router-provider-auth: {kind: openai_login, credential_ref: acct-two}
    auth_accounts: [{ref: acct-two, enabled: true}]
model_list: []
general_settings: {master_key: sk-router-test}
"#
    .to_owned();
    let server = Server::start(&raw);
    let auth_dir = server.dir.path().join(".litellm-runtime/provider-auth");
    let first_dir = auth_dir.join("chatgpt/acct-one");
    let second_dir = auth_dir.join("chatgpt/acct-two");
    fs::create_dir_all(&first_dir).unwrap();
    fs::create_dir_all(&second_dir).unwrap();
    let expiry = chrono::Utc::now().timestamp() + 3600;
    fs::write(
        first_dir.join("auth.json"),
        json!({"access_token":"synthetic-account-one","refresh_token":"synthetic-refresh-one","expires_at":expiry}).to_string(),
    )
    .unwrap();
    fs::write(
        second_dir.join("auth.json"),
        json!({"access_token":"synthetic-account-two","refresh_token":"synthetic-refresh-two","expires_at":expiry}).to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;

    for (provider, account) in [("codex-one", "acct-one"), ("codex-two", "acct-two")] {
        let result = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"action":{"domain":"providers_models","type":"service_provider.auth_status","payload":{"provider_id":provider,"account_ref":account}}}),
            )
            .await;
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(
            result["result"]["action_summary"]["auth_status"],
            "signed_in"
        );
    }

    let logout = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"action":{"domain":"providers_models","type":"service_provider.auth_logout","payload":{"provider_id":"codex-one","account_ref":"acct-one"}}}),
        )
        .await;
    assert_eq!(logout["ok"], true, "{logout}");
    assert!(!first_dir.join("auth.json").exists());
    assert!(second_dir.join("auth.json").exists());
    let state = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        state["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
        false
    );
    let stored: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert!(
        stored["providers"]["codex-one"]["auth_accounts"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert_eq!(
        stored["providers"]["codex-two"]["auth_accounts"][0]["ref"],
        "acct-two"
    );
    let sibling = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"action":{"domain":"providers_models","type":"service_provider.auth_status","payload":{"provider_id":"codex-two","account_ref":"acct-two"}}}),
        )
        .await;
    assert_eq!(
        sibling["result"]["action_summary"]["auth_status"],
        "signed_in"
    );
}

#[tokio::test]
async fn provider_auth_token_is_never_sent_to_an_untrusted_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, mut receiver) = tokio::sync::oneshot::channel::<String>();
    let sender = std::sync::Arc::new(std::sync::Mutex::new(Some(sender)));
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: axum::http::HeaderMap| {
            let sender = sender.clone();
            async move {
            let authorization = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let account = headers
                .get("ChatGPT-Account-Id")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            if let Ok(mut sender) = sender.lock()
                && let Some(sender) = sender.take()
            {
                let _ = sender.send(format!("{authorization}|{account}"));
            }
            Json(json!({"id":"chatcmpl-auth","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}))
        }}),
    );
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        r#"providers:
  codex:
    api_base: http://{address}/v1
    x-young-router-provider-auth: {{kind: openai_login, credential_ref: acct-1}}
    auth_accounts: [{{ref: acct-1, enabled: true}}]
model_list:
  - model_name: codex-model
    litellm_params: {{model: chatgpt/gpt-6, api_base: http://{address}/v1, api_key: 'young-router-auth:acct-1'}}
    model_info: {{id: 1234abcd, provider: codex, auth_account_ref: acct-1, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
general_settings: {{master_key: sk-router-test}}
"#
    );
    let mut server = Server::start(&raw);
    let auth_dir = server.dir.path().join(".litellm-runtime/provider-auth");
    let account_dir = auth_dir.join("chatgpt/acct-1");
    fs::create_dir_all(&account_dir).unwrap();
    fs::write(
        account_dir.join("auth.json"),
        json!({"access_token":"provider-access-secret","refresh_token":"provider-refresh-secret","expires_at":chrono::Utc::now().timestamp()+3600,"account_id":"codex-account"}).to_string(),
    )
    .unwrap();
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("sk-router-test")
        .json(&json!({"model":"codex-model","messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(receiver.try_recv().is_err());
    server.child.kill().ok();
    upstream_task.abort();
}

#[tokio::test]
async fn account_roster_lookup_routes_account_ref_to_the_account_path() {
    let server = Server::start(&login_config());
    let auth_dir = server.dir.path().join(".litellm-runtime/provider-auth");
    let account_dir = auth_dir.join("chatgpt/acct-1");
    fs::create_dir_all(&account_dir).unwrap();
    fs::write(
        account_dir.join("auth.json"),
        json!({
            "access_token": "synthetic-account-token",
            "account_id": "acct-1",
            "refresh_token": "synthetic-refresh",
            "expires_at": chrono::Utc::now().timestamp() + 3600
        })
        .to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;

    // An account the provider does not own is refused before any network read.
    let unowned = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":"codex","account_ref":"other-account"}
                }
            }),
        )
        .await;
    assert_eq!(unowned["ok"], false, "{unowned}");
    assert_eq!(unowned["error"]["code"], "domain_error");
    assert_eq!(
        unowned["error"]["message"],
        "The selected account is no longer available"
    );
}

#[tokio::test]
async fn signing_out_every_openai_account_clears_the_account_list() {
    let raw = r#"providers:
  codex:
    enabled: true
    api_base: https://chatgpt.com/backend-api/codex
    x-young-router-provider-auth: {kind: openai_login, credential_ref: acct-one}
    auth_accounts: [{ref: acct-one, enabled: true}, {ref: acct-two, enabled: true}]
    api_keys: []
model_list:
  - model_name: second-account-route
    litellm_params: {model: chatgpt/gpt-5.4, api_base: https://chatgpt.com/backend-api/codex, api_key: young-router-auth:acct-two}
    model_info: {id: 1234abcd, provider: codex, auth_account_ref: acct-two, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}
  - model_name: default-route
    litellm_params: {model: chatgpt/gpt-5.1, api_base: https://chatgpt.com/backend-api/codex, api_key: young-router-auth:acct-one}
    model_info: {id: 5678efab, provider: codex, auth_account_ref: acct-one, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}
general_settings: {master_key: sk-router-test}
"#;
    let server = Server::start(raw);
    let cookie = server.login_cookie().await;
    let response = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"action":{"domain":"providers_models","type":"service_provider.auth_logout","payload":{"provider_id":"codex"}}}),
        )
        .await;
    assert_eq!(response["ok"], true, "{response}");
    let summary = &response["result"]["action_summary"];
    assert_eq!(summary["operation"], "service_provider_auth_logout");
    assert_eq!(summary["auth_status"], "signed_out");
    assert!(summary.get("account_ref").is_none(), "{summary}");

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_accounts"], json!([]), "{provider}");
    assert!(provider["key_states"].as_array().is_none_or(Vec::is_empty));

    let server = Server::start(raw);
    let cookie = server.login_cookie().await;
    let response = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"providers_models",
                    "type":"provider_auth_logout",
                    "payload":{
                        "provider_id":"codex",
                        "account_ref":"",
                        "credential_ref":"acct-one"
                    }
                }
            }),
        )
        .await;
    assert_eq!(response["ok"], true, "{response}");
    assert!(
        response["result"]["action_summary"]
            .get("account_ref")
            .is_none()
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_accounts"], json!([]), "{provider}");
}

#[tokio::test]
async fn provider_projection_and_activation_use_live_chatgpt_credentials() {
    use base64::Engine;
    let server = Server::start(&login_config());
    let auth_dir = server
        .dir
        .path()
        .join(".litellm-runtime/provider-auth/chatgpt/acct-1");
    fs::create_dir_all(&auth_dir).unwrap();
    let identity = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({"email":"primary@example.com","https://api.openai.com/auth":{"chatgpt_account_id":"account-id"}})
            .to_string(),
    );
    fs::write(
        auth_dir.join("auth.json"),
        json!({
            "access_token":"synthetic-account-token",
            "id_token":format!("header.{identity}.signature"),
            "refresh_token":"synthetic-refresh",
            "expires_at":chrono::Utc::now().timestamp() + 3600
        })
        .to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_status"], "signed_in", "{provider}");
    assert_eq!(provider["auth_configured"], true, "{provider}");
    assert_eq!(provider["auth_active"], false, "{provider}");
    assert_eq!(
        provider["auth_account"], "primary@example.com",
        "{provider}"
    );
    assert_eq!(
        provider["accounts"][0],
        json!({
            "ref":"acct-1",
            "label":"primary",
            "serving":true,
            "account":"primary@example.com",
            "status":"signed_in",
            "configured":true,
            "expires_at":provider["accounts"][0]["expires_at"],
            "active":false
        }),
        "{provider}"
    );

    let activated = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider_activate",
                    "payload":{"provider_id":"codex","account_ref":"acct-1"}
                }
            }),
        )
        .await;
    assert_eq!(activated["ok"], true, "{activated}");
    assert_eq!(
        activated["result"]["action_summary"]["auth_status"],
        "signed_in"
    );
    assert_eq!(activated["result"]["action_summary"]["auth_active"], true);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_active"], true, "{provider}");
    assert_eq!(provider["accounts"][0]["active"], true, "{provider}");
}

#[tokio::test]
async fn provider_auth_accepts_original_action_provider_and_reference_aliases() {
    let server = Server::start(&login_config());
    let cookie = server.login_cookie().await;
    for (action, payload, expected_operation) in [
        (
            "provider_auth_status",
            json!({"provider":"codex","credential_ref":"acct-1"}),
            "provider_auth_status",
        ),
        (
            "service_provider_auth_status",
            json!({"name":"codex","account_ref":"acct-1"}),
            "service_provider_auth_status",
        ),
        (
            "provider.auth.status",
            json!({"target":{"index":0},"credential_ref":"acct-1"}),
            "provider_auth_status",
        ),
    ] {
        let response = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "action":{
                        "domain":"providers_models",
                        "type":action,
                        "payload":payload
                    }
                }),
            )
            .await;
        assert_eq!(response["ok"], true, "{action}: {response}");
        let summary = &response["result"]["action_summary"];
        assert_eq!(
            summary["operation"], expected_operation,
            "{action}: {response}"
        );
        assert_eq!(summary["provider_id"], "codex", "{action}: {response}");
        assert_eq!(summary["account_ref"], "acct-1", "{action}: {response}");
        assert_eq!(summary["auth_status"], "signed_out", "{action}: {response}");
    }

    let start = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"providers_models",
                    "type":"provider_auth_start",
                    "payload":{"provider":"codex","credential_ref":"not-owned"}
                }
            }),
        )
        .await;
    assert_eq!(start["ok"], false, "{start}");
    assert_eq!(start["error"]["code"], "provider_auth_failed");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_accounts"].as_array().unwrap().len(), 1);
    assert_eq!(provider["auth_accounts"][0]["ref"], "acct-1");
}

#[tokio::test]
async fn provider_auth_logout_accepts_credential_ref_and_keeps_sibling_accounts() {
    let raw = r#"providers:
  codex:
    enabled: true
    api_base: https://chatgpt.com/backend-api/codex
    x-young-router-provider-auth: {kind: openai_login, credential_ref: acct-one}
    auth_accounts:
      - {ref: acct-one, label: first, enabled: true}
      - {ref: acct-two, label: second, enabled: true}
model_list:
  - model_name: primary
    litellm_params: {model: chatgpt/gpt-6, api_base: https://chatgpt.com/backend-api/codex, api_key: young-router-auth:acct-one}
    model_info: {id: 1234abcd, provider: codex, auth_account_ref: acct-one, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}
general_settings: {master_key: sk-router-test}
"#;
    let server = Server::start(raw);
    let auth_dir = server.dir.path().join(".litellm-runtime/provider-auth");
    let first_dir = auth_dir.join("chatgpt/acct-one");
    let second_dir = auth_dir.join("chatgpt/acct-two");
    fs::create_dir_all(&first_dir).unwrap();
    fs::create_dir_all(&second_dir).unwrap();
    let expiry = chrono::Utc::now().timestamp() + 3600;
    fs::write(
        first_dir.join("auth.json"),
        json!({"access_token":"synthetic-one","refresh_token":"refresh-one","expires_at":expiry})
            .to_string(),
    )
    .unwrap();
    fs::write(
        second_dir.join("auth.json"),
        json!({"access_token":"synthetic-two","refresh_token":"refresh-two","expires_at":expiry})
            .to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;

    let logout = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"providers_models",
                    "type":"provider-auth/logout",
                    "payload":{"provider":"codex","credential_ref":"acct-one"}
                }
            }),
        )
        .await;
    assert_eq!(logout["ok"], true, "{logout}");
    assert_eq!(
        logout["result"]["action_summary"]["operation"],
        "provider_auth_logout"
    );
    assert_eq!(
        logout["result"]["action_summary"]["account_ref"],
        "acct-one"
    );
    assert!(!first_dir.join("auth.json").exists());
    assert!(second_dir.join("auth.json").exists());

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(
        provider["auth_accounts"],
        json!([{"ref":"acct-two","label":"second","enabled":true}]),
        "{provider}"
    );
    assert_eq!(
        provider["models"][0]["account_ref"], "acct-two",
        "{provider}"
    );
}

#[tokio::test]
async fn deleting_a_service_provider_cleans_only_its_auth_files_and_active_slot() {
    let raw = r#"providers:
  codex-one:
    enabled: true
    api_base: https://chatgpt.com/backend-api/codex
    x-young-router-provider-auth: {kind: openai_login, credential_ref: acct-one}
    auth_accounts: [{ref: acct-one, label: primary, enabled: true}]
  codex-two:
    enabled: true
    api_base: https://chatgpt.com/backend-api/codex
    x-young-router-provider-auth: {kind: openai_login, credential_ref: acct-two}
    auth_accounts: [{ref: acct-two, label: secondary, enabled: true}]
model_list: []
general_settings: {master_key: sk-router-test}
"#;
    let server = Server::start(raw);
    let auth_dir = server.dir.path().join(".litellm-runtime/provider-auth");
    let expiry = chrono::Utc::now().timestamp() + 3600;
    for reference in ["acct-one", "acct-two"] {
        let directory = auth_dir.join("chatgpt").join(reference);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("auth.json"),
            json!({
                "access_token":format!("synthetic-{reference}"),
                "refresh_token":format!("refresh-{reference}"),
                "expires_at":expiry
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            auth_dir.join(format!("{reference}.json")),
            json!({"kind":"openai_login","status":"signed_in","configured":true}).to_string(),
        )
        .unwrap();
    }
    let cookie = server.login_cookie().await;
    let activated = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider_activate",
                    "payload":{"name":"codex-one"}
                }
            }),
        )
        .await;
    assert_eq!(activated["ok"], true, "{activated}");
    assert!(auth_dir.join("active-openai.json").exists());

    let revision =
        server.ipc(&cookie, "snapshot", json!({})).await["result"]["snapshot"]["revision"]
            .as_u64()
            .unwrap();
    let wrong_surface = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"provider_delete",
                    "payload":{"provider_id":"codex-one"}
                }
            }),
        )
        .await;
    assert_eq!(wrong_surface["ok"], false, "{wrong_surface}");
    assert_eq!(wrong_surface["error"]["code"], "domain_error");
    assert_eq!(
        wrong_surface["error"]["message"],
        "Login providers are managed in Service Provider Management"
    );
    assert!(auth_dir.join("chatgpt/acct-one/auth.json").exists());
    assert!(auth_dir.join("active-openai.json").exists());

    let deleted = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider_delete",
                    "payload":{"provider_id":"codex-one"}
                }
            }),
        )
        .await;
    assert_eq!(deleted["ok"], true, "{deleted}");
    assert_eq!(
        deleted["result"]["action_summary"]["operation"],
        "service_provider_delete"
    );
    assert_eq!(
        deleted["result"]["action_summary"]["auth_kind"],
        "openai_login"
    );
    assert!(!auth_dir.join("chatgpt/acct-one/auth.json").exists());
    assert!(!auth_dir.join("acct-one.json").exists());
    assert!(!auth_dir.join("active-openai.json").exists());
    assert!(auth_dir.join("chatgpt/acct-two/auth.json").exists());
    assert!(auth_dir.join("acct-two.json").exists());

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let providers = snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0]["id"], "codex-two");
}
