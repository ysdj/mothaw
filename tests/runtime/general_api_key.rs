use super::*;
use std::os::unix::fs::PermissionsExt;

const DOCUMENT: &str = r#"# hand written: comments and anchors survive a key change
providers:
  primary:
    api_base: &primary http://127.0.0.1:9/v1
    api_keys:
      - name: default
        value: replace-me
model_list:
  - model_name: local-chat
    litellm_params:
      model: openai/local-chat
      api_base: *primary
      api_key: replace-me
    model_info:
      id: a1b2c3d4
      provider: primary
general_settings:
  master_key: sk-young-router
  ui: true
router_settings:
  routing_strategy: simple-shuffle
"#;

async fn capability_for(server: &Server, cookie: &str, target: &str, endpoint: &str) -> Value {
    let mut payload = json!({
        "domain": "runtime",
        "field": "setting",
        "target": target
    });
    if endpoint == "capability" {
        payload["purpose"] = "settings".into();
    }
    server
        .http
        .post(format!("{}/ipc/host/secret/{endpoint}", server.base))
        .header("cookie", cookie)
        .json(&payload)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()
}

async fn capability(server: &Server, cookie: &str, endpoint: &str) -> Value {
    capability_for(server, cookie, "YOUNG_ROUTER_MASTER_KEY", endpoint).await
}

async fn read_key(server: &Server, cookie: &str) -> Value {
    let capability = capability(server, cookie, "read-capability").await;
    let response = server
        .http
        .post(format!("{}/ipc/host/secret/read", server.base))
        .header("cookie", cookie)
        .json(&json!({"secret_read_token": capability["secret_read_token"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response.json::<Value>().await.unwrap()
}

async fn stage_attempt(
    server: &Server,
    cookie: &str,
    target: &str,
    value: &str,
) -> reqwest::Response {
    let capability = capability_for(server, cookie, target, "capability").await;
    server
        .http
        .post(format!("{}/ipc/host/secret/stage", server.base))
        .header("cookie", cookie)
        .json(&json!({"secret_token": capability["secret_token"], "value": value}))
        .send()
        .await
        .unwrap()
}

async fn stage_key(server: &Server, cookie: &str, value: &str) -> Value {
    let response = stage_attempt(server, cookie, "YOUNG_ROUTER_MASTER_KEY", value).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response.json::<Value>().await.unwrap()
}

#[tokio::test]
async fn general_api_key_rewrites_only_its_line_and_takes_effect_in_the_running_proxy() {
    let server = Server::start(DOCUMENT);
    let cookie = server.login_cookie().await;
    let path = server.dir.path().join("router.yaml");
    let before = fs::read_to_string(&path).unwrap();

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    assert!(!snapshot.to_string().contains("sk-young-router"));
    assert_eq!(read_key(&server, &cookie).await["value"], "sk-young-router");

    let staged = stage_key(&server, &cookie, "sk-general-4").await;
    let revision = staged["revision"].as_u64().unwrap();
    assert!(!staged.to_string().contains("sk-general-4"));
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["runtime"]["dirty"],
        true
    );
    assert!(!snapshot.to_string().contains("sk-general-4"));

    // A provider/editor change elsewhere in the shared document is not an
    // outside edit of the key field, and Apply must keep it.
    let beside = before.replace("  ui: true\n", "  ui: false\n");
    fs::write(&path, &beside).unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(disk["ok"], true, "{disk}");
    assert_eq!(
        disk["result"]["disk"]["runtime"]["changed"], false,
        "{disk}"
    );

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain": "runtime", "revision": revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        beside.replace(
            "  master_key: sk-young-router\n",
            "  master_key: sk-general-4\n"
        )
    );
    assert_eq!(read_key(&server, &cookie).await["value"], "sk-general-4");

    let models = server.base.trim_end_matches('/').to_owned() + "/v1/models";
    let old = server
        .http
        .get(&models)
        .bearer_auth("sk-young-router")
        .send()
        .await
        .unwrap();
    let new = server
        .http
        .get(&models)
        .bearer_auth("sk-general-4")
        .send()
        .await
        .unwrap();
    assert!(
        matches!(old.status().as_u16(), 401 | 403),
        "{}",
        old.status()
    );
    assert_eq!(new.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn general_api_key_refuses_to_overwrite_an_outside_key_edit() {
    let server = Server::start(DOCUMENT);
    let cookie = server.login_cookie().await;
    let path = server.dir.path().join("router.yaml");
    let staged = stage_key(&server, &cookie, "sk-general-2").await;
    let revision = staged["revision"].as_u64().unwrap();
    let edited = DOCUMENT.replace(
        "master_key: sk-young-router",
        "master_key: sk-somebody-else",
    );
    fs::write(&path, &edited).unwrap();
    // Give the background client-model watcher time to observe the edit. The
    // staged key must keep external adoption blocked until the explicit
    // reload below; otherwise this test would only pass by winning a race.
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;

    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(disk["result"]["disk"]["runtime"]["changed"], true, "{disk}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain": "runtime", "revision": revision}),
        )
        .await;
    assert_eq!(applied["ok"], false, "{applied}");
    assert_eq!(applied["error"]["code"], "revision_conflict");
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);

    let reloaded = server
        .ipc(
            &cookie,
            "reload",
            json!({"domain": "runtime", "revision": revision}),
        )
        .await;
    assert_eq!(reloaded["ok"], true, "{reloaded}");
    assert_eq!(
        read_key(&server, &cookie).await["value"],
        "sk-somebody-else"
    );
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(
        disk["result"]["disk"]["runtime"]["changed"], false,
        "{disk}"
    );
}

#[tokio::test]
async fn general_api_key_does_not_rewrite_an_unchanged_value() {
    let server = Server::start(DOCUMENT);
    let cookie = server.login_cookie().await;
    let path = server.dir.path().join("router.yaml");
    let before = fs::read(&path).unwrap();
    let staged = stage_key(&server, &cookie, "sk-young-router").await;
    let revision = staged["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain": "runtime", "revision": revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn general_api_key_refuses_empty_and_document_reshaping_values() {
    let server = Server::start(DOCUMENT);
    let cookie = server.login_cookie().await;
    let path = server.dir.path().join("router.yaml");
    let before = fs::read(&path).unwrap();
    for (value, message) in [
        ("", "The API key cannot be empty"),
        ("   ", "The API key cannot be empty"),
        ("two words", "The API key contains unsupported characters"),
        ("sk-a\nsk-b", "The secret value is invalid"),
    ] {
        let response = stage_attempt(&server, &cookie, "YOUNG_ROUTER_MASTER_KEY", value).await;
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let rejected = response.json::<Value>().await.unwrap();
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(rejected["error"]["code"], "invalid_secret", "{rejected}");
        assert_eq!(rejected["error"]["message"], message, "{rejected}");
    }
    assert_eq!(fs::read(&path).unwrap(), before);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["runtime"]["dirty"], false,
        "{snapshot}"
    );
}

#[tokio::test]
async fn gateway_host_profile_owns_its_key_file_without_rewriting_the_shared_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.yaml");
    fs::write(&path, DOCUMENT).unwrap();
    let host = tempfile::tempdir().unwrap();
    let host_key = host.path().join("gateway-master-key");
    fs::write(&host_key, "sk-host-stated\n").unwrap();
    fs::set_permissions(&host_key, fs::Permissions::from_mode(0o600)).unwrap();
    let server = Server::launch_with(
        dir,
        "300",
        &[
            ("YOUNG_ROUTER_HOST_PROFILE".into(), "gateway".into()),
            (
                "YOUNG_ROUTER_HOST_PROXY_KEY_FILE".into(),
                host_key.to_string_lossy().into_owned(),
            ),
        ],
    );
    let cookie = server.login_cookie().await;
    let document = fs::read_to_string(&path).unwrap();
    assert_eq!(read_key(&server, &cookie).await["value"], "sk-host-stated");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(!snapshot.to_string().contains("sk-host-stated"));
    for weak in ["sk-young-router", "test"] {
        let rejected = stage_attempt(&server, &cookie, "YOUNG_ROUTER_MASTER_KEY", weak).await;
        assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    let staged = stage_key(&server, &cookie, "sk-host-replacement").await;
    let revision = staged["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain": "runtime", "revision": revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(
        fs::read_to_string(&host_key).unwrap(),
        "sk-host-replacement\n"
    );
    assert_eq!(
        fs::metadata(&host_key).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), document);
    for (key, accepted) in [("sk-host-stated", false), ("sk-host-replacement", true)] {
        let response = server
            .http
            .get(format!("{}/v1/models", server.proxy_base))
            .bearer_auth(key)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().is_success(), accepted);
    }
    assert_eq!(
        read_key(&server, &cookie).await["value"],
        "sk-host-replacement"
    );

    fs::write(
        &path,
        document.replace(
            "  master_key: sk-young-router\n",
            "  master_key: sk-desktop-edited\n",
        ),
    )
    .unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(
        disk["result"]["disk"]["runtime"]["changed"], false,
        "{disk}"
    );
    assert_eq!(
        read_key(&server, &cookie).await["value"],
        "sk-host-replacement"
    );

    let staged = stage_key(&server, &cookie, "sk-host-again").await;
    let revision = staged["revision"].as_u64().unwrap();
    fs::write(&host_key, "sk-host-edited-elsewhere\n").unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(disk["result"]["disk"]["runtime"]["changed"], true, "{disk}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain": "runtime", "revision": revision}),
        )
        .await;
    assert_eq!(applied["ok"], false, "{applied}");
    assert_eq!(applied["error"]["code"], "revision_conflict");
    assert_eq!(
        fs::read_to_string(&host_key).unwrap(),
        "sk-host-edited-elsewhere\n"
    );
}

#[test]
fn gateway_refuses_invalid_mounts_and_keeps_host_workers_in_the_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.yaml");
    let mount = dir.path().join("gateway-key");
    let source = r#"general_settings: {master_key: sk-desktop-example}
providers:
  local: {api_base: 'http://localhost:9000/v1'}
model_list:
  - model_name: desktop
    model_info: {provider: local}
    litellm_params: {model: openai/desktop}
  - model_name: direct
    litellm_params: {model: openai/direct, api_base: 'http://[::1]:8000/v1'}
  - model_name: managed
    litellm_params: {model: openai/managed, api_base: os.environ/YR_MANAGED_WORKER}
"#;
    fs::write(&config, source).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_young-router-rust"));
    command
        .arg("models")
        .arg("--config")
        .arg(&config)
        .arg("--runtime-root")
        .arg(dir.path())
        .env("YOUNG_ROUTER_HOST_PROFILE", "gateway")
        .env("YOUNG_ROUTER_HOST_PROXY_KEY_FILE", &mount)
        .env("YR_MANAGED_WORKER", "http://127.0.0.1:9999/v1");
    for entry in [
        None,
        Some(""),
        Some("sk-young-router"),
        Some("sk-valid-example\nsecond"),
    ] {
        if let Some(entry) = entry {
            fs::write(&mount, entry).unwrap();
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("gateway key file"));
    }
    fs::write(&mount, "sk-valid-example\n").unwrap();
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let catalog: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(catalog["data"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["data"][0]["id"], "managed");
    assert_eq!(fs::read_to_string(config).unwrap(), source);
}

#[tokio::test]
async fn a_document_without_a_key_serves_the_published_default_key() {
    let server = Server::start("providers: {}\nmodel_list: []\n");
    let response = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth("sk-young-router")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn an_environment_reference_reaches_the_running_gateway_resolved() {
    let server = Server::start_with_env(
        "providers: {}\nmodel_list: []\ngeneral_settings:\n  master_key: os.environ/YR_TEST_RESOLVED_MASTER_KEY\n",
        &[("YR_TEST_RESOLVED_MASTER_KEY".into(), "sk-resolved".into())],
    );
    let response = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth("sk-resolved")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let literal = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth("os.environ/YR_TEST_RESOLVED_MASTER_KEY")
        .send()
        .await
        .unwrap();
    assert!(matches!(literal.status().as_u16(), 401 | 403));
}

#[tokio::test]
async fn runtime_native_leases_refuse_plaintext_and_non_secret_slots() {
    let server = Server::start(DOCUMENT);
    let cookie = server.login_cookie().await;
    let endpoint = format!("{}/ipc/host/secret", server.base);

    for operation in ["capability", "read-capability"] {
        let mut request = json!({
            "domain": "runtime",
            "field": "setting",
            "target": "LITELLM_PORT"
        });
        if operation == "capability" {
            request["purpose"] = "settings".into();
        }
        let response = server
            .http
            .post(format!("{endpoint}/{operation}"))
            .header("cookie", &cookie)
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let rejected = response.json::<Value>().await.unwrap();
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(rejected["error"]["code"], "invalid_secret", "{rejected}");
    }

    let revision = capability(&server, &cookie, "read-capability").await["revision"]
        .as_u64()
        .unwrap();
    for action in [
        json!({
            "domain": "runtime",
            "type": "set_setting",
            "payload": {
                "key": "YOUNG_ROUTER_WEB_PASSWORD",
                "value": "plaintext-page-key"
            }
        }),
        json!({
            "domain": "runtime",
            "type": "patch",
            "payload": {
                "values": {"YOUNG_ROUTER_MASTER_KEY": "sk-plaintext-key"}
            }
        }),
        json!({
            "domain": "runtime",
            "type": "set_raw",
            "payload": {"raw_text": "YOUNG_ROUTER_WEB_PASSWORD=plaintext-page-key\n"}
        }),
    ] {
        let rejected = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision": revision, "action": action}),
            )
            .await;
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(
            rejected["error"]["code"], "secret_requires_native",
            "{rejected}"
        );
        assert_eq!(
            rejected["error"]["message"], "Use the native secure input for this secret field",
            "{rejected}"
        );
    }
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["runtime"]["dirty"], false,
        "{snapshot}"
    );
    assert!(!snapshot.to_string().contains("plaintext-page-key"));
    assert!(!snapshot.to_string().contains("sk-plaintext-key"));

    let response = stage_attempt(
        &server,
        &cookie,
        "YOUNG_ROUTER_WEB_PASSWORD",
        "staged-page-key",
    )
    .await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let staged = response.json::<Value>().await.unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(!snapshot.to_string().contains("staged-page-key"));
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain": "runtime", "revision": staged["revision"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert!(
        fs::read_to_string(server.dir.path().join("runtime-settings.env"))
            .unwrap()
            .contains("YOUNG_ROUTER_WEB_PASSWORD=staged-page-key")
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(!snapshot.to_string().contains("staged-page-key"));
    let read_capability = capability_for(
        &server,
        &cookie,
        "YOUNG_ROUTER_WEB_PASSWORD",
        "read-capability",
    )
    .await;
    let read = server
        .http
        .post(format!("{endpoint}/read"))
        .header("cookie", &cookie)
        .json(&json!({"secret_read_token": read_capability["secret_read_token"]}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(read["value"], "staged-page-key", "{read}");
}

#[tokio::test]
async fn invalid_and_missing_master_key_documents_reload_to_the_original_defaults() {
    let server = Server::start(DOCUMENT);
    let cookie = server.login_cookie().await;
    let path = server.dir.path().join("router.yaml");

    fs::write(&path, b"general_settings:\n  master_key: \xff\xfe\n").unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(
        disk["result"]["disk"]["runtime"],
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], 1, "{disk}");

    fs::write(&path, DOCUMENT).unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(
        disk["result"]["disk"]["runtime"],
        json!({"changed":false,"generation":2,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], 2, "{disk}");

    fs::remove_file(&path).unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(
        disk["result"]["disk"]["runtime"],
        json!({"changed":false,"generation":3,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], 3, "{disk}");
}

#[tokio::test]
async fn client_local_api_status_and_writes_require_a_usable_master_key() {
    let server = Server::start("providers: {}\nmodel_list: []\n");
    let cookie = server.login_cookie().await;
    let endpoint = format!("{}/v1", server.proxy_base.trim_end_matches('/'));
    let codex_home = server.dir.path().join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    let codex_config = format!(
        "model_provider = 'direct'\nmodel = 'gpt-test'\n[model_providers.direct]\nname = 'Direct'\nbase_url = '{endpoint}'\nwire_api = 'responses'\nrequires_openai_auth = true\n"
    );
    let codex_auth = r#"{"OPENAI_API_KEY":"sk-young-router"}"#;
    fs::write(codex_home.join("config.toml"), &codex_config).unwrap();
    fs::write(codex_home.join("auth.json"), codex_auth).unwrap();
    let claude_path = server.dir.path().join(".claude/settings.json");
    fs::create_dir_all(claude_path.parent().unwrap()).unwrap();
    let claude_settings = format!(
        r#"{{"model":"claude-test","env":{{"ANTHROPIC_BASE_URL":"{endpoint}","ANTHROPIC_AUTH_TOKEN":"sk-young-router"}}}}"#
    );
    fs::write(&claude_path, &claude_settings).unwrap();
    let antigravity_path = server.dir.path().join(".gemini/config/config.json");
    fs::create_dir_all(antigravity_path.parent().unwrap()).unwrap();
    let antigravity_config = r#"{"models":{"defaultModelId":"demo"}}"#;
    fs::write(&antigravity_path, antigravity_config).unwrap();

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"]
        .as_u64()
        .expect("snapshot revision");
    let domains = &snapshot["result"]["snapshot"]["domains"];
    assert_eq!(domains["codex"]["uses_local_api"], true, "{snapshot}");
    assert_eq!(domains["codex"]["uses_yrapi_api"], false, "{snapshot}");
    assert_eq!(
        domains["claude"]["clients"]["claudeCode"]["uses_local_api"], true,
        "{snapshot}"
    );
    assert_eq!(
        domains["claude"]["clients"]["claudeCode"]["uses_yrapi_api"], false,
        "{snapshot}"
    );

    for action in [
        json!({"domain":"codex","type":"use_local_api","payload":{}}),
        json!({
            "domain":"claude",
            "type":"use_local_api",
            "payload":{"client":"claudeCode","settings_text":claude_settings.clone()}
        }),
        json!({
            "domain":"antigravity",
            "type":"antigravity_api_set",
            "payload":{"enabled":true}
        }),
    ] {
        let rejected = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision":revision,"action":action}),
            )
            .await;
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(rejected["error"]["code"], "domain_error", "{rejected}");
        assert_eq!(
            rejected["error"]["message"],
            "The local proxy's master key could not be read from its config; the client was not switched to it.",
            "{rejected}"
        );
    }
    assert_eq!(
        fs::read_to_string(codex_home.join("config.toml")).unwrap(),
        codex_config
    );
    assert_eq!(
        fs::read_to_string(codex_home.join("auth.json")).unwrap(),
        codex_auth
    );
    assert_eq!(fs::read_to_string(&claude_path).unwrap(), claude_settings);
    assert_eq!(
        fs::read_to_string(&antigravity_path).unwrap(),
        antigravity_config
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    for domain in ["codex", "claude", "antigravity"] {
        assert_eq!(
            snapshot["result"]["snapshot"]["drafts"][domain]["dirty"], false,
            "{snapshot}"
        );
    }
}

#[tokio::test]
async fn local_client_write_falls_back_to_litellm_master_key_environment() {
    let server = Server::start_with_env(
        "providers: {}\nmodel_list: []\ngeneral_settings:\n  master_key: os.environ/YR_LOCAL_KEY_EMPTY_4D7A\n",
        &[
            ("YR_LOCAL_KEY_EMPTY_4D7A".into(), String::new()),
            ("LITELLM_MASTER_KEY".into(), "sk-env-client".into()),
        ],
    );
    let cookie = server.login_cookie().await;
    let endpoint = format!("{}/v1", server.proxy_base.trim_end_matches('/'));
    let codex_home = server.dir.path().join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(
        codex_home.join("config.toml"),
        "model_provider = 'direct'\nmodel = 'gpt-test'\n[model_providers.direct]\nname = 'Direct'\nbase_url = 'https://direct.example/v1'\nwire_api = 'responses'\nrequires_openai_auth = true\n",
    )
    .unwrap();
    fs::write(
        codex_home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"old-key"}"#,
    )
    .unwrap();

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {"domain":"codex","type":"use_local_api","payload":{}}
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let revision = staged["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": revision, "domain": "codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let config = fs::read_to_string(codex_home.join("config.toml")).unwrap();
    assert!(
        config.contains(&format!("base_url = \"{endpoint}\"")),
        "{config}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(codex_home.join("auth.json")).unwrap())
            .unwrap(),
        json!({"OPENAI_API_KEY":"sk-env-client"})
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["uses_yrapi_api"], true,
        "{snapshot}"
    );
}
