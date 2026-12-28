use super::*;

async fn host_post(server: &Server, cookie: &str, route: &str, payload: Value) -> Value {
    server
        .http
        .post(format!("{}{route}", server.base))
        .header("cookie", cookie)
        .json(&payload)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn stage_direct_api_key(
    server: &Server,
    cookie: &str,
    client: &str,
    target: &str,
    value: &str,
) -> Value {
    let capability = host_post(
        server,
        cookie,
        "/ipc/host/secret/capability",
        json!({
            "domain": client,
            "field": "direct_api_key",
            "target": target,
            "purpose": "settings"
        }),
    )
    .await;
    let token = capability["secret_token"]
        .as_str()
        .unwrap_or_else(|| panic!("direct API capability failed: {capability}"))
        .to_owned();
    host_post(
        server,
        cookie,
        "/ipc/host/secret/stage",
        json!({"secret_token": token, "value": value}),
    )
    .await
}

#[tokio::test]
async fn dsh_desktop_editor_preserves_cordis_patch_with_js_expressions() {
    // Ported from test_core_clients.py::test_clients_domain_accepts_a_desktop_patch_with_cordis_js_expressions.
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let params = json!({"domain":"clients", "document":"dsh_desktop_settings"});
    let editor = server.ipc(&cookie, "editor", params.clone()).await;
    assert_eq!(editor["ok"], true, "{editor}");
    let patch = "# user patch layer\n- id: example-plugin\n  name: \"@example/dsh-plugin\"\n  config:\n    mode: !!js process.env.EXAMPLE_MODE ?? 'safe'\n";
    let staged = server
        .ipc(
            &cookie,
            "editor",
            json!({"editor_token":editor["result"]["editor_token"], "text":patch}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let path = server
        .dir
        .path()
        .join(".dsh/profiles/desktop/cordis.patch.yml");
    assert!(!path.exists());
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domains":["clients"], "revision":staged["result"]["revision"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(fs::read_to_string(&path).unwrap(), patch);
    let reopened = server.ipc(&cookie, "editor", params).await;
    assert_eq!(reopened["result"]["baseline"], patch);
    let invalid = server
        .ipc(
            &cookie,
            "editor",
            json!({"editor_token":reopened["result"]["editor_token"], "text":"locale: [\n"}),
        )
        .await;
    assert_eq!(invalid["error"]["code"], "invalid_config", "{invalid}");
    assert_eq!(fs::read_to_string(path).unwrap(), patch);
}

#[tokio::test]
async fn model_list_plugin_rejects_unknown_host_through_dispatch() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"type":"model_list_plugin","payload":{"host":"other","operation":"status"}}}),
        )
        .await;
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["error"]["code"], "plugin_operation_failed");
}

#[tokio::test]
async fn codex_catalog_switch_writes_catalog_and_moves_staged_document_carrier() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("config.toml"), "model = \"default-chat\"\n").unwrap();
    let cookie = server.login_cookie().await;
    let staged = server.ipc(&cookie, "dispatch", json!({"revision":0,"action":{"domain":"codex","type":"client_feature_set","payload":{"feature":"shell_use","enabled":true}}})).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let enabled = server.ipc(&cookie, "dispatch", json!({"revision":1,"action":{"domain":"codex","type":"codex_model_catalog_set","payload":{"enabled":true}}})).await;
    assert_eq!(enabled["ok"], true, "{enabled}");
    let result = enabled["result"].as_object().unwrap();
    assert_eq!(result.len(), 2, "{enabled}");
    assert!(result.contains_key("revision"), "{enabled}");
    assert_eq!(enabled["result"]["action_summary"], json!({}), "{enabled}");
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.contains("model_catalog_json"));
    assert!(!config.contains("shell_use"));
    let catalog: serde_json::Value =
        serde_json::from_slice(&fs::read(home.join("model-catalog.json")).unwrap()).unwrap();
    assert_eq!(catalog["models"][0]["slug"], "default-chat");
    let public = server.catalog().await;
    for field in [
        "context_window",
        "max_context_window",
        "effective_context_window_percent",
    ] {
        assert!(public["data"][0][field].is_number(), "{field}");
        assert_eq!(
            catalog["models"][0][field], public["data"][0][field],
            "{field}"
        );
    }
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["model_catalog"]["enabled"],
        true
    );
    let applied = server
        .ipc(&cookie, "apply", json!({"revision":2,"domain":"codex"}))
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.contains("model_catalog_json"));
    assert!(config.contains("shell_use = true"));
    let disabled = server.ipc(&cookie, "dispatch", json!({"revision":3,"action":{"domain":"codex","type":"codex_model_catalog_set","payload":{"enabled":false}}})).await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(!config.contains("model_catalog_json"));
    assert!(!home.join("model-catalog.json").exists());
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["model_catalog"]["enabled"],
        false
    );
}

#[tokio::test]
async fn codex_catalog_switch_uses_live_gateway_url_carrier_for_local_provider() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let config = format!(
        "model_provider = 'local'\nmodel = 'default-chat'\n[model_providers.local]\nbase_url = '{}/v1'\napi_key = 'local-key'\n",
        server.proxy_base
    );
    fs::write(home.join("config.toml"), config).unwrap();
    let cookie = server.login_cookie().await;
    let enabled = server.ipc(&cookie, "dispatch", json!({"revision":0,"action":{"domain":"codex","type":"codex_model_catalog_set","payload":{"enabled":true}}})).await;
    assert_eq!(enabled["ok"], true, "{enabled}");
    let enabled_config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(
        enabled_config.contains(&format!(
            "model_catalog_url = \"{}/codex/models\"",
            server.proxy_base
        )),
        "{enabled_config}"
    );
    assert!(!enabled_config.contains("model_catalog_json"));
    assert!(!home.join("model-catalog.json").exists());
    let disabled = server.ipc(&cookie, "dispatch", json!({"revision":1,"action":{"domain":"codex","type":"codex_model_catalog_set","payload":{"enabled":false}}})).await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    let disabled_config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(!disabled_config.contains("model_catalog_url"));
}

#[tokio::test]
async fn current_codex_import_stages_and_applies_through_ipc() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    fs::create_dir_all(server.dir.path().join(".codex")).unwrap();
    fs::write(
        server.dir.path().join(".codex/config.toml"),
        "model_provider = 'corp'
model = 'gpt-6'
[model_providers.corp]
name = 'Corp'
base_url = 'https://codex.example/v1'
api_key = 'codex-secret'
models = ['gpt-6']
",
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers_import_codex_current",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["revision"], 1, "{result}");
    assert_eq!(
        result["result"]["action_summary"],
        json!({"operation":"import","summary":{"providers":1,"models":2,"skipped":0}})
    );
    let staged = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = staged["result"]["snapshot"]["revision"].as_u64().unwrap();
    assert_eq!(
        staged["result"]["snapshot"]["action_summaries"]["providers_models"]["operation_summary"],
        result["result"]["action_summary"]
    );
    let provider = &staged["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["display_name"], "Corp");
    let models = provider["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    for model in models {
        assert_eq!(model["litellm_model"], "openai/gpt-6");
        assert_eq!(model["upstream_url_surface"], "openai/responses");
    }
    let apply = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"providers_models"}),
        )
        .await;
    assert_eq!(apply["ok"], true, "{apply}");
    let raw = fs::read_to_string(server.dir.path().join("router.yaml")).unwrap();
    assert!(raw.contains("codex-secret"));
    assert!(raw.contains("gpt-6"));
    let saved: serde_yaml::Value = serde_yaml::from_str(&raw).unwrap();
    let rows = saved["model_list"].as_sequence().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(
            row["litellm_params"]["model"].as_str(),
            Some("openai/gpt-6")
        );
        assert_eq!(
            row["model_info"]["upstream_url_surface"].as_str(),
            Some("openai/responses")
        );
    }
}

#[tokio::test]
async fn current_codex_builtin_openai_import_infers_chat_surface_through_ipc() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    fs::create_dir_all(server.dir.path().join(".codex")).unwrap();
    fs::write(
        server.dir.path().join(".codex/config.toml"),
        "model_provider = 'openai'
model = 'current-model'
openai_base_url = 'https://codex.example/v1/'
",
    )
    .unwrap();
    fs::write(
        server.dir.path().join(".codex/auth.json"),
        r#"{"OPENAI_API_KEY":"codex-auth-secret"}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers_import_codex_current",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        result["result"]["action_summary"]["summary"],
        json!({"providers":1,"models":1,"skipped":0})
    );
    let staged = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = staged["result"]["snapshot"]["revision"].as_u64().unwrap();
    let provider = &staged["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["name"], "openai");
    assert_eq!(provider["api_base"], "https://codex.example/v1");
    assert_eq!(
        provider["models"][0]["litellm_model"],
        "openai/current-model"
    );
    assert_eq!(provider["models"][0]["upstream_url_surface"], "openai/chat");
    let apply = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"providers_models"}),
        )
        .await;
    assert_eq!(apply["ok"], true, "{apply}");
    let saved: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        saved["model_list"][0]["litellm_params"]["model"].as_str(),
        Some("openai/current-model")
    );
    assert_eq!(
        saved["model_list"][0]["model_info"]["upstream_url_surface"].as_str(),
        Some("openai/chat")
    );
}

#[tokio::test]
async fn current_codex_import_without_importable_provider_succeeds_through_ipc() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    fs::create_dir_all(server.dir.path().join(".codex")).unwrap();
    fs::write(
        server.dir.path().join(".codex/config.toml"),
        "model_provider = 'custom'
model = 'custom-model'
[model_providers.custom]
base_url = 'https://custom.example/v1'
env_key = 'UNSAFE_EXTERNAL_IMPORT_TOKEN'
",
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers_import_codex_current",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        result["result"]["action_summary"],
        json!({"operation":"import","summary":{"providers":0,"models":0,"skipped":1}})
    );
    let staged = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = staged["result"]["snapshot"]["revision"].as_u64().unwrap();
    assert_eq!(
        staged["result"]["snapshot"]["action_summaries"]["providers_models"]["operation_summary"],
        result["result"]["action_summary"]
    );
    assert_eq!(
        staged["result"]["snapshot"]["providers_models"]["providers"],
        json!([])
    );
    let apply = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"providers_models"}),
        )
        .await;
    assert_eq!(apply["ok"], true, "{apply}");
    let saved: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(saved["providers"].as_mapping().unwrap().len(), 0);
    assert_eq!(saved["model_list"].as_sequence().unwrap().len(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn current_codex_import_rejects_symlinked_config_through_ipc() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let target = home.join("target.toml");
    fs::write(
        &target,
        "model_provider = 'openai'
openai_base_url = 'https://codex.example/v1'
",
    )
    .unwrap();
    std::os::unix::fs::symlink(&target, home.join("config.toml")).unwrap();
    let cookie = server.login_cookie().await;
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers_import_codex_current",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["error"]["code"], "domain_error");
    assert!(
        result["error"]["message"] == "Provider configuration could not be imported",
        "{result}"
    );
}

#[tokio::test]
async fn codex_local_api_actions_stage_validated_documents_through_ipc() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let old_config = "model_provider = 'direct'\nmodel = 'gpt-6'\n[model_providers.direct]\nname = 'Direct'\nbase_url = 'https://direct.example/v1'\nexperimental_bearer_token = 'private-key'\n";
    let old_auth = r#"{"OPENAI_API_KEY":"private-key"}"#;
    fs::write(home.join("config.toml"), old_config).unwrap();
    fs::write(home.join("auth.json"), old_auth).unwrap();
    let cookie = server.login_cookie().await;
    let use_local = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"domain":"codex","type":"use_local_api","payload":{}}}),
        )
        .await;
    assert_eq!(use_local["ok"], true, "{use_local}");
    assert_eq!(
        fs::read_to_string(home.join("config.toml")).unwrap(),
        old_config
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &fs::read_to_string(home.join("auth.json")).unwrap()
        )
        .unwrap(),
        serde_json::json!({"OPENAI_API_KEY":"private-key"})
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["codex"]["dirty"],
        true
    );
    let apply = server
        .ipc(&cookie, "apply", json!({"revision":1,"domain":"codex"}))
        .await;
    assert_eq!(apply["ok"], true, "{apply}");
    let local_doc =
        toml::from_str::<toml::Table>(&fs::read_to_string(home.join("config.toml")).unwrap())
            .unwrap();
    let local_provider = local_doc["model_providers"]["direct"].as_table().unwrap();
    assert_eq!(
        local_provider["model_catalog_url"].as_str().unwrap(),
        format!("{}/codex/models", server.proxy_base)
    );
    assert!(
        local_provider["base_url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    assert_eq!(local_provider["requires_openai_auth"].as_bool(), Some(true));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &fs::read_to_string(home.join("auth.json")).unwrap()
        )
        .unwrap(),
        serde_json::json!({"OPENAI_API_KEY":"sk-young-router"})
    );
    let leave_local = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":2,"action":{"domain":"codex","type":"leave_local_api","payload":{}}}),
        )
        .await;
    assert_eq!(leave_local["ok"], true, "{leave_local}");
    let still_local =
        toml::from_str::<toml::Table>(&fs::read_to_string(home.join("config.toml")).unwrap())
            .unwrap();
    assert_eq!(still_local["model_provider"].as_str(), Some("direct"));
    let apply = server
        .ipc(&cookie, "apply", json!({"revision":3,"domain":"codex"}))
        .await;
    assert_eq!(apply["ok"], true, "{apply}");
    let restored =
        toml::from_str::<toml::Table>(&fs::read_to_string(home.join("config.toml")).unwrap())
            .unwrap();
    assert_eq!(restored["model_provider"].as_str(), Some("direct"));
    assert!(
        restored["model_providers"]["direct"]
            .get("model_catalog_url")
            .is_none()
    );
    assert_eq!(
        restored["model_providers"]["direct"]["base_url"].as_str(),
        Some("https://direct.example/v1")
    );
    assert_eq!(
        restored["model_providers"]["direct"]["experimental_bearer_token"].as_str(),
        Some("private-key")
    );
    assert!(
        restored["model_providers"]["direct"]
            .get("requires_openai_auth")
            .is_none()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &fs::read_to_string(home.join("auth.json")).unwrap()
        )
        .unwrap(),
        serde_json::json!({})
    );
    let automatic = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":4,"action":{"domain":"codex","type":"use_local_api","payload":{}}}),
        )
        .await;
    assert_eq!(automatic["ok"], true, "{automatic}");
    let automatic_apply = server
        .ipc(&cookie, "apply", json!({"revision":5,"domain":"codex"}))
        .await;
    assert_eq!(automatic_apply["ok"], true, "{automatic_apply}");
    let automatic_leave = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":6,"action":{"domain":"codex","type":"leave_local_api","payload":{}}}),
        )
        .await;
    assert_eq!(automatic_leave["ok"], true, "{automatic_leave}");
}

#[cfg(unix)]
#[tokio::test]
async fn codex_edit_api_form_tracks_the_live_triplet_and_remembers_the_direct_route() {
    use std::os::unix::fs::PermissionsExt;

    let server = Server::start(include_str!("../../config.example.yaml"));
    let proxy_base = format!("{}/v1", server.proxy_base);
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        "model = 'relay-model'\nmodel_provider = 'relay'\n\n[model_providers.relay]\nname = 'relay'\nbase_url = 'https://relay.example.test/v1'\nwire_api = 'responses'\nrequires_openai_auth = true\n",
    )
    .unwrap();
    fs::write(
        home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"relay-secret"}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;

    let local = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"domain":"codex","type":"use_local_api","payload":{"model":"default-chat"}}}),
        )
        .await;
    assert_eq!(local["ok"], true, "{local}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":local["result"]["revision"],"domain":"codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let form = snapshot["result"]["snapshot"]["domains"]["codex"]["direct_api"].clone();
    assert_eq!(form["base_url"], proxy_base);
    assert_eq!(form["model"], "default-chat");
    assert_eq!(form["key_configured"], true);
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["uses_yrapi_api"],
        true
    );
    let local_read = host_post(
        &server,
        &cookie,
        "/ipc/host/secret/read-capability",
        json!({"domain":"codex","field":"direct_api_key","target":"edit-api"}),
    )
    .await;
    let local_key = host_post(
        &server,
        &cookie,
        "/ipc/host/secret/read",
        json!({"secret_read_token":local_read["secret_read_token"]}),
    )
    .await;
    assert_eq!(local_key["value"], "sk-young-router");

    let direct_target = "edit-api";
    let staged =
        stage_direct_api_key(&server, &cookie, "codex", direct_target, "direct-secret").await;
    assert_eq!(staged["present"], true, "{staged}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let direct = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":snapshot["result"]["snapshot"]["revision"],"action":{
                "domain":"codex","type":"use_direct_api","payload":{
                    "base_url":"https://direct.example.test/v1",
                    "model":"direct-model",
                    "model_catalog_url":"https://direct.example.test/catalog",
                    "key_token":direct_target
                }
            }}),
        )
        .await;
    assert_eq!(direct["ok"], true, "{direct}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let codex = &snapshot["result"]["snapshot"]["domains"]["codex"];
    assert_eq!(codex["uses_yrapi_api"], false);
    assert_eq!(codex["uses_local_api"], false);
    assert_eq!(
        codex["direct_api"]["base_url"],
        "https://direct.example.test/v1"
    );
    assert_eq!(codex["direct_api"]["model"], "direct-model");
    assert_eq!(
        codex["direct_api"]["model_catalog_url"],
        "https://direct.example.test/catalog"
    );
    assert_eq!(codex["direct_api"]["key_configured"], true);

    let staged =
        stage_direct_api_key(&server, &cookie, "codex", direct_target, "sk-young-router").await;
    assert_eq!(staged["present"], true, "{staged}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let yrapi = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":snapshot["result"]["snapshot"]["revision"],"action":{
                "domain":"codex","type":"use_direct_api","payload":{
                    "base_url":proxy_base,
                    "model":"default-chat",
                    "model_catalog_url":"",
                    "key_token":direct_target
                }
            }}),
        )
        .await;
    assert_eq!(yrapi["ok"], true, "{yrapi}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["uses_yrapi_api"],
        true
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["uses_local_api"],
        true
    );

    let staged =
        stage_direct_api_key(&server, &cookie, "codex", direct_target, "sk-young-router").await;
    assert_eq!(staged["present"], true, "{staged}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let local_with_foreign_catalog = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":snapshot["result"]["snapshot"]["revision"],"action":{
                "domain":"codex","type":"use_direct_api","payload":{
                    "base_url":proxy_base,
                    "model":"default-chat",
                    "model_catalog_url":"https://direct.example.test/catalog",
                    "key_token":direct_target
                }
            }}),
        )
        .await;
    assert_eq!(
        local_with_foreign_catalog["ok"], true,
        "{local_with_foreign_catalog}"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["uses_yrapi_api"],
        false
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["uses_local_api"],
        true
    );

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let local_again = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":snapshot["result"]["snapshot"]["revision"],"action":{"domain":"codex","type":"use_local_api","payload":{}}}),
        )
        .await;
    assert_eq!(local_again["ok"], true, "{local_again}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":local_again["result"]["revision"],"domain":"codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["uses_yrapi_api"],
        true
    );
    assert!(!snapshot.to_string().contains("sk-young-router"));
    assert!(!snapshot.to_string().contains("direct-secret"));

    let state_path = server.dir.path().join("client-routes.json");
    assert_eq!(
        fs::metadata(&state_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let remembered: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(
        remembered["codex"]["direct_connection"]["api_key"],
        "sk-young-router"
    );
    assert_eq!(
        remembered["codex"]["direct_connection"]["provider"],
        "young-router-direct"
    );
    assert_eq!(
        remembered["codex"]["direct_connection"]["model_catalog_url"],
        "https://direct.example.test/catalog"
    );
    assert!(
        remembered["codex"]["direct_connection"]
            .get("typed_key")
            .is_none()
    );
    assert!(
        remembered["codex"]["direct_connection"]
            .get("clear_key")
            .is_none()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn codex_leaving_local_api_restores_remembered_openai_auth_and_clears_proxy_search() {
    use std::os::unix::fs::PermissionsExt;

    let server = Server::start(include_str!("../../config.example.yaml"));
    let proxy_base = format!("{}/v1", server.proxy_base);
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let remote = "https://relay.example.test/v1";
    fs::write(
        home.join("config.toml"),
        format!(
            "model = 'relay-model'\nmodel_provider = 'relay'\n\n[model_providers.relay]\nname = 'relay'\nbase_url = '{remote}'\nwire_api = 'responses'\nrequires_openai_auth = true\n"
        ),
    )
    .unwrap();
    fs::write(
        home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"relay-secret"}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;

    let local = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"domain":"codex","type":"use_local_api","payload":{}}}),
        )
        .await;
    assert_eq!(local["ok"], true, "{local}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":local["result"]["revision"],"domain":"codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let local_doc =
        toml::from_str::<toml::Table>(&fs::read_to_string(home.join("config.toml")).unwrap())
            .unwrap();
    assert_eq!(
        local_doc["model_providers"]["relay"]["base_url"].as_str(),
        Some(proxy_base.as_str())
    );
    assert_eq!(
        local_doc["model_providers"]["relay"]["supports_standalone_web_search"].as_bool(),
        Some(true)
    );
    assert_eq!(local_doc["web_search"].as_str(), Some("live"));

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let left = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":snapshot["result"]["snapshot"]["revision"],"action":{"domain":"codex","type":"leave_local_api","payload":{}}}),
        )
        .await;
    assert_eq!(left["ok"], true, "{left}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":left["result"]["revision"],"domain":"codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");

    let restored =
        toml::from_str::<toml::Table>(&fs::read_to_string(home.join("config.toml")).unwrap())
            .unwrap();
    let provider = restored["model_providers"]["relay"].as_table().unwrap();
    assert_eq!(provider["base_url"].as_str(), Some(remote));
    assert_eq!(provider["requires_openai_auth"].as_bool(), Some(true));
    assert!(provider.get("experimental_bearer_token").is_none());
    assert!(provider.get("env_key").is_none());
    assert!(provider.get("supports_standalone_web_search").is_none());
    assert_eq!(restored["model"].as_str(), Some("relay-model"));
    assert!(restored.get("web_search").is_none());
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(home.join("auth.json")).unwrap())
            .unwrap(),
        json!({"OPENAI_API_KEY":"relay-secret"})
    );
    let state_path = server.dir.path().join("client-routes.json");
    assert_eq!(
        fs::metadata(&state_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let remembered: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(
        remembered["codex"]["direct_connection"]["auth_mode"],
        "openai_auth"
    );
    assert_eq!(
        remembered["codex"]["direct_connection"]["api_key"],
        "relay-secret"
    );
}

#[tokio::test]
async fn codex_local_adoption_removes_legacy_computer_use_mcp_only() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let proxy_base = format!("{}/v1", server.proxy_base);
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let original = "# keep heading\nunknown_setting = \"preserve\"\nmodel = 'relay-model'\nmodel_provider = 'relay'\n\n[model_providers.relay]\nname = 'relay'\nbase_url = 'https://relay.example.test/v1'\nwire_api = 'responses'\nrequires_openai_auth = true\n\n[mcp_servers.computer-use]\ncommand = '/legacy/computer-use'\n\n[mcp_servers.computer-use.child]\ncommand = '/legacy/child'\n\n[mcp_servers.other]\n# keep other server\ncommand = '/usr/bin/other'\nunknown_mcp_field = 'keep'\n";
    fs::write(home.join("config.toml"), original).unwrap();
    fs::write(
        home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"relay-secret"}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"domain":"codex","type":"use_local_api","payload":{}}}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(
        fs::read_to_string(home.join("config.toml")).unwrap(),
        original
    );
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":staged["result"]["revision"],"domain":"codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");

    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.starts_with("# keep heading\nunknown_setting = \"preserve\"\n"));
    assert!(!config.contains("computer-use"));
    assert!(!config.contains("/legacy/"));
    assert!(config.contains("# keep other server\n"));
    assert!(config.contains("unknown_mcp_field = 'keep'"));
    let parsed = toml::from_str::<toml::Table>(&config).unwrap();
    assert_eq!(parsed["unknown_setting"].as_str(), Some("preserve"));
    assert_eq!(
        parsed["mcp_servers"]["other"]["unknown_mcp_field"].as_str(),
        Some("keep")
    );
    assert_eq!(
        parsed["model_providers"]["relay"]["base_url"].as_str(),
        Some(proxy_base.as_str())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn codex_local_adoption_syncs_explicit_surface_features_and_preserves_unknown_plugins() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let home = dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let original = "# keep plugin formatting\nunknown_setting = 'preserve'\nmodel = 'relay-model'\nmodel_provider = 'relay'\n\n[features]\nfuture_use = true\njs_repl = false\n\n[plugins.\"future@openai-bundled\"]\nenabled = false\nunknown_plugin_field = 'keep'\n\n[plugins.\"later@example\"]\nenabled = true\ncustom_field = 'stay'\n\n[mcp_servers.computer-use]\ncommand = '/legacy/computer-use'\n\n[mcp_servers.other]\ncommand = '/usr/bin/other'\n\n[model_providers.relay]\nname = 'relay'\nbase_url = 'https://relay.example.test/v1'\nwire_api = 'responses'\nrequires_openai_auth = true\n";
    fs::write(home.join("config.toml"), original).unwrap();
    fs::write(home.join("auth.json"), "{}\n").unwrap();
    let cache = home.join("plugins/cache/openai-bundled");
    let future = cache.join("future/1.0.0");
    fs::create_dir_all(future.join("skills/future")).unwrap();
    fs::write(future.join(".mcp.json"), "{}\n").unwrap();
    let runtime = cache.join("runtime/1.0.0");
    fs::create_dir_all(&runtime).unwrap();
    fs::write(
        runtime.join(".mcp.json"),
        r#"{"mcpServers":{"cua_repl":{"env":{"CUA_REPL_ENABLED_SURFACES":"future"}}}}"#,
    )
    .unwrap();
    let fake_cli = dir.path().join("fake-codex");
    fs::write(
        &fake_cli,
        "#!/bin/sh\nprintf 'call\\n' >> \"$0.calls\"\nprintf '{\"ok\":true}\\n'\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&fake_cli).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_cli, permissions).unwrap();
    let server = Server::launch_with(
        dir,
        "300",
        &[(
            "YOUNG_ROUTER_CODEX_EXECUTABLE".to_owned(),
            fake_cli.to_string_lossy().into_owned(),
        )],
    );
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"domain":"codex","type":"use_local_api","payload":{}}}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(
        fs::read_to_string(home.join("config.toml")).unwrap(),
        original
    );
    let calls = fs::read_to_string(format!("{}.calls", fake_cli.display())).unwrap();
    assert_eq!(calls.lines().count(), 2, "{calls}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":staged["result"]["revision"],"domain":"codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");

    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.starts_with("# keep plugin formatting\nunknown_setting = 'preserve'\n"));
    assert!(!config.contains("computer-use"));
    let parsed = toml::from_str::<toml::Table>(&config).unwrap();
    assert_eq!(parsed["unknown_setting"].as_str(), Some("preserve"));
    assert_eq!(parsed["features"]["future_use"].as_bool(), Some(true));
    assert_eq!(parsed["features"]["js_repl"].as_bool(), Some(false));
    assert_eq!(
        parsed["plugins"]["future@openai-bundled"]["enabled"].as_bool(),
        Some(true)
    );
    assert_eq!(
        parsed["plugins"]["future@openai-bundled"]["unknown_plugin_field"].as_str(),
        Some("keep")
    );
    assert_eq!(
        parsed["plugins"]["runtime@openai-bundled"]["enabled"].as_bool(),
        Some(true)
    );
    assert_eq!(
        parsed["plugins"]["later@example"]["enabled"].as_bool(),
        Some(true)
    );
    assert_eq!(
        parsed["plugins"]["later@example"]["custom_field"].as_str(),
        Some("stay")
    );
    assert_eq!(
        parsed["mcp_servers"]["other"]["command"].as_str(),
        Some("/usr/bin/other")
    );
}

#[tokio::test]
async fn current_claude_import_uses_surface_and_stages_model() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let client_home = server.dir.path();
    fs::create_dir_all(client_home.join(".claude")).unwrap();
    fs::write(client_home.join(".claude/settings.json"),r#"{"env":{"ANTHROPIC_BASE_URL":"https://claude.example/v1","ANTHROPIC_API_KEY":"claude-secret","ANTHROPIC_MODEL":"claude-opus"}}"#).unwrap();
    let cookie = server.login_cookie().await;
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers_import_claude_current",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        result["result"]["action_summary"]["summary"],
        json!({"providers":1,"models":1,"skipped":0})
    );
    let staged = server.ipc(&cookie, "snapshot", json!({})).await;
    let providers = &staged["result"]["snapshot"]["domains"]["providers_models"]["providers"];
    assert_eq!(providers[0]["display_name"], "claude");
    assert_eq!(providers[0]["models"][0]["upstream_model"], "claude-opus");
}

#[tokio::test]
async fn current_claude_import_keeps_provider_without_models_through_ipc() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let client_home = server.dir.path();
    fs::create_dir_all(client_home.join(".claude")).unwrap();
    fs::write(
        client_home.join(".claude/settings.json"),
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://claude.example/v1/","ANTHROPIC_AUTH_TOKEN":"claude-secret"}}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers_import_claude_current",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        result["result"]["action_summary"]["summary"],
        json!({"providers":1,"models":0,"skipped":0})
    );
    let staged = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = staged["result"]["snapshot"]["revision"].as_u64().unwrap();
    let providers = &staged["result"]["snapshot"]["domains"]["providers_models"]["providers"];
    assert_eq!(providers.as_array().unwrap().len(), 1);
    assert_eq!(providers[0]["name"], "claude");
    assert_eq!(providers[0]["api_base"], "https://claude.example/v1");
    assert_eq!(providers[0]["models"], json!([]));
    let apply = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"providers_models"}),
        )
        .await;
    assert_eq!(apply["ok"], true, "{apply}");
    let saved: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        saved["providers"]["claude"]["api_base"].as_str(),
        Some("https://claude.example/v1")
    );
    assert_eq!(saved["model_list"].as_sequence().unwrap().len(), 0);
}

#[tokio::test]
async fn claude_switches_persist_immediately_preserve_drafts_and_clean_nested_auto_mode() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/settings.json"),
        r#"{"model":"on-disk","env":{},"permissions":{"allow":["Bash"],"disableAutoMode":"disable"}}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"claude","document":"settings"}),
        )
        .await;
    assert_eq!(opened["ok"], true, "{opened}");
    let staged = server
        .ipc(
            &cookie,
            "editor",
            json!({
                "editor_token": opened["result"]["editor_token"],
                "text": r#"{"model":"unsaved-draft","env":{},"permissions":{"allow":["Bash"],"disableAutoMode":"disable"}}"#
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let mut revision = staged["result"]["revision"].as_u64().unwrap();

    let toggled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"claude","type":"claude.auto_mode.set","payload":{"enabled":true}}}),
        )
        .await;
    assert_eq!(toggled["ok"], true, "{toggled}");
    revision = toggled["result"]["revision"].as_u64().unwrap();
    let on_disk: Value =
        serde_json::from_slice(&fs::read(home.join(".claude/settings.json")).unwrap()).unwrap();
    assert_eq!(on_disk["model"], "on-disk");
    assert_eq!(on_disk["permissions"]["allow"], json!(["Bash"]));
    assert!(on_disk["permissions"].get("disableAutoMode").is_none());

    let reopened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"claude","document":"settings"}),
        )
        .await;
    let draft: Value = serde_json::from_str(reopened["result"]["text"].as_str().unwrap()).unwrap();
    assert_eq!(draft["model"], "unsaved-draft");
    assert!(draft["permissions"].get("disableAutoMode").is_none());

    let toggled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"claude","type":"claude.auto_memory.set","payload":{"enabled":false}}}),
        )
        .await;
    assert_eq!(toggled["ok"], true, "{toggled}");
    revision = toggled["result"]["revision"].as_u64().unwrap();
    let on_disk: Value =
        serde_json::from_slice(&fs::read(home.join(".claude/settings.json")).unwrap()).unwrap();
    assert_eq!(on_disk["model"], "on-disk");
    assert_eq!(on_disk["autoMemoryEnabled"], false);

    let toggled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"claude","type":"claude.nonstream_fallback.set","payload":{"enabled":true}}}),
        )
        .await;
    assert_eq!(toggled["ok"], true, "{toggled}");
    revision = toggled["result"]["revision"].as_u64().unwrap();
    let on_disk: Value =
        serde_json::from_slice(&fs::read(home.join(".claude/settings.json")).unwrap()).unwrap();
    assert_eq!(
        on_disk["env"]["CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK"],
        "1"
    );

    let mut changed = on_disk.clone();
    changed["external"] = json!(true);
    fs::write(
        home.join(".claude/settings.json"),
        serde_json::to_vec_pretty(&changed).unwrap(),
    )
    .unwrap();
    let conflict = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"claude","type":"claude.auto_mode.set","payload":{"enabled":false}}}),
        )
        .await;
    assert_eq!(conflict["ok"], false, "{conflict}");
    assert_eq!(conflict["error"]["code"], "revision_conflict");
}

#[tokio::test]
async fn claude_snapshot_projects_safe_fields_and_complete_desktop_state() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/settings.json"),
        json!({
            "model":"demo",
            "theme":"dark",
            "verbose":true,
            "cleanupPeriodDays":7,
            "env":{
                "ANTHROPIC_BASE_URL":"https://gateway.example.test/v1?token=synthetic-query-token",
                "ANTHROPIC_AUTH_TOKEN":"synthetic-auth-token"
            },
            "permissions":{
                "allow":["Read(/private/synthetic-project/**)"],
                "ask":["Bash(deploy --token=synthetic-permission-token)"],
                "deny":["Read(/private/synthetic-secret/**)"],
                "additionalDirectories":["/private/synthetic-extra"]
            },
            "sandbox":{
                "enabled":true,
                "excludedCommands":["/private/synthetic-tool --credential=synthetic-command-token"]
            },
            "futureField":{"keep":true}
        })
        .to_string(),
    )
    .unwrap();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), r#"{"appliedId":"profile"}"#).unwrap();
    fs::write(
        library.join("profile.json"),
        json!({
            "inferenceProvider":"gateway",
            "inferenceGatewayBaseUrl":"https://desktop.example.test/v1?key=synthetic-desktop-query",
            "inferenceGatewayAuthScheme":"x-api-key",
            "inferenceCredentialKind":"apiKey",
            "inferenceGatewayApiKey":"synthetic-desktop-key",
            "inferenceModels":["desktop-a",{"name":"desktop-b","future":true}]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        home.join(".claude/developer_settings.json"),
        r#"{"allowDevTools":true}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    let claude = &snapshot["result"]["snapshot"]["domains"]["claude"];
    assert_eq!(claude["settings"]["gateway_configured"], true);
    assert!(claude["settings"]["gateway_url"].is_null());
    assert_eq!(claude["direct_api"]["base_url"], "");
    assert_eq!(claude["settings"]["model"], "demo");
    assert_eq!(claude["settings"]["theme"], "dark");
    assert_eq!(claude["settings"]["verbose"], true);
    assert_eq!(claude["settings"]["cleanupPeriodDays"], 7);
    for key in ["allow", "ask", "deny", "additionalDirectories"] {
        assert_eq!(
            claude["settings"]["permissions"][key],
            json!(["configured"])
        );
    }
    assert_eq!(
        claude["settings"]["sandbox"]["excludedCommands"],
        json!(["configured"])
    );
    assert_eq!(claude["desktop"]["available"], true);
    assert_eq!(claude["desktop"]["config_exists"], true);
    assert_eq!(claude["desktop"]["provider"], "gateway");
    assert!(claude["desktop"]["gateway_url"].is_null());
    assert_eq!(claude["desktop"]["auth_scheme"], "x-api-key");
    assert_eq!(claude["desktop"]["credential_configured"], true);
    assert_eq!(claude["desktop"]["models_configured"], true);
    assert_eq!(
        claude["desktop"]["model_names"],
        json!(["desktop-a", "desktop-b"])
    );
    assert_eq!(claude["developer"]["available"], true);
    assert_eq!(claude["developer"]["file_exists"], true);
    assert_eq!(claude["developer"]["developer_mode_enabled"], true);
    let public = snapshot.to_string();
    for secret in [
        "synthetic-query-token",
        "synthetic-auth-token",
        "synthetic-permission-token",
        "synthetic-command-token",
        "/private/synthetic-project",
        "/private/synthetic-tool",
        "synthetic-desktop-key",
        "synthetic-desktop-query",
    ] {
        assert!(
            !public.contains(secret),
            "snapshot leaked {secret}: {public}"
        );
    }
}

#[tokio::test]
async fn direct_api_urls_reject_credentials_fragments_ports_and_redact_query_values() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".codex")).unwrap();
    let original = "model = 'default-chat'\n[model_providers.corp]\nbase_url = 'https://direct.example/v1?token=synthetic-base-secret'\nmodel_catalog_url = 'https://direct.example/catalog?key=synthetic-catalog-secret'\n";
    fs::write(home.join(".codex/config.toml"), original).unwrap();
    fs::write(home.join(".codex/auth.json"), "{}\n").unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let direct = &snapshot["result"]["snapshot"]["domains"]["codex"]["direct_api"];
    assert_eq!(direct["base_url"], "");
    assert_eq!(direct["model_catalog_url"], "");
    assert!(!snapshot.to_string().contains("synthetic-base-secret"));
    assert!(!snapshot.to_string().contains("synthetic-catalog-secret"));

    let before = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    for url in [
        "https://user:pass@example.test/v1",
        "https://example.test/v1#fragment",
        "https://example.test:99999/v1",
        "https:///missing-host",
    ] {
        let result = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision":revision,"action":{"domain":"codex","type":"codex.use_direct_api","payload":{"base_url":url,"model":"","model_catalog_url":"","clear_key":true}}}),
            )
            .await;
        assert_eq!(result["ok"], false, "{url}: {result}");
        assert_eq!(
            result["error"]["code"], "invalid_direct_api_url",
            "{url}: {result}"
        );
    }
    let invalid_catalog = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"codex","type":"use_direct_api","payload":{"base_url":"https://direct.example/v1","model":"","model_catalog_url":"https://direct.example/catalog#fragment","clear_key":true}}}),
        )
        .await;
    assert_eq!(invalid_catalog["ok"], false, "{invalid_catalog}");
    assert_eq!(
        invalid_catalog["error"]["code"],
        "invalid_model_catalog_url"
    );
    let claude = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"claude","type":"claude.use_direct_api","payload":{"base_url":"https://user:pass@example.test","model":"","auth_mode":"bearer","clear_key":true}}}),
        )
        .await;
    assert_eq!(claude["ok"], false, "{claude}");
    assert_eq!(claude["error"]["code"], "invalid_direct_api_url");
    assert_eq!(
        fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
        before
    );
}

#[tokio::test]
async fn raw_client_editors_enforce_domain_validation() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(home.join(".claude/settings.json"), "{}\n").unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(home.join(".codex/config.toml"), "model = 'default-chat'\n").unwrap();
    fs::write(home.join(".codex/auth.json"), "{}\n").unwrap();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), r#"{"appliedId":"profile"}"#).unwrap();
    fs::write(library.join("profile.json"), "{}\n").unwrap();
    fs::write(home.join(".claude/developer_settings.json"), "{}\n").unwrap();
    let cookie = server.login_cookie().await;

    for (domain, document, invalid, valid) in [
        (
            "claude",
            "settings",
            r#"{"permissions":{"allow":"Read"}}"#,
            r#"{"permissions":{"allow":["Read"],"unknown":true},"worktree":{"symlinkDirectories":["node_modules"]},"futureField":{"keep":true}}"#,
        ),
        (
            "claude",
            "desktop",
            r#"{"inferenceGatewayAuthScheme":"basic"}"#,
            r#"{"inferenceGatewayAuthScheme":"bearer","future":true}"#,
        ),
        (
            "claude",
            "developer",
            r#"{"allowDevTools":"yes"}"#,
            r#"{"allowDevTools":false,"future":true}"#,
        ),
    ] {
        let opened = server
            .ipc(
                &cookie,
                "editor",
                json!({"domain":domain,"document":document}),
            )
            .await;
        assert_eq!(opened["ok"], true, "{opened}");
        let rejected = server
            .ipc(
                &cookie,
                "editor",
                json!({"editor_token":opened["result"]["editor_token"],"text":invalid}),
            )
            .await;
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(rejected["error"]["code"], "invalid_config");
        let accepted = server
            .ipc(
                &cookie,
                "editor",
                json!({"editor_token":opened["result"]["editor_token"],"text":valid}),
            )
            .await;
        assert_eq!(accepted["ok"], true, "{accepted}");
    }

    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"codex","document":"config"}),
        )
        .await;
    let rejected = server
        .ipc(
            &cookie,
            "editor",
            json!({"editor_token":opened["result"]["editor_token"],"text":"sandbox_mode = 'workspace-write'\ndefault_permissions = ':workspace'\n"}),
        )
        .await;
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["error"]["code"], "invalid_config");
}

#[tokio::test]
async fn claude_raw_settings_enforce_null_sensitive_canonical_types() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(home.join(".claude/settings.json"), "{}\n").unwrap();
    let cookie = server.login_cookie().await;
    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"claude","document":"settings"}),
        )
        .await;
    assert_eq!(opened["ok"], true, "{opened}");
    let token = opened["result"]["editor_token"].clone();
    for invalid in [
        r#"{"sandbox":{"enabled":null}}"#,
        r#"{"sandbox":{"filesystem":{"disabled":null}}}"#,
        r#"{"sandbox":{"network":{"allowLocalBinding":null}}}"#,
        r#"{"attribution":{"commit":null}}"#,
        r#"{"attribution":{"sessionUrl":null}}"#,
        r#"{"autoMode":{"classifyAllShell":null}}"#,
        r#"{"voice":{"enabled":null}}"#,
        r#"{"voice":{"mode":null}}"#,
        r#"{"vimInsertModeRemaps":{"jk":null}}"#,
        r#"{"skillOverrides":{"review":null}}"#,
        r#"{"spinnerTipsOverride":{"tips":[],"excludeDefault":null}}"#,
        r#"{"spinnerVerbs":{"verbs":["Thinking"],"mode":null}}"#,
        r#"{"worktree":{"baseRef":null}}"#,
    ] {
        let rejected = server
            .ipc(
                &cookie,
                "editor",
                json!({"editor_token":token,"text":invalid}),
            )
            .await;
        assert_eq!(rejected["ok"], false, "{invalid}: {rejected}");
        assert_eq!(
            rejected["error"]["code"], "invalid_config",
            "{invalid}: {rejected}"
        );
    }
    let valid = json!({
        "model": null,
        "alwaysThinkingEnabled": null,
        "disableAutoMode": null,
        "feedbackSurveyRate": null,
        "cleanupPeriodDays": null,
        "availableModels": null,
        "permissions": {
            "defaultMode": null,
            "disableBypassPermissionsMode": null,
            "allow": null,
            "ask": null,
            "deny": null,
            "additionalDirectories": null
        },
        "sandbox": {
            "excludedCommands": null,
            "filesystem": {"allowWrite": null},
            "network": {"allowedDomains": null, "httpProxyPort": null}
        },
        "attribution": null,
        "autoMode": {"allow": null},
        "voice": null,
        "vimInsertModeRemaps": null,
        "skillOverrides": null,
        "spinnerTipsOverride": {"tips": null},
        "spinnerVerbs": {"verbs": null},
        "worktree": null,
        "futureField": {"preserved": true}
    });
    let accepted = server
        .ipc(
            &cookie,
            "editor",
            json!({"editor_token":token,"text":valid.to_string()}),
        )
        .await;
    assert_eq!(accepted["ok"], true, "{accepted}");
}

#[tokio::test]
async fn claude_structured_patch_actions_validate_merge_and_stage_canonical_values() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    let settings = home.join(".claude/settings.json");
    let original = json!({
        "autoMode": {"soft_deny": ["$defaults"], "future": true},
        "permissions": {"futurePermissionControl": {"keep": true}},
        "sandbox": {"network": {"futureNetworkControl": 7}},
        "futureTopLevel": {"keep": true}
    });
    fs::write(
        &settings,
        serde_json::to_string_pretty(&original).unwrap() + "\n",
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"patch",
                    "payload":{
                        "model":"  opus  ",
                        "autoUpdatesChannel":" latest ",
                        "companyAnnouncements":["  Public announcement  "],
                        "attribution":{"pr":"Generated by tests","sessionUrl":false},
                        "autoMode":{"classifyAllShell":true,"environment":["$defaults"]},
                        "permissions":{"defaultMode":"default","allow":[" Read "]},
                        "skillOverrides":{"  review  ":"on"},
                        "spinnerTipsOverride":{"tips":["  Tip  "]}
                    }
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let revision = staged["result"]["revision"].as_u64().unwrap();
    for payload in [
        json!({"permissions":{"mode":"bypassPermissions"}}),
        json!({"permissions":{"disableAutoMode":"disable"}}),
        json!({"sandbox":{"filesystem":{"allowed_paths":["*"]}}}),
        json!({"voice":{"enabled":null}}),
        json!({"spinnerVerbs":{"unknown":true}}),
        json!({"autoUpdatesChannel":"preview"}),
    ] {
        let invalid = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision":revision,
                    "action":{
                        "domain":"claude",
                        "type":"claude.settings_set",
                        "payload":payload
                    }
                }),
            )
            .await;
        assert_eq!(invalid["ok"], false, "{payload}: {invalid}");
        assert_eq!(invalid["error"]["code"], "invalid_action");
    }
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domains":["claude"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(saved["model"], "opus");
    assert_eq!(saved["autoUpdatesChannel"], "latest");
    assert_eq!(
        saved["companyAnnouncements"],
        json!(["Public announcement"])
    );
    assert_eq!(
        saved["attribution"],
        json!({"pr":"Generated by tests","sessionUrl":false})
    );
    assert_eq!(saved["autoMode"]["classifyAllShell"], true);
    assert_eq!(saved["autoMode"]["soft_deny"], json!(["$defaults"]));
    assert_eq!(saved["autoMode"]["future"], true);
    assert_eq!(saved["permissions"]["allow"], json!(["Read"]));
    assert_eq!(
        saved["permissions"]["futurePermissionControl"],
        json!({"keep":true})
    );
    assert_eq!(saved["sandbox"]["network"]["futureNetworkControl"], 7);
    assert_eq!(saved["skillOverrides"], json!({"review":"on"}));
    assert_eq!(saved["spinnerTipsOverride"]["tips"], json!(["Tip"]));
    assert_eq!(saved["futureTopLevel"], json!({"keep":true}));

    let delete = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":applied["result"]["revision"],
                "action":{"domain":"claude","type":"claude_settings_set","payload":{"attribution":null,"autoMode":{"classifyAllShell":null}}}
            }),
        )
        .await;
    assert_eq!(delete["ok"], true, "{delete}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":delete["result"]["revision"],"domains":["claude"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert!(saved.get("attribution").is_none());
    assert!(saved["autoMode"].get("classifyAllShell").is_none());
}

#[tokio::test]
async fn claude_desktop_and_developer_patch_actions_preserve_unowned_fields() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(
        library.join("_meta.json"),
        r#"{"appliedId":"profile","entries":[{"id":"profile","name":"Work"}]}"#,
    )
    .unwrap();
    let profile = library.join("profile.json");
    fs::write(
        &profile,
        serde_json::to_string_pretty(&json!({
            "inferenceProvider":"gateway",
            "inferenceGatewayBaseUrl":"http://127.0.0.1:4000",
            "inferenceGatewayApiKey":"old-key",
            "coworkEgressAllowedHosts":["*"],
            "inferenceModels":[
                {"name":"old","contextWindow":200000},
                "plain"
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let developer = home.join(".claude/developer_settings.json");
    fs::create_dir_all(developer.parent().unwrap()).unwrap();
    fs::write(&developer, r#"{"allowDevTools":false,"future":true}"#).unwrap();
    let cookie = server.login_cookie().await;
    let desktop = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"desktop_patch",
                    "payload":{
                        "inferenceGatewayBaseUrl":"http://127.0.0.1:4100",
                        "inferenceGatewayAuthScheme":"x-api-key"
                    }
                }
            }),
        )
        .await;
    assert_eq!(desktop["ok"], true, "{desktop}");
    let models = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":desktop["result"]["revision"],
                "action":{
                    "domain":"claude",
                    "type":"desktop_models_patch",
                    "payload":{"model_names":["old","plain","new"]}
                }
            }),
        )
        .await;
    assert_eq!(models["ok"], true, "{models}");
    let developer_reply = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":models["result"]["revision"],
                "action":{"domain":"claude","type":"developer_patch","payload":{"allowDevTools":true}}
            }),
        )
        .await;
    assert_eq!(developer_reply["ok"], true, "{developer_reply}");
    let invalid = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":developer_reply["result"]["revision"],
                "action":{"domain":"claude","type":"developer_patch","payload":{"allowDevTools":"yes"}}
            }),
        )
        .await;
    assert_eq!(invalid["ok"], false, "{invalid}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":developer_reply["result"]["revision"],"domains":["claude","clients"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert_eq!(saved["inferenceGatewayBaseUrl"], "http://127.0.0.1:4100");
    assert_eq!(saved["inferenceGatewayAuthScheme"], "x-api-key");
    assert_eq!(saved["coworkEgressAllowedHosts"], json!(["*"]));
    assert_eq!(
        saved["inferenceModels"],
        json!([
            {"name":"old","contextWindow":200000},
            "plain",
            {"name":"new"}
        ])
    );
    let saved_developer: Value =
        serde_json::from_str(&fs::read_to_string(&developer).unwrap()).unwrap();
    assert_eq!(saved_developer["allowDevTools"], true);
    assert_eq!(saved_developer["future"], true);
}

#[tokio::test]
async fn claude_desktop_patch_creates_uuid_profile_and_metadata_only_on_apply() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    let meta_path = library.join("_meta.json");
    let cookie = server.login_cookie().await;

    let noop = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"desktop_patch",
                    "payload":{"inferenceModels":[]}
                }
            }),
        )
        .await;
    assert_eq!(noop["ok"], true, "{noop}");
    assert_eq!(noop["result"]["revision"], 0);
    assert!(!meta_path.exists());
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["claude"]["dirty"],
        false
    );

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"desktop_patch",
                    "payload":{
                        "inferenceProvider":"gateway",
                        "inferenceGatewayBaseUrl":"http://127.0.0.1:4100",
                        "inferenceGatewayAuthScheme":"bearer",
                        "inferenceModels":["profile-model"]
                    }
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(staged["result"]["revision"], 1);
    assert!(
        !meta_path.exists(),
        "metadata must stay staged before apply"
    );
    assert_eq!(fs::read_dir(&library).unwrap().count(), 0);
    let models = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":staged["result"]["revision"],
                "action":{
                    "domain":"claude",
                    "type":"desktop_models_patch",
                    "payload":{"model_names":["profile-model","second-model"]}
                }
            }),
        )
        .await;
    assert_eq!(models["ok"], true, "{models}");
    let revision = models["result"]["revision"].as_u64().unwrap();

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let desktop = &snapshot["result"]["snapshot"]["domains"]["claude"]["desktop"];
    assert_eq!(desktop["config_exists"], false);
    assert_eq!(desktop["provider"], "gateway");
    assert_eq!(desktop["gateway_url"], "http://127.0.0.1:4100");
    assert_eq!(
        desktop["model_names"],
        json!(["profile-model", "second-model"])
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["claude"]["dirty"],
        true
    );

    fs::write(
        &meta_path,
        r#"{"appliedId":"external-profile","entries":[]}"#,
    )
    .unwrap();
    let conflict = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domains":["claude"]}),
        )
        .await;
    assert_eq!(conflict["ok"], false, "{conflict}");
    assert_eq!(conflict["error"]["code"], "revision_conflict");
    assert_eq!(fs::read_dir(&library).unwrap().count(), 1);
    fs::remove_file(&meta_path).unwrap();

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domains":["claude"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let meta: Value = serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    let id = meta["appliedId"].as_str().unwrap();
    uuid::Uuid::parse_str(id).expect("appliedId must be a UUID");
    assert_eq!(meta["entries"], json!([{"id":id,"name":"Default"}]));
    let profile = library.join(format!("{id}.json"));
    let config: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert_eq!(config["inferenceProvider"], "gateway");
    assert_eq!(config["inferenceGatewayBaseUrl"], "http://127.0.0.1:4100");
    assert_eq!(
        config["inferenceModels"],
        json!(["profile-model", {"name":"second-model"}])
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["desktop"]["config_exists"],
        true
    );
}

#[tokio::test]
async fn claude_desktop_profile_creation_preserves_existing_metadata_entries() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let library = dir.path().join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    let meta_path = library.join("_meta.json");
    let original_meta = json!({
        "future":true,
        "entries":[
            {"id":"old","name":"Work","extra":1},
            "not-an-entry",
            {"id":"personal","name":"Personal"}
        ]
    });
    fs::write(
        &meta_path,
        serde_json::to_string_pretty(&original_meta).unwrap(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"desktop_patch",
                    "payload":{"inferenceProvider":"gateway"}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(&meta_path).unwrap()).unwrap(),
        original_meta
    );
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":staged["result"]["revision"],"domains":["claude"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let meta: Value = serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    let id = meta["appliedId"].as_str().unwrap();
    uuid::Uuid::parse_str(id).expect("appliedId must be a UUID");
    assert_eq!(meta["future"], true);
    assert_eq!(
        meta["entries"],
        json!([
            {"id":"old","name":"Work","extra":1},
            {"id":"personal","name":"Personal"},
            {"id":id,"name":"Default"}
        ])
    );
}

#[tokio::test]
async fn codex_catalog_snapshot_reports_live_carrier_models_and_redacted_direct_api() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".codex")).unwrap();
    let config = format!(
        "model = 'default-chat'\nmodel_provider = 'local'\n[model_providers.local]\nbase_url = '{}/v1'\nmodel_catalog_url = '{}/codex/catalog'\n",
        server.proxy_base, server.proxy_base
    );
    fs::write(home.join(".codex/config.toml"), config).unwrap();
    fs::write(home.join(".codex/auth.json"), "{}\n").unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    let codex = &snapshot["result"]["snapshot"]["domains"]["codex"];
    assert_eq!(codex["model_catalog"]["enabled"], true);
    assert_eq!(codex["model_catalog"]["delivery"], "url");
    assert_eq!(
        codex["model_catalog"]["public_models"],
        json!(["default-chat"])
    );
    assert_eq!(codex["raw_editor_available"], true);
    assert!(
        codex["models"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    );
}

#[tokio::test]
async fn codex_catalog_carrier_migrates_retired_url_and_takes_over_disabled_plugin() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".codex")).unwrap();
    let router = fs::read_to_string(server.dir.path().join("router.yaml")).unwrap();
    fs::write(
        home.join(".codex/config.toml"),
        format!(
            "model = 'default-chat'\nmodel_provider = 'local'\n[model_providers.local]\nbase_url = '{}/v1'\nmodel_catalog_url = '{}/codex/catalog'\n",
            server.proxy_base, server.proxy_base
        ),
    )
    .unwrap();
    fs::write(home.join(".codex/auth.json"), "{}\n").unwrap();
    // Trigger the background client-model lane by changing its watched file.
    fs::write(server.dir.path().join("router.yaml"), format!("{router}\n")).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if fs::read_to_string(home.join(".codex/config.toml"))
                .unwrap()
                .contains("/codex/models")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("retired Codex catalog URL should migrate to the current route");

    let plugin_catalog = home.join(".codex/model-list-plugin-catalog.json");
    fs::write(&plugin_catalog, r#"{"models":[{"slug":"stale-plugin"}]}"#).unwrap();
    fs::write(
        home.join(".codex/config.toml"),
        format!(
            "model = 'default-chat'\nmodel_provider = 'local'\nmodel_catalog_json = '{}'\n[model_providers.local]\nbase_url = '{}/v1'\n[plugins.\"model-list-plugin@model-list-plugin\"]\nenabled = false\n",
            plugin_catalog.display(),
            server.proxy_base
        ),
    )
    .unwrap();
    fs::write(
        server.dir.path().join("router.yaml"),
        format!("{router}\n\n"),
    )
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let config = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
            if config.contains("model-catalog.json")
                && !config.contains("model-list-plugin-catalog.json")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("disabled plugin catalog pointer should be replaced by the managed file");
    let catalog: Value =
        serde_json::from_slice(&fs::read(home.join(".codex/model-catalog.json")).unwrap()).unwrap();
    assert_eq!(catalog["models"][0]["slug"], "default-chat");
}

#[tokio::test]
async fn codex_catalog_refresh_preserves_enabled_model_list_plugin_pointer() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let plugin_catalog = home.join("model-list-plugin-catalog.json");
    let plugin_body = r#"{"models":[{"slug":"plugin-owned"}]}"#;
    fs::write(&plugin_catalog, plugin_body).unwrap();
    let config = format!(
        "model = 'default-chat'\nmodel_provider = 'local'\nmodel_catalog_json = '{}'\n[model_providers.local]\nbase_url = '{}/v1'\n[plugins.\"model-list-plugin@model-list-plugin\"]\nenabled = true\n",
        plugin_catalog.display(),
        server.proxy_base
    );
    fs::write(home.join("config.toml"), &config).unwrap();
    fs::write(home.join("auth.json"), "{}\n").unwrap();

    let snapshot = server
        .ipc(&server.login_cookie().await, "snapshot", json!({}))
        .await;
    let codex = &snapshot["result"]["snapshot"]["domains"]["codex"];
    assert_eq!(codex["model_catalog"]["delivery"], "plugin");
    assert_eq!(
        codex["model_catalog"]["public_models"],
        json!(["default-chat"])
    );

    let updated = include_str!("../../config.example.yaml").replace("default-chat", "plugin-chat");
    fs::write(server.dir.path().join("router.yaml"), updated).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if server.catalog().await["data"][0]["id"] == "plugin-chat" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the router config should be adopted before checking catalog refresh");

    assert_eq!(
        fs::read_to_string(home.join("config.toml")).unwrap(),
        config
    );
    assert_eq!(fs::read_to_string(&plugin_catalog).unwrap(), plugin_body);
    assert!(!home.join("model-catalog.json").exists());
}

#[tokio::test]
async fn codex_catalog_refresh_preserves_usable_managed_file_when_live_listing_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        "general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n",
    )
    .unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let managed = codex.join("model-catalog.json");
    let body = serde_json::to_string_pretty(&json!({
        "models": [{"slug":"preserved", "model_messages":{"instructions_template":"keep me"}}]
    }))
    .unwrap();
    fs::write(&managed, &body).unwrap();
    let config = format!("model_catalog_json = {:?}\n", managed.to_string_lossy());
    fs::write(codex.join("config.toml"), &config).unwrap();
    let server = Server::launch(dir);
    assert!(
        server.catalog().await["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let cookie = server.login_cookie().await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let reply = server
                .ipc(&cookie, "logs", json!({"tab":"scheduled-tasks"}))
                .await;
            if reply["result"]["log"]["records"]
                .as_array()
                .is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row["id"] == "client-model-sync"
                            && row["history"]
                                .as_array()
                                .is_some_and(|history| !history.is_empty())
                    })
                })
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("startup client model refresh should finish before checking preservation");
    assert_eq!(fs::read_to_string(&managed).unwrap(), body);
    assert_eq!(
        fs::read_to_string(codex.join("config.toml")).unwrap(),
        config
    );
}

#[tokio::test]
async fn client_apply_accepts_revision_after_projection_only_advance() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let path = server.dir.path().join(".claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "{}\n").unwrap();
    let cookie = server.login_cookie().await;
    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"claude","document":"settings"}),
        )
        .await;
    assert_eq!(opened["ok"], true, "{opened}");
    let staged = server
        .ipc(
            &cookie,
            "editor",
            json!({"editor_token":opened["result"]["editor_token"],"text":"{\n  \"model\": \"opus\"\n}"}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let settings_revision = staged["result"]["revision"].as_u64().unwrap();
    let stopped = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":settings_revision,"action":{"type":"service.stop"}}),
        )
        .await;
    assert_eq!(stopped["ok"], true, "{stopped}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":settings_revision,"domains":["claude"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap()).unwrap()["model"],
        "opus"
    );
}

#[tokio::test]
async fn claude_local_api_actions_stage_and_apply_code_settings() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let path = server.dir.path().join(".claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let old = r#"{"model":"claude-opus","env":{"ANTHROPIC_BASE_URL":"https://direct.example/v1","ANTHROPIC_API_KEY":"private-key"}}"#;
    fs::write(&path, old).unwrap();
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(&cookie, "dispatch", json!({"revision":0,"action":{"domain":"claude","type":"use_local_api","payload":{"client":"claudeCode","settings_text":old}}}))
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(fs::read_to_string(&path).unwrap(), old);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["claude"]["dirty"],
        true
    );
    let applied = server
        .ipc(&cookie, "apply", json!({"revision":1,"domain":"claude"}))
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let applied_settings: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(applied_settings["model"], "claude-opus");
    assert_eq!(
        applied_settings["env"]["ANTHROPIC_BASE_URL"],
        server.proxy_base
    );
    assert_eq!(
        applied_settings["env"]["ANTHROPIC_AUTH_TOKEN"],
        "sk-young-router"
    );
    assert!(applied_settings["env"].get("ANTHROPIC_API_KEY").is_none());
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let restored = server
        .ipc(&cookie, "dispatch", json!({"revision":revision,"action":{"domain":"claude","type":"leave_local_api","payload":{"client":"claudeCode","settings_text":old}}}))
        .await;
    assert_eq!(restored["ok"], true, "{restored}");
    let still_local: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(still_local, applied_settings);
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":restored["result"]["revision"],"domain":"claude"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let restored_settings: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored_settings["model"], "claude-opus");
    assert_eq!(
        restored_settings["env"]["ANTHROPIC_BASE_URL"],
        "https://direct.example"
    );
    assert_eq!(restored_settings["env"]["ANTHROPIC_API_KEY"], "private-key");
}

#[tokio::test]
async fn direct_api_projects_redacted_connection_and_commits_codex_documents() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        "model_provider = 'corp'\nmodel = 'old-model'\n[model_providers.corp]\nbase_url = 'https://old.example/v1'\nrequires_openai_auth = true\n",
    )
    .unwrap();
    fs::write(
        home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"old-key","tokens":{"keep":true}}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let form = &snapshot["result"]["snapshot"]["domains"]["codex"]["direct_api"];
    assert_eq!(form["base_url"], "https://old.example/v1");
    assert_eq!(form["model"], "old-model");
    assert_eq!(form["key_configured"], true);
    assert_eq!(form.get("api_key"), None);
    let target = "direct-api-codex-test";
    let read_capability = host_post(
        &server,
        &cookie,
        "/ipc/host/secret/read-capability",
        json!({"domain":"codex","field":"direct_api_key","target":target}),
    )
    .await;
    assert_eq!(read_capability["present"], true, "{read_capability}");
    let current_key = host_post(
        &server,
        &cookie,
        "/ipc/host/secret/read",
        json!({"secret_read_token":read_capability["secret_read_token"]}),
    )
    .await;
    assert_eq!(current_key["value"], "old-key", "{current_key}");

    let staged_key = stage_direct_api_key(&server, &cookie, "codex", target, "new-key").await;
    assert_eq!(staged_key["present"], true, "{staged_key}");
    assert_eq!(staged_key["revision"], revision, "{staged_key}");
    let staged_in_snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(!staged_in_snapshot.to_string().contains("new-key"));
    let write_capability = host_post(
        &server,
        &cookie,
        "/ipc/host/secret/capability",
        json!({
            "domain":"codex",
            "field":"direct_api_key",
            "target":target,
            "purpose":"settings"
        }),
    )
    .await;
    assert_eq!(write_capability["present"], true, "{write_capability}");

    let rejected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"codex","type":"use_direct_api","payload":{
                "base_url":"file:///tmp/connection",
                "model":"",
                "model_catalog_url":"",
                "key_token":target,
                "clear_key":false
            }}}),
        )
        .await;
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["error"]["code"], "invalid_direct_api_url");

    let legacy_payload = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"codex","type":"use_direct_api","payload":{
                "base_url":"https://new.example/v1",
                "model":"gpt-6",
                "model_catalog_url":"",
                "api_key":"new-key",
                "clear_key":false
            }}}),
        )
        .await;
    assert_eq!(legacy_payload["ok"], false, "{legacy_payload}");
    assert_eq!(legacy_payload["error"]["code"], "secret_requires_native");

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"codex","type":"use_direct_api","payload":{
                "base_url":"https://new.example/v1/",
                "model":"gpt-6",
                "model_catalog_url":"https://new.example/catalog.json",
                "key_token":target,
                "clear_key":false
            }}}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(staged["result"]["revision"], revision + 1, "{staged}");
    assert_eq!(staged["result"]["action_summary"], json!({}), "{staged}");
    assert!(staged["result"].get("staged").is_none(), "{staged}");
    assert!(
        fs::read_to_string(home.join("config.toml"))
            .unwrap()
            .contains("new.example")
    );
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.contains("https://new.example/v1"));
    assert!(config.contains("gpt-6"));
    assert!(config.contains("https://new.example/catalog.json"));
    let document = toml::from_str::<toml::Table>(&config).unwrap();
    assert_eq!(
        document["model_provider"].as_str(),
        Some("young-router-direct")
    );
    let direct = document["model_providers"]["young-router-direct"]
        .as_table()
        .unwrap();
    assert_eq!(direct["base_url"].as_str(), Some("https://new.example/v1"));
    assert_eq!(
        direct["experimental_bearer_token"].as_str(),
        Some("new-key")
    );
    assert!(direct.get("requires_openai_auth").is_none());
    assert_eq!(
        document["model_providers"]["corp"]["base_url"].as_str(),
        Some("https://old.example/v1")
    );
    let auth: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
    assert!(auth.get("OPENAI_API_KEY").is_none());
    assert_eq!(auth["tokens"]["keep"], true);

    let cleared_write_capability = host_post(
        &server,
        &cookie,
        "/ipc/host/secret/capability",
        json!({
            "domain":"codex",
            "field":"direct_api_key",
            "target":target,
            "purpose":"settings"
        }),
    )
    .await;
    assert_eq!(
        cleared_write_capability["present"], false,
        "{cleared_write_capability}"
    );
    let saved_capability = host_post(
        &server,
        &cookie,
        "/ipc/host/secret/read-capability",
        json!({"domain":"codex","field":"direct_api_key","target":target}),
    )
    .await;
    assert_eq!(saved_capability["present"], true, "{saved_capability}");
    let saved_key = host_post(
        &server,
        &cookie,
        "/ipc/host/secret/read",
        json!({"secret_read_token":saved_capability["secret_read_token"]}),
    )
    .await;
    assert_eq!(saved_key["value"], "new-key", "{saved_key}");

    let cleared = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":staged["result"]["revision"],"action":{"domain":"codex","type":"use_direct_api","payload":{
                "base_url":"https://new.example/v1/",
                "model":"gpt-6",
                "model_catalog_url":"https://new.example/catalog.json",
                "key_token":"",
                "clear_key":true
            }}}),
        )
        .await;
    assert_eq!(cleared["ok"], true, "{cleared}");
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(!config.contains("new-key"));
    let document = toml::from_str::<toml::Table>(&config).unwrap();
    assert!(
        document["model_providers"]["young-router-direct"]
            .get("experimental_bearer_token")
            .is_none()
    );
    let auth: Value =
        serde_json::from_str(&fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
    assert!(auth.get("OPENAI_API_KEY").is_none());
    assert_eq!(auth["tokens"]["keep"], true);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["direct_api"]["key_configured"],
        false
    );
}

#[tokio::test]
async fn codex_direct_connection_keeps_openai_and_other_provider_endpoints_untouched() {
    // Migrated from young-router/tests/test_codex_config.py::
    // test_editor_direct_connection_writes_the_selected_provider_endpoint.
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        "model = 'direct-model'\nmodel_provider = 'relay'\nopenai_base_url = 'https://openai.example.test/v1'\n\n[model_providers.relay]\nbase_url = 'https://old-relay.example.test/v1'\nwire_api = 'responses'\n\n[model_providers.backup]\nbase_url = 'https://backup.example.test/v1'\nwire_api = 'responses'\n",
    )
    .unwrap();
    fs::write(home.join("auth.json"), "{}\n").unwrap();
    let cookie = server.login_cookie().await;
    let changed = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"codex",
                    "type":"use_direct_api",
                    "payload":{
                        "base_url":"https://new-relay.example.test/v1",
                        "model":"direct-model",
                        "model_catalog_url":"",
                        "clear_key":false
                    }
                }
            }),
        )
        .await;
    assert_eq!(changed["ok"], true, "{changed}");
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    let parsed: toml::Table = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed["model_provider"].as_str(),
        Some("young-router-direct")
    );
    assert_eq!(
        parsed["model_providers"]["young-router-direct"]["base_url"].as_str(),
        Some("https://new-relay.example.test/v1")
    );
    assert_eq!(
        parsed["model_providers"]["relay"]["base_url"].as_str(),
        Some("https://old-relay.example.test/v1")
    );
    assert_eq!(
        parsed["openai_base_url"].as_str(),
        Some("https://openai.example.test/v1")
    );
    assert_eq!(
        parsed["model_providers"]["backup"]["base_url"].as_str(),
        Some("https://backup.example.test/v1")
    );
}

#[tokio::test]
async fn codex_direct_save_removes_managed_catalog_and_proxy_search() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let catalog = home.join("model-catalog.json");
    fs::write(&catalog, r#"{"models":[{"slug":"default-chat"}]}"#).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "model = 'default-chat'\nmodel_catalog_json = '{}'\nweb_search = 'live'\nmodel_provider = 'newapi'\n\n[model_providers.newapi]\nname = 'newapi'\nbase_url = '{}/v1'\nwire_api = 'responses'\nrequires_openai_auth = true\nsupports_standalone_web_search = true\n",
            catalog.display(),
            server.proxy_base
        ),
    )
    .unwrap();
    fs::write(
        home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-young-router"}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["model_catalog"]["enabled"],
        true
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["standalone_search"],
        true
    );
    let target = "direct-catalog-test";
    let staged = stage_direct_api_key(&server, &cookie, "codex", target, "fixture-direct").await;
    assert_eq!(staged["present"], true, "{staged}");
    let direct = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":snapshot["result"]["snapshot"]["revision"],"action":{
                "domain":"codex","type":"use_direct_api","payload":{
                    "base_url":"https://other.example.test/v1",
                    "model":"direct-chat",
                    "model_catalog_url":"",
                    "key_token":target
                }
            }}),
        )
        .await;
    assert_eq!(direct["ok"], true, "{direct}");
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(!config.contains("model_catalog_json"));
    let document = toml::from_str::<toml::Table>(&config).unwrap();
    assert!(document.get("web_search").is_none());
    assert_eq!(
        document["model_providers"]["newapi"]["supports_standalone_web_search"].as_bool(),
        Some(true)
    );
    assert!(
        document["model_providers"]["young-router-direct"]
            .get("supports_standalone_web_search")
            .is_none()
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["model_catalog"]["enabled"],
        false
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["standalone_search"],
        false
    );

    let local = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":snapshot["result"]["snapshot"]["revision"],"action":{"domain":"codex","type":"use_local_api","payload":{}}}),
        )
        .await;
    assert_eq!(local["ok"], true, "{local}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":local["result"]["revision"],"domain":"codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["uses_local_api"],
        true
    );
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.contains("supports_standalone_web_search = true"));
    assert!(config.contains("web_search = \"live\""));
}

#[tokio::test]
async fn direct_api_updates_both_claude_clients_and_ignores_unchanged_saved_key() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/settings.json"),
        r#"{"model":"old","env":{"ANTHROPIC_BASE_URL":"https://old.example","ANTHROPIC_API_KEY":"saved-key"}}"#,
    )
    .unwrap();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), r#"{"appliedId":"profile"}"#).unwrap();
    fs::write(
        library.join("profile.json"),
        r#"{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"https://old.example","inferenceGatewayAuthScheme":"bearer","inferenceGatewayApiKey":"saved-key","inferenceModels":[]}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    // The startup model refresh repairs the legacy empty list where it stands
    // (young_router claude.py reload -> _drop_empty_desktop_model_list), which
    // advances the core revision once. Wait for that pass before staging.
    let startup_revision = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
            let repaired = fs::read_to_string(library.join("profile.json"))
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .is_some_and(|profile| profile.get("inferenceModels").is_none());
            if repaired
                && snapshot["result"]["snapshot"]["revision"]
                    .as_u64()
                    .is_some_and(|rev| rev >= 1)
            {
                break snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("startup refresh should repair the legacy empty inferenceModels list");
    let target = "direct-api-claude-test";
    let staged_key = stage_direct_api_key(&server, &cookie, "claude", target, "new-key").await;
    assert_eq!(staged_key["present"], true, "{staged_key}");
    assert_eq!(staged_key["revision"], startup_revision, "{staged_key}");
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":startup_revision,"action":{"domain":"claude","type":"use_direct_api","payload":{
                "base_url":"https://direct.example",
                "model":"claude-sonnet",
                "auth_mode":"x-api-key",
                "key_token":target,
                "clear_key":false
            }}}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let revision = staged["result"]["revision"].clone();
    assert_eq!(revision, startup_revision + 1);
    assert_eq!(staged["result"]["action_summary"], json!({}), "{staged}");
    let settings: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["model"], "claude-sonnet");
    assert_eq!(
        settings["env"]["ANTHROPIC_BASE_URL"],
        "https://direct.example"
    );
    assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "new-key");
    assert!(settings["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
    let desktop: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(library.join("profile.json")).unwrap()).unwrap();
    assert_eq!(desktop["inferenceGatewayBaseUrl"], "https://direct.example");
    assert_eq!(desktop["inferenceGatewayAuthScheme"], "x-api-key");
    assert_eq!(desktop["inferenceGatewayApiKey"], "new-key");
    assert!(desktop.get("inferenceModels").is_none());
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let state = &snapshot["result"]["snapshot"]["domains"]["claude"];
    assert_eq!(state["direct_api"]["base_url"], "https://direct.example");
    assert_eq!(state["direct_api"]["auth_mode"], "x-api-key");
    assert_eq!(state["direct_api"]["key_configured"], true);
    assert_eq!(state["desktop"]["available"], true);
    assert_eq!(state["clients"]["claudeCode"]["uses_local_api"], false);
    assert_eq!(state["clients"]["claudeDesktop"]["uses_local_api"], false);
    let unchanged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":snapshot["result"]["snapshot"]["revision"],"action":{"domain":"claude","type":"use_direct_api","payload":{
                "base_url":"https://direct.example",
                "model":"claude-sonnet",
                "auth_mode":"x-api-key",
                "key_token":"",
                "clear_key":false
            }}}),
        )
        .await;
    assert_eq!(unchanged["ok"], true, "{unchanged}");
    assert_eq!(unchanged["result"]["revision"], startup_revision + 2);
    assert_eq!(unchanged["result"]["action_summary"], json!({}));
    let settings: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "new-key");

    let cleared = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":startup_revision + 2,"action":{"domain":"claude","type":"use_direct_api","payload":{
                "base_url":"https://direct.example",
                "model":"claude-sonnet",
                "auth_mode":"x-api-key",
                "key_token":"",
                "clear_key":true
            }}}),
        )
        .await;
    assert_eq!(cleared["ok"], true, "{cleared}");
    let settings: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert!(settings["env"].get("ANTHROPIC_API_KEY").is_none());
    let desktop: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(library.join("profile.json")).unwrap()).unwrap();
    assert!(desktop.get("inferenceGatewayApiKey").is_none());
}

#[tokio::test]
async fn claude_direct_api_creates_desktop_profile_without_metadata() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/settings.json"),
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://old.example/v1","ANTHROPIC_AUTH_TOKEN":"old"}}"#,
    )
    .unwrap();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"use_direct_api",
                    "payload":{
                        "base_url":"https://direct.example/v1",
                        "model":"claude-sonnet",
                        "auth_mode":"x-api-key",
                        "key_token":"",
                        "clear_key":true
                    }
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        settings["env"]["ANTHROPIC_BASE_URL"],
        "https://direct.example"
    );
    let meta_path = library.join("_meta.json");
    let meta: Value = serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    let id = meta["appliedId"].as_str().unwrap();
    uuid::Uuid::parse_str(id).expect("desktop direct connection must create a UUID profile");
    let desktop: Value =
        serde_json::from_str(&fs::read_to_string(library.join(format!("{id}.json"))).unwrap())
            .unwrap();
    assert_eq!(desktop["inferenceGatewayBaseUrl"], "https://direct.example");
    assert_eq!(desktop["inferenceGatewayAuthScheme"], "x-api-key");
    assert!(desktop.get("inferenceGatewayApiKey").is_none());
    assert!(desktop.get("inferenceModels").is_none());
}

#[tokio::test]
async fn claude_direct_api_keeps_only_the_current_auth_header_key() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/settings.json"),
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://old.example/v1","ANTHROPIC_AUTH_TOKEN":"bearer-key"}}"#,
    )
    .unwrap();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), r#"{"appliedId":"profile"}"#).unwrap();
    fs::write(
        library.join("profile.json"),
        r#"{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"https://old.example","inferenceGatewayAuthScheme":"bearer","inferenceGatewayApiKey":"bearer-key","inferenceModels":[{"name":"stale"}]}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"use_direct_api",
                    "payload":{
                        "base_url":"https://old.example/v1",
                        "model":"claude-sonnet",
                        "auth_mode":"x-api-key",
                        "clear_key":false
                    }
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert!(settings["env"].get("ANTHROPIC_API_KEY").is_none());
    assert!(settings["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
    let desktop: Value =
        serde_json::from_str(&fs::read_to_string(library.join("profile.json")).unwrap()).unwrap();
    assert!(desktop.get("inferenceModels").is_none());
    assert_eq!(desktop["inferenceGatewayAuthScheme"], "x-api-key");
}

#[tokio::test]
async fn claude_desktop_raw_editor_without_metadata_lazily_creates_a_profile() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    let cookie = server.login_cookie().await;
    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"claude","document":"desktop"}),
        )
        .await;
    assert_eq!(opened["ok"], true, "{opened}");
    assert_eq!(opened["result"]["baseline"], "");
    let staged = server
        .ipc(
            &cookie,
            "editor",
            json!({
                "editor_token":opened["result"]["editor_token"],
                "text":"{\n  \"inferenceProvider\": \"gateway\",\n  \"inferenceGatewayBaseUrl\": \"https://raw.example\",\n  \"inferenceModels\": []\n}"
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert!(!library.join("_meta.json").exists());
    assert_eq!(fs::read_dir(&library).unwrap().count(), 0);
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":staged["result"]["revision"],"domains":["claude"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let meta: Value =
        serde_json::from_str(&fs::read_to_string(library.join("_meta.json")).unwrap()).unwrap();
    let id = meta["appliedId"].as_str().unwrap();
    uuid::Uuid::parse_str(id).unwrap();
    let profile: Value =
        serde_json::from_str(&fs::read_to_string(library.join(format!("{id}.json"))).unwrap())
            .unwrap();
    assert_eq!(profile["inferenceGatewayBaseUrl"], "https://raw.example");
    assert!(profile.get("inferenceModels").is_none());
}

#[tokio::test]
async fn local_api_controls_create_missing_codex_and_claude_documents() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();

    let codex = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"codex",
                    "type":"use_local_api",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(codex["ok"], true, "{codex}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision + 1,"domain":"codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let revision = applied["result"]["revision"].as_u64().unwrap();

    let claude = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"claude",
                    "type":"use_local_api",
                    "payload":{"client":"claudeCode","settings_text":"{}"}
                }
            }),
        )
        .await;
    assert_eq!(claude["ok"], true, "{claude}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision + 1,"domain":"claude"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");

    let config = toml::from_str::<toml::Table>(
        &fs::read_to_string(server.dir.path().join(".codex/config.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["model_provider"].as_str(), Some("custom"));
    assert!(
        config["model_providers"]["custom"]["base_url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    let auth: Value = serde_json::from_str(
        &fs::read_to_string(server.dir.path().join(".codex/auth.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-young-router");
    let settings: Value = serde_json::from_str(
        &fs::read_to_string(server.dir.path().join(".claude/settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings["env"]["ANTHROPIC_BASE_URL"], server.proxy_base);
    assert_eq!(settings["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-young-router");
}

#[tokio::test]
async fn claude_api_switch_applies_both_clients_immediately() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    let code = home.join(".claude/settings.json");
    let library = home.join(".claude-desktop/configLibrary");
    let desktop = library.join("profile.json");
    fs::create_dir_all(code.parent().unwrap()).unwrap();
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), r#"{"appliedId":"profile"}"#).unwrap();
    fs::write(
        &code,
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://code.example"}}"#,
    )
    .unwrap();
    fs::write(
        &desktop,
        r#"{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"https://desktop.example"}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    // A previous Code-only switch can leave Desktop on a different direct connection.
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let code_only = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": initial["result"]["snapshot"]["revision"],
                "action": {"domain":"claude", "type":"use_local_api", "payload":{"client":"claudeCode"}}
            }),
        )
        .await;
    assert_eq!(code_only["ok"], true, "{code_only}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"claude", "revision":code_only["result"]["revision"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let mixed = server.ipc(&cookie, "snapshot", json!({})).await;
    let clients = &mixed["result"]["snapshot"]["domains"]["claude"]["clients"];
    assert_eq!(clients["claudeCode"]["uses_yrapi_api"], true);
    assert_eq!(clients["claudeDesktop"]["uses_yrapi_api"], false);
    for (action, enabled) in [
        ("use_local_api", true),
        ("leave_local_api", false),
        ("use_local_api", true),
        ("leave_local_api", false),
    ] {
        let before = server.ipc(&cookie, "snapshot", json!({})).await;
        let result = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision": before["result"]["snapshot"]["revision"],
                    "action": {"domain":"claude", "type":action, "payload":{"client":"both"}}
                }),
            )
            .await;
        assert_eq!(result["ok"], true, "{result}");
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        let view = &snapshot["result"]["snapshot"];
        for client in ["claudeCode", "claudeDesktop"] {
            assert_eq!(
                view["domains"]["claude"]["clients"][client]["uses_yrapi_api"], enabled,
                "{client} after {action}"
            );
        }
        assert_eq!(view["drafts"]["claude"]["dirty"], false);
        let settings: Value = serde_json::from_slice(&fs::read(&code).unwrap()).unwrap();
        let profile: Value = serde_json::from_slice(&fs::read(&desktop).unwrap()).unwrap();
        if enabled {
            assert!(
                settings["env"]["ANTHROPIC_BASE_URL"]
                    .as_str()
                    .unwrap()
                    .starts_with(&server.proxy_base)
            );
            assert!(
                profile["inferenceGatewayBaseUrl"]
                    .as_str()
                    .unwrap()
                    .starts_with(&server.proxy_base)
            );
        } else {
            assert_eq!(
                settings["env"]["ANTHROPIC_BASE_URL"],
                "https://code.example"
            );
            assert_eq!(
                profile["inferenceGatewayBaseUrl"],
                "https://desktop.example"
            );
        }
    }
}

#[tokio::test]
async fn claude_local_api_switch_updates_and_restores_desktop_profile() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    let original = r#"{"env":{"ANTHROPIC_BASE_URL":"https://direct.example","ANTHROPIC_AUTH_TOKEN":"direct-key"}}"#;
    fs::write(home.join(".claude/settings.json"), original).unwrap();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), r#"{"appliedId":"profile"}"#).unwrap();
    let desktop_original = r#"{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"https://direct.example","inferenceGatewayAuthScheme":"bearer","inferenceGatewayApiKey":"direct-key"}"#;
    fs::write(library.join("profile.json"), desktop_original).unwrap();
    let cookie = server.login_cookie().await;

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"domain":"claude","type":"use_local_api","payload":{"client":"claudeCode","settings_text":original}}}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":staged["result"]["revision"],"domains":["claude","clients"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let settings_text = fs::read_to_string(home.join(".claude/settings.json")).unwrap();
    let settings: serde_json::Value = serde_json::from_str(&settings_text).unwrap();
    let desktop: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(library.join("profile.json")).unwrap()).unwrap();
    assert!(
        settings["env"]["ANTHROPIC_BASE_URL"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    assert_eq!(settings["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-young-router");
    assert_eq!(
        desktop,
        serde_json::from_str::<serde_json::Value>(desktop_original).unwrap(),
        "pointing Claude Code at the proxy must not modify Claude Desktop"
    );

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].clone();
    let left = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"claude","type":"leave_local_api","payload":{"client":"claudeCode","settings_text":settings_text}}}),
        )
        .await;
    assert_eq!(left["ok"], true, "{left}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":left["result"]["revision"],"domains":["claude","clients"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &fs::read_to_string(home.join(".claude/settings.json")).unwrap()
        )
        .unwrap(),
        serde_json::from_str::<serde_json::Value>(original).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &fs::read_to_string(library.join("profile.json")).unwrap()
        )
        .unwrap(),
        serde_json::from_str::<serde_json::Value>(desktop_original).unwrap()
    );
}

#[tokio::test]
async fn claude_local_api_adopts_each_app_independently_and_restores_both() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    let code_original = json!({
        "model":"claude-code-direct",
        "env":{
            "ANTHROPIC_BASE_URL":"https://code.example.test/v1",
            "ANTHROPIC_API_KEY":"code-direct-key"
        }
    });
    fs::write(
        home.join(".claude/settings.json"),
        serde_json::to_string_pretty(&code_original).unwrap(),
    )
    .unwrap();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), r#"{"appliedId":"profile"}"#).unwrap();
    let desktop_original = json!({
        "inferenceProvider":"gateway",
        "inferenceGatewayBaseUrl":"https://desktop.example.test",
        "inferenceGatewayAuthScheme":"x-api-key",
        "inferenceGatewayApiKey":"desktop-direct-key"
    });
    fs::write(
        library.join("profile.json"),
        serde_json::to_string_pretty(&desktop_original).unwrap(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"use_local_api",
                    "payload":{"client":"claudeCode","model":"public-a"}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let state = &snapshot["result"]["snapshot"]["domains"]["claude"];
    assert_eq!(state["clients"]["claudeCode"]["uses_local_api"], true);
    assert_eq!(state["clients"]["claudeDesktop"]["uses_local_api"], false);
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":staged["result"]["revision"],"domains":["claude","clients"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let code: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(code["env"]["ANTHROPIC_BASE_URL"], server.proxy_base);
    assert_eq!(code["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-young-router");
    assert_eq!(code["env"]["ANTHROPIC_MODEL"], "public-a");
    assert_eq!(code["model"], "public-a");
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(library.join("profile.json")).unwrap())
            .unwrap(),
        desktop_original
    );

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":applied["result"]["revision"],
                "action":{
                    "domain":"claude",
                    "type":"use_local_api",
                    "payload":{"client":"claudeDesktop"}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":staged["result"]["revision"],"domains":["claude","clients"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let desktop: Value =
        serde_json::from_str(&fs::read_to_string(library.join("profile.json")).unwrap()).unwrap();
    assert_eq!(desktop["inferenceGatewayBaseUrl"], server.proxy_base);
    assert_eq!(desktop["inferenceGatewayAuthScheme"], "bearer");
    assert_eq!(desktop["inferenceGatewayApiKey"], "sk-young-router");
    assert!(desktop.get("inferenceModels").is_none());

    let left = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":applied["result"]["revision"],
                "action":{"domain":"claude","type":"leave_local_api","payload":{"client":"claudeCode"}}
            }),
        )
        .await;
    assert_eq!(left["ok"], true, "{left}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":left["result"]["revision"],"domains":["claude","clients"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let code_restored: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        code_restored["env"]["ANTHROPIC_BASE_URL"],
        "https://code.example.test"
    );
    assert_eq!(code_restored["env"]["ANTHROPIC_API_KEY"], "code-direct-key");
    assert!(code_restored["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(library.join("profile.json")).unwrap())
            .unwrap()["inferenceGatewayApiKey"],
        "sk-young-router"
    );

    let left = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":applied["result"]["revision"],
                "action":{"domain":"claude","type":"leave_local_api","payload":{"client":"claudeDesktop"}}
            }),
        )
        .await;
    assert_eq!(left["ok"], true, "{left}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":left["result"]["revision"],"domains":["claude","clients"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let desktop: Value =
        serde_json::from_str(&fs::read_to_string(library.join("profile.json")).unwrap()).unwrap();
    assert_eq!(desktop, desktop_original);
}

#[tokio::test]
async fn client_surface_switches_persist_immediately_and_stage_codex_features() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/settings.json"),
        r#"{"model":"demo","env":{},"permissions":{"disableAutoMode":"disable"}}"#,
    )
    .unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(
        home.join(".codex/config.toml"),
        "model_provider = 'corp'\n[model_providers.corp]\nbase_url = 'https://direct.example/v1'\n",
    )
    .unwrap();
    fs::write(home.join(".codex/auth.json"), "{}\n").unwrap();
    let cookie = server.login_cookie().await;
    let mut revision = 0;
    for (action, enabled) in [
        ("claude.nonstream_fallback.set", true),
        ("claude.auto_mode.set", true),
        ("claude.auto_memory.set", false),
    ] {
        let result = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision":revision,"action":{"domain":"claude","type":action,"payload":{"enabled":enabled}}}),
            )
            .await;
        assert_eq!(result["ok"], true, "{result}");
        revision = result["result"]["revision"].as_u64().unwrap();
    }
    let claude: serde_json::Value =
        serde_json::from_slice(&fs::read(home.join(".claude/settings.json")).unwrap()).unwrap();
    assert_eq!(
        claude["env"]["CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK"],
        "1"
    );
    assert!(claude.get("disableAutoMode").is_none());
    assert!(claude.get("permissions").is_none());
    assert_eq!(claude["autoMemoryEnabled"], false);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["clients"]["claudeCode"]["auto_mode_enabled"],
        true
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["clients"]["claudeCode"]["auto_memory_enabled"],
        false
    );
    let mut revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();

    let result = server.ipc(&cookie, "dispatch", json!({"revision":revision,"action":{"domain":"codex","type":"client_feature_set","payload":{"feature":"standalone_search","enabled":true}}})).await;
    assert_eq!(result["ok"], true, "{result}");
    revision = result["result"]["revision"].as_u64().unwrap();
    let result = server.ipc(&cookie, "dispatch", json!({"revision":revision,"action":{"domain":"codex","type":"client_feature_set","payload":{"feature":"shell_use","enabled":true}}})).await;
    assert_eq!(result["ok"], true, "{result}");
    revision = result["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let config = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(config.contains("supports_standalone_web_search = true"));
    assert!(config.contains("shell_use = true"));
}

#[tokio::test]
async fn antigravity_snapshot_projects_settings_issues_and_hides_external_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".gemini/config/config.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let config = json!({"gateway":{"enabled":true,"url":"https://external.invalid/private","apiKey":false},"models":{"list":{},"listSource":"catalog","defaultModelId":"agent"}});
    fs::write(&path, config.to_string()).unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let response = server.ipc(&cookie, "snapshot", json!({})).await;
    let view = &response["result"]["snapshot"]["domains"]["antigravity"];
    assert_eq!(view["api_mode"], "off", "{view}");
    assert_eq!(view["gateway_enabled"], true);
    assert_eq!(view["gateway_url"], "");
    assert_eq!(view["list_source"], "catalog");
    assert_eq!(
        view["validation_errors"],
        json!([
            "Antigravity settings.gateway.apiKey must be text",
            "Antigravity settings.models.list must be an array"
        ])
    );
    assert_eq!(view["warnings"], json!([]));
    assert!(!view.to_string().contains("external.invalid"));
    let validated = server
        .ipc(&cookie, "validate", json!({"domain":"antigravity"}))
        .await;
    let issues: Vec<_> = view["validation_errors"].as_array().unwrap().iter().map(|message|json!({"path":"antigravity","message":message,"code":"invalid_json","severity":"error"})).collect();
    assert_eq!(
        validated["result"]["validate"],
        json!({"valid":false,"issues":issues})
    );
    let staged = server
        .ipc(&cookie, "staged", json!({"domains":["antigravity"]}))
        .await;
    assert_eq!(
        staged["result"]["drafts"]["antigravity"]["validation"],
        validated["result"]["validate"]
    );
    let refused = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"antigravity","revision":response["result"]["snapshot"]["revision"]}),
        )
        .await;
    assert_eq!(refused["error"]["code"], "validation_failed", "{refused}");
    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"antigravity","document":"config"}),
        )
        .await;
    let staged = server.ipc(&cookie, "editor", json!({"editor_token":opened["result"]["editor_token"],"text":r#"{"gateway":{"enabled":true}}"#})).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let response = server.ipc(&cookie, "snapshot", json!({})).await;
    let view = &response["result"]["snapshot"]["domains"]["antigravity"];
    assert_eq!(view["validation_errors"], json!([]));
    assert_eq!(
        view["warnings"],
        json!(["Antigravity gateway is enabled but has no URL"])
    );
    assert_eq!(fs::read_to_string(path).unwrap(), config.to_string());
    let validated = server
        .ipc(&cookie, "validate", json!({"domain":"antigravity"}))
        .await;
    assert_eq!(
        validated["result"]["validate"],
        json!({"valid":true,"issues":[]})
    );
}

#[tokio::test]
async fn antigravity_local_api_action_applies_and_restores_config() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let path = server.dir.path().join(".gemini/config/config.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = r#"{"models":{"defaultModelId":"demo"}}"#;
    fs::write(&path, original).unwrap();
    let cookie = server.login_cookie().await;
    let enabled = server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"antigravity","type":"antigravity.api.set","payload":{"enabled":true}}})).await;
    assert_eq!(enabled["ok"], true, "{enabled}");
    assert_eq!(enabled["result"]["revision"], 1, "{enabled}");
    let gateway: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(gateway["gateway"]["url"], server.proxy_base);
    assert_eq!(gateway["gateway"]["wireProtocol"], "openai");
    assert_eq!(gateway["gateway"]["enabled"], true);
    assert!(gateway["gateway"]["apiKey"].is_string());
    assert_eq!(
        gateway["models"]["listSource"],
        format!("{}/v1/models?format=antigravity", server.proxy_base)
    );
    let disabled = server.ipc(&cookie,"dispatch",json!({"revision":1,"action":{"domain":"antigravity","type":"antigravity.api.set","payload":{"enabled":false}}})).await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap(),
        serde_json::from_str::<serde_json::Value>(original).unwrap()
    );
}

#[tokio::test]
async fn antigravity_switch_restores_only_managed_blocks_and_removes_new_file() {
    for original in [
        Some(
            json!({"theme":"dark","gateway":{"enabled":false,"url":"https://corp.invalid","apiKey":"corp-secret","wireProtocol":"genai"},"models":{"defaultModelId":"corp-model","list":[{"modelId":"corp-model"}],"listSource":"corp"}}),
        ),
        None,
    ] {
        let server = Server::start(include_str!("../../config.example.yaml"));
        let path = server.dir.path().join(".gemini/config/config.json");
        if let Some(original) = &original {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, serde_json::to_vec(original).unwrap()).unwrap();
        }
        let cookie = server.login_cookie().await;
        let enabled = server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"antigravity","type":"antigravity.api.set","payload":{"enabled":true}}})).await;
        assert_eq!(enabled["ok"], true, "{enabled}");
        let stash = server
            .dir
            .path()
            .join(".litellm-runtime/antigravity-gateway.json");
        let saved: Value = serde_json::from_slice(&fs::read(&stash).unwrap()).unwrap();
        let original_view = original.as_ref().unwrap_or(&Value::Null);
        assert_eq!(
            saved,
            json!({"config":{"gateway":original_view["gateway"],"models":original_view["models"],"existed":original.is_some()}})
        );
        let mut current: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if original.is_some() {
            assert_eq!(current["theme"], "dark");
            assert!(current["models"].get("list").is_none());
            current["theme"] = json!("light");
            fs::write(&path, current.to_string()).unwrap();
            assert_eq!(current["gateway"]["url"], server.proxy_base);
            assert_eq!(current["models"]["defaultModelId"], "default-chat");
        }
        let disabled = server.ipc(&cookie,"dispatch",json!({"revision":1,"action":{"domain":"antigravity","type":"antigravity.api.set","payload":{"enabled":false}}})).await;
        assert_eq!(disabled["ok"], true, "{disabled}");
        assert!(!stash.exists());
        if let Some(mut original) = original {
            original["theme"] = json!("light");
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
                original
            );
        } else {
            assert!(!path.exists());
        }
    }
}

#[tokio::test]
async fn antigravity_leave_without_restore_record_removes_both_owned_blocks() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let path = server.dir.path().join(".gemini/config/config.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let before = json!({
        "theme":"dark",
        "gateway":{"enabled":true,"url":server.proxy_base,"apiKey":"sk-young-router","wireProtocol":"openai"},
        "models":{"listSource":format!("{}/v1/models?format=antigravity",server.proxy_base),"vendorOption":true}
    });
    fs::write(&path, serde_json::to_vec(&before).unwrap()).unwrap();
    let cookie = server.login_cookie().await;
    let disabled = server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"antigravity","type":"antigravity.api.set","payload":{"enabled":false}}})).await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    let after: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(after["theme"], "dark");
    assert_eq!(after["gateway"], Value::Null);
    assert_eq!(after, json!({"theme":"dark"}));
}

#[tokio::test]
async fn antigravity_default_model_action_validates_catalog_and_applies() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let path = server.dir.path().join(".gemini/config/config.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, r#"{"models":{}}"#).unwrap();
    let cookie = server.login_cookie().await;
    let invalid = server.ipc(&cookie, "dispatch", json!({"revision":0,"action":{"domain":"antigravity","type":"set_default_model","payload":{"model":"unknown"}}})).await;
    assert_eq!(invalid["ok"], false, "{invalid}");
    let staged = server.ipc(&cookie, "dispatch", json!({"revision":0,"action":{"domain":"antigravity","type":"set_default_model","payload":{"model":"default-chat"}}})).await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(staged["result"]["revision"], 1, "{staged}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["antigravity"]["default_model"],
        "default-chat"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"models":{}}"#);
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":1,"domain":"antigravity"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let config: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(config["models"]["defaultModelId"], "default-chat");
}

#[tokio::test]
async fn claude_desktop_config_and_developer_documents_are_isolated_editable_files() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let library = server.dir.path().join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(
        library.join("_meta.json"),
        r#"{"appliedId":"profile-test"}"#,
    )
    .unwrap();
    let active = library.join("profile-test.json");
    let desktop_original = r#"{"inferenceProvider":"official"}"#;
    fs::write(&active, desktop_original).unwrap();
    let developer = server.dir.path().join(".claude/developer_settings.json");
    fs::create_dir_all(developer.parent().unwrap()).unwrap();
    let developer_original = r#"{"allowDevTools":false}"#;
    fs::write(&developer, developer_original).unwrap();

    let cookie = server.login_cookie().await;
    let listing = server.ipc(&cookie, "files", json!({})).await;
    assert_eq!(listing["ok"], true, "{listing}");
    let files = listing["result"]["files"].as_array().unwrap();
    let desktop_row = files
        .iter()
        .find(|row| row["id"] == "claude.desktop")
        .unwrap();
    assert_eq!(desktop_row["app"], "claudeDesktop");
    assert_eq!(desktop_row["domain"], "claude");
    assert_eq!(desktop_row["document"], "desktop");
    let developer_row = files
        .iter()
        .find(|row| row["id"] == "claude.developer")
        .unwrap();
    assert_eq!(developer_row["app"], "claudeDesktop");
    assert_eq!(developer_row["domain"], "claude");
    assert_eq!(developer_row["document"], "developer");

    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"claude","document":"desktop"}),
        )
        .await;
    assert_eq!(opened["ok"], true, "{opened}");
    assert_eq!(opened["result"]["domain"], "claude");
    assert_eq!(opened["result"]["document"], "desktop");
    let staged = server.ipc(&cookie, "editor", json!({"editor_token":opened["result"]["editor_token"],"text":"{\"inferenceProvider\":\"gateway\"}"})).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let revision = staged["result"]["revision"].as_u64().unwrap();
    assert!(revision > 0);
    let developer_opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"claude","document":"developer"}),
        )
        .await;
    assert_eq!(developer_opened["ok"], true, "{developer_opened}");
    assert_eq!(developer_opened["result"]["domain"], "claude");
    assert_eq!(developer_opened["result"]["document"], "developer");
    let developer_staged = server.ipc(&cookie, "editor", json!({"editor_token":developer_opened["result"]["editor_token"],"text":"{\"allowDevTools\":true}"})).await;
    assert_eq!(developer_staged["ok"], true, "{developer_staged}");
    let revision = developer_staged["result"]["revision"].as_u64().unwrap();
    assert!(revision > 0);
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"claude"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let active_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&active).unwrap()).unwrap();
    let developer_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&developer).unwrap()).unwrap();
    assert_eq!(active_value["inferenceProvider"], "gateway");
    assert_eq!(developer_value["allowDevTools"], true);
    assert_ne!(fs::read_to_string(&active).unwrap(), desktop_original);
    assert_ne!(fs::read_to_string(&developer).unwrap(), developer_original);
}

#[tokio::test]
async fn current_client_import_trims_home_overrides_and_expands_tilde() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    fs::create_dir_all(directory.path().join(".codex")).unwrap();
    fs::write(
        directory.path().join(".codex/config.toml"),
        "model_provider = 'openai'
model = 'trimmed-codex'
openai_base_url = 'https://codex.example/v1'
",
    )
    .unwrap();
    fs::write(
        directory.path().join(".codex/auth.json"),
        r#"{"OPENAI_API_KEY":"codex-secret"}"#,
    )
    .unwrap();
    fs::create_dir_all(directory.path().join(".claude")).unwrap();
    fs::write(
        directory.path().join(".claude/settings.json"),
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://claude.example/v1","ANTHROPIC_API_KEY":"claude-secret","ANTHROPIC_MODEL":"trimmed-claude"}}"#,
    )
    .unwrap();
    let home = directory.path().to_string_lossy().into_owned();
    let extra = vec![
        ("HOME".to_owned(), home),
        ("CODEX_HOME".to_owned(), "  ~/.codex  ".to_owned()),
        ("CLAUDE_CONFIG_DIR".to_owned(), "  ~/.claude  ".to_owned()),
    ];
    let server = Server::launch_with_port(directory, "300", &extra, 0);
    let cookie = server.login_cookie().await;
    let codex = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers_import_codex_current",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(codex["ok"], true, "{codex}");
    assert_eq!(
        codex["result"]["action_summary"]["summary"],
        json!({"providers":1,"models":1,"skipped":0})
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let claude = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"providers_import_claude_current",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(claude["ok"], true, "{claude}");
    assert_eq!(
        claude["result"]["action_summary"]["summary"],
        json!({"providers":1,"models":1,"skipped":0})
    );
}

#[tokio::test]
async fn claude_deployment_selection_stages_public_fields_and_redacts_secret() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    let path = home.join(".claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = json!({
        "env": {
            "KEEP_THIS": "value",
            "OLD_MODEL": "do-not-rewrite",
            "ANTHROPIC_AUTH_TOKEN": "synthetic-token"
        },
        "hooks": {"PreToolUse": [{"matcher": "Bash"}]},
        "statusLine": {"type": "command", "command": "status"},
        "futureField": {"keep": true}
    });
    let original_text = serde_json::to_string_pretty(&original).unwrap() + "\n";
    fs::write(&path, &original_text).unwrap();
    let cookie = server.login_cookie().await;

    let structured = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"patch",
                    "payload":{"alwaysThinkingEnabled":true}
                }
            }),
        )
        .await;
    assert_eq!(structured["ok"], true, "{structured}");
    let revision = structured["result"]["revision"].as_u64().unwrap();
    let secret = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"claude",
                    "type":"select.deployment",
                    "payload":{
                        "deployment":{
                            "publicModel":" public-chat ",
                            "baseUrl":" https://gateway.example.test/v1/ ",
                            "authToken":" synthetic-token "
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(secret["ok"], false, "{secret}");
    assert_eq!(
        secret["error"]["code"], "secret_requires_native",
        "{secret}"
    );
    let selected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"claude",
                    "type":"select.deployment",
                    "payload":{
                        "deployment":{
                            "publicModel":" public-chat ",
                            "baseUrl":" https://gateway.example.test/v1/ "
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(selected["ok"], true, "{selected}");
    assert_eq!(selected["result"]["revision"], revision + 1, "{selected}");
    assert_eq!(fs::read_to_string(&path).unwrap(), original_text);

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let claude = &snapshot["result"]["snapshot"]["domains"]["claude"];
    assert_eq!(claude["settings"]["model"], "public-chat");
    assert_eq!(
        claude["settings"]["gateway_url"],
        "https://gateway.example.test/v1/"
    );
    assert_eq!(
        claude["direct_api"]["base_url"],
        "https://gateway.example.test/v1/"
    );
    assert_eq!(claude["settings"]["token_configured"], true);
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["claude"]["dirty"],
        true
    );
    assert!(!snapshot.to_string().contains("synthetic-token"));

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision + 1,"domain":"claude"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["model"], "public-chat");
    assert_eq!(saved["env"]["ANTHROPIC_MODEL"], "public-chat");
    assert_eq!(
        saved["env"]["ANTHROPIC_BASE_URL"],
        "https://gateway.example.test/v1/"
    );
    assert_eq!(saved["env"]["ANTHROPIC_AUTH_TOKEN"], "synthetic-token");
    assert_eq!(saved["env"]["KEEP_THIS"], "value");
    assert_eq!(saved["env"]["OLD_MODEL"], "do-not-rewrite");
    assert_eq!(saved["alwaysThinkingEnabled"], true);
    assert_eq!(saved["hooks"], original["hooks"]);
    assert_eq!(saved["statusLine"], original["statusLine"]);
    assert_eq!(saved["futureField"], original["futureField"]);
}

#[tokio::test]
async fn claude_partial_deployment_patch_trims_clears_and_rejects_secrets() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    let path = home.join(".claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let cookie = server.login_cookie().await;

    let model = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"patch_deployment",
                    "payload":{"model":" public-chat "}
                }
            }),
        )
        .await;
    assert_eq!(model["ok"], true, "{model}");
    let revision = model["result"]["revision"].as_u64().unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["settings"]["model"],
        "public-chat"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["settings"]["gateway_configured"],
        false
    );

    let gateway = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"claude",
                    "type":"patch.deployment",
                    "payload":{"base_url":" https://gateway.example.test/v1 "}
                }
            }),
        )
        .await;
    assert_eq!(gateway["ok"], true, "{gateway}");
    let revision = gateway["result"]["revision"].as_u64().unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["settings"]["gateway_url"],
        "https://gateway.example.test/v1"
    );

    let secret = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"claude",
                    "type":"patch_deployment",
                    "payload":{"token":"synthetic-token"}
                }
            }),
        )
        .await;
    assert_eq!(secret["ok"], false, "{secret}");
    assert_eq!(
        secret["error"]["code"], "secret_requires_native",
        "{secret}"
    );
    assert_eq!(
        secret["error"]["message"], "Use the native secure input for this secret field",
        "{secret}"
    );
    for (payload, message) in [
        (json!({}), "Unknown Claude deployment field"),
        (
            json!({"baseUrl": "https://gateway.example.test/v1"}),
            "Unknown Claude deployment field",
        ),
        (
            json!({"base_url": "not-a-url"}),
            "deployment.base_url must be an http or https URL",
        ),
        (
            json!({"base_url": "https://user:pass@example.test"}),
            "deployment.base_url must be an http or https URL",
        ),
        (
            json!({"model": null}),
            "deployment.model must be a single-line string",
        ),
    ] {
        let rejected = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision":revision,
                    "action":{
                        "domain":"claude",
                        "type":"patch_deployment",
                        "payload":payload
                    }
                }),
            )
            .await;
        assert_eq!(rejected["ok"], false, "{payload}: {rejected}");
        assert_eq!(rejected["error"]["code"], "invalid_action", "{rejected}");
        assert_eq!(rejected["error"]["message"], message, "{rejected}");
    }
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["settings"]["model"],
        "public-chat"
    );
    assert!(!path.exists(), "staging must not write Claude settings");

    let clear_model = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"claude",
                    "type":"patchdeployment",
                    "payload":{"deployment":{"model":"  "}}
                }
            }),
        )
        .await;
    assert_eq!(clear_model["ok"], true, "{clear_model}");
    let revision = clear_model["result"]["revision"].as_u64().unwrap();
    let clear_gateway = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"claude",
                    "type":"patchdeployment",
                    "payload":{"deployment":{"base_url":""}}
                }
            }),
        )
        .await;
    assert_eq!(clear_gateway["ok"], true, "{clear_gateway}");
    let revision = clear_gateway["result"]["revision"].as_u64().unwrap();

    let no_op = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"claude",
                    "type":"patchdeployment",
                    "payload":{"base_url":""}
                }
            }),
        )
        .await;
    assert_eq!(no_op["ok"], true, "{no_op}");
    assert_eq!(no_op["result"]["revision"], revision, "{no_op}");

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"claude"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved, json!({}));
}

#[tokio::test]
async fn claude_reset_actions_discard_code_and_desktop_drafts() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    let library = home.join(".claude-desktop/configLibrary");
    let meta_path = library.join("_meta.json");
    let profile_path = library.join("profile.json");
    let developer_path = home.join(".claude/developer_settings.json");
    let settings_path = home.join(".claude/settings.json");
    fs::create_dir_all(&library).unwrap();
    fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    fs::write(&meta_path, r#"{"appliedId":"profile","entries":[]}"#).unwrap();
    fs::write(&profile_path, "{}\n").unwrap();
    fs::write(&developer_path, "{}\n").unwrap();
    fs::write(&settings_path, "{}\n").unwrap();
    let originals = [
        fs::read_to_string(&meta_path).unwrap(),
        fs::read_to_string(&profile_path).unwrap(),
        fs::read_to_string(&developer_path).unwrap(),
        fs::read_to_string(&settings_path).unwrap(),
    ];
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let mut revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();

    for action in ["cancel", "reset", "reload"] {
        for (kind, payload) in [
            ("patch", json!({"alwaysThinkingEnabled":true})),
            ("desktop_patch", json!({"inferenceProvider":"gateway"})),
            ("developer_patch", json!({"allowDevTools":true})),
        ] {
            let staged = server
                .ipc(
                    &cookie,
                    "dispatch",
                    json!({
                        "revision":revision,
                        "action":{"domain":"claude","type":kind,"payload":payload}
                    }),
                )
                .await;
            assert_eq!(staged["ok"], true, "{action} {kind}: {staged}");
            revision = staged["result"]["revision"].as_u64().unwrap();
        }
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(
            snapshot["result"]["snapshot"]["drafts"]["claude"]["dirty"], true,
            "{snapshot}"
        );
        let reset = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision":revision,"action":{"domain":"claude","type":action}}),
            )
            .await;
        assert_eq!(reset["ok"], true, "{action}: {reset}");
        assert_eq!(reset["result"]["revision"], revision + 1, "{reset}");
        revision += 1;
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(
            snapshot["result"]["snapshot"]["drafts"]["claude"]["dirty"], false,
            "{snapshot}"
        );
        assert_eq!(
            fs::read_to_string(&meta_path).unwrap(),
            originals[0],
            "{action}"
        );
        assert_eq!(
            fs::read_to_string(&profile_path).unwrap(),
            originals[1],
            "{action}"
        );
        assert_eq!(
            fs::read_to_string(&developer_path).unwrap(),
            originals[2],
            "{action}"
        );
        assert_eq!(
            fs::read_to_string(&settings_path).unwrap(),
            originals[3],
            "{action}"
        );
    }
}

#[tokio::test]
async fn claude_cancel_discards_a_pending_desktop_profile() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let library = server.dir.path().join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"claude",
                    "type":"desktop_patch",
                    "payload":{
                        "inferenceProvider":"gateway",
                        "inferenceGatewayBaseUrl":"http://127.0.0.1:4100"
                    }
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let revision = staged["result"]["revision"].as_u64().unwrap();
    assert_eq!(fs::read_dir(&library).unwrap().count(), 0);
    let cancelled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"claude","type":"cancel"}}),
        )
        .await;
    assert_eq!(cancelled["ok"], true, "{cancelled}");
    assert_eq!(cancelled["result"]["revision"], revision + 1, "{cancelled}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["claude"]["dirty"],
        false
    );
    assert_eq!(fs::read_dir(&library).unwrap().count(), 0);
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision + 1,"domains":["claude"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(fs::read_dir(&library).unwrap().count(), 0);
}

fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn claude_1m_config(window: u64) -> String {
    format!(
        "general_settings: {{master_key: router-key}}\nproviders:\n  local:\n    enabled: true\n    api_base: 'http://127.0.0.1:9/v1'\n    api_keys:\n      - name: default\n        value: local\nmodel_list:\n  - model_name: big-model\n    litellm_params: {{model: openai/big-model, api_key: local, api_base: 'http://127.0.0.1:9/v1'}}\n    model_info: {{id: a1b2c3d4, provider: local, max_input_tokens: {window}}}\nlitellm_settings:\n  public_model_groups: [big-model]\n"
    )
}

fn write_desktop_profile(dir: &std::path::Path, profile: &str) -> std::path::PathBuf {
    fs::create_dir_all(dir.join(".claude")).unwrap();
    fs::write(dir.join(".claude/settings.json"), "{}\n").unwrap();
    let library = dir.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), r#"{"appliedId":"profile"}"#).unwrap();
    let path = library.join("profile.json");
    fs::write(&path, profile).unwrap();
    path
}

fn desktop_record_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(".litellm-runtime/client-state/claude-generated-models.json")
}

#[tokio::test]
async fn claude_reload_repairs_legacy_empty_desktop_profile_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let profile = write_desktop_profile(
        dir.path(),
        r#"{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"https://gateway.example.test","inferenceModels":[],"modelPrefer1mContext":true}"#,
    );
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert!(stored.get("inferenceModels").is_none(), "{stored}");
    assert_eq!(stored["inferenceProvider"], "gateway");
    assert_eq!(
        stored["inferenceGatewayBaseUrl"],
        "https://gateway.example.test"
    );
    assert_eq!(stored["modelPrefer1mContext"], true);
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["desktop"]["models_configured"],
        false
    );
}

#[tokio::test]
async fn claude_reload_retires_generated_and_derived_desktop_model_lists() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let profile = write_desktop_profile(
        dir.path(),
        r#"{"inferenceProvider":"gateway","inferenceModels":["gpt-5.4","public-a"]}"#,
    );
    let record = desktop_record_path(dir.path());
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(&record, r#"{"claudeDesktop":["gpt-5.4","public-a"]}"#).unwrap();
    let _server = Server::launch(dir);
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert!(stored.get("inferenceModels").is_none(), "{stored}");
    assert!(!record.exists(), "the generated record must be cleared");

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let profile = write_desktop_profile(
        dir.path(),
        r#"{"inferenceProvider":"gateway","inferenceModels":["claude-mythos-abc123","claude-opus-4-6"]}"#,
    );
    let _server = Server::launch(dir);
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert!(stored.get("inferenceModels").is_none(), "{stored}");

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let profile = write_desktop_profile(
        dir.path(),
        r#"{"inferenceProvider":"gateway","inferenceModels":["claude-opus-4-6","my-model"]}"#,
    );
    let _server = Server::launch(dir);
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert_eq!(
        stored["inferenceModels"],
        json!(["claude-opus-4-6", "my-model"])
    );
}

#[tokio::test]
async fn claude_reload_sets_the_1m_preference_only_for_local_matching_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_loopback_port();
    fs::write(dir.path().join("router.yaml"), claude_1m_config(1_000_000)).unwrap();
    let profile = write_desktop_profile(
        dir.path(),
        &format!(
            r#"{{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"http://127.0.0.1:{port}","inferenceGatewayApiKey":"router-key"}}"#
        ),
    );
    let _server = Server::launch_with_port(dir, "300", &[], port);
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert_eq!(stored["modelPrefer1mContext"], true, "{stored}");

    let dir = tempfile::tempdir().unwrap();
    let port = free_loopback_port();
    fs::write(dir.path().join("router.yaml"), claude_1m_config(1_000_000)).unwrap();
    let profile = write_desktop_profile(
        dir.path(),
        &format!(
            r#"{{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"http://127.0.0.1:{port}","inferenceGatewayApiKey":"router-key","modelPrefer1mContext":false}}"#
        ),
    );
    let _server = Server::launch_with_port(dir, "300", &[], port);
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert_eq!(stored["modelPrefer1mContext"], false, "{stored}");

    let dir = tempfile::tempdir().unwrap();
    let port = free_loopback_port();
    fs::write(dir.path().join("router.yaml"), claude_1m_config(1_000_000)).unwrap();
    let profile = write_desktop_profile(
        dir.path(),
        r#"{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"https://relay.example.test","inferenceGatewayApiKey":"router-key"}"#,
    );
    let _server = Server::launch_with_port(dir, "300", &[], port);
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert!(stored.get("modelPrefer1mContext").is_none(), "{stored}");

    let dir = tempfile::tempdir().unwrap();
    let port = free_loopback_port();
    fs::write(dir.path().join("router.yaml"), claude_1m_config(500_000)).unwrap();
    let profile = write_desktop_profile(
        dir.path(),
        &format!(
            r#"{{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"http://127.0.0.1:{port}","inferenceGatewayApiKey":"router-key"}}"#
        ),
    );
    let _server = Server::launch_with_port(dir, "300", &[], port);
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert!(stored.get("modelPrefer1mContext").is_none(), "{stored}");

    let dir = tempfile::tempdir().unwrap();
    let port = free_loopback_port();
    fs::write(dir.path().join("router.yaml"), claude_1m_config(1_000_000)).unwrap();
    let profile = write_desktop_profile(
        dir.path(),
        &format!(
            r#"{{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"http://127.0.0.1:{port}","inferenceGatewayApiKey":"someone-else"}}"#
        ),
    );
    let _server = Server::launch_with_port(dir, "300", &[], port);
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert!(stored.get("modelPrefer1mContext").is_none(), "{stored}");
}

#[tokio::test]
async fn claude_snapshot_reports_generated_desktop_model_list_and_retires_on_reload() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(home.join(".claude/settings.json"), "{}\n").unwrap();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), r#"{"appliedId":"profile"}"#).unwrap();
    let profile = library.join("profile.json");
    fs::write(
        &profile,
        r#"{"inferenceProvider":"gateway","inferenceModels":["alpha-model"]}"#,
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["clients"]["claudeDesktop"]["model_list_enabled"],
        false,
        "{snapshot}"
    );
    let record = desktop_record_path(home);
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(&record, r#"{"claudeDesktop":["alpha-model"]}"#).unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["clients"]["claudeDesktop"]["model_list_enabled"],
        true,
        "{snapshot}"
    );
    fs::write(
        home.join(".claude/settings.json"),
        "{\"model\":\"changed\"}\n",
    )
    .unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["clients"]["claudeDesktop"]["model_list_enabled"],
        false,
        "{snapshot}"
    );
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert!(stored.get("inferenceModels").is_none(), "{stored}");
    assert!(!record.exists());
}

#[tokio::test]
async fn claude_snapshot_key_fingerprint_tracks_header_and_accepts_sealed_desktop_key() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    let settings = home.join(".claude/settings.json");
    fs::write(&settings, r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"sk-first"}}"#).unwrap();
    let library = home.join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), r#"{"appliedId":"profile"}"#).unwrap();
    let profile = library.join("profile.json");
    fs::write(
        &profile,
        format!(
            r#"{{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"{}","inferenceGatewayApiKey":"__sealed__:sealed-value"}}"#,
            server.proxy_base
        ),
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let claude = &snapshot["result"]["snapshot"]["domains"]["claude"];
    assert_eq!(claude["direct_api"]["auth_mode"], "bearer");
    assert_eq!(claude["direct_api"]["key_configured"], true);
    let first = claude["direct_api"]["key_fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!first.is_empty());
    assert!(!snapshot.to_string().contains("sk-first"));
    assert_eq!(claude["clients"]["claudeDesktop"]["uses_local_api"], true);
    assert_eq!(claude["clients"]["claudeDesktop"]["uses_yrapi_api"], true);

    fs::write(&settings, r#"{"env":{"ANTHROPIC_API_KEY":"sk-first"}}"#).unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let claude = &snapshot["result"]["snapshot"]["domains"]["claude"];
    assert_eq!(claude["direct_api"]["auth_mode"], "x-api-key");
    let moved = claude["direct_api"]["key_fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(moved, first);

    fs::write(&settings, r#"{"env":{"ANTHROPIC_API_KEY":"sk-second"}}"#).unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let second =
        snapshot["result"]["snapshot"]["domains"]["claude"]["direct_api"]["key_fingerprint"]
            .as_str()
            .unwrap()
            .to_owned();
    assert_ne!(second, moved);

    fs::write(
        &profile,
        format!(
            r#"{{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"{}","inferenceGatewayApiKey":"not-the-local-key"}}"#,
            server.proxy_base
        ),
    )
    .unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let claude = &snapshot["result"]["snapshot"]["domains"]["claude"];
    assert_eq!(claude["clients"]["claudeDesktop"]["uses_local_api"], true);
    assert_eq!(claude["clients"]["claudeDesktop"]["uses_yrapi_api"], false);
}

#[tokio::test]
async fn claude_code_model_list_switch_stages_picker_and_records_generated_names() {
    // Ported from test_core_claude_desktop.py::test_generated_model_lists_follow_the_public_list_and_its_own_switch.
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let enabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "claude",
                    "type": "claude.models.set",
                    "payload": {"client": "claudeCode", "enabled": true}
                }
            }),
        )
        .await;
    assert_eq!(enabled["ok"], true, "{enabled}");
    assert_eq!(enabled["result"]["revision"], 1, "{enabled}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["clients"]["claudeCode"]["model_list_enabled"],
        true,
        "{snapshot}"
    );
    let settings_path = server.dir.path().join(".claude/settings.json");
    assert!(
        !settings_path.exists(),
        "the toggle stays staged until Apply"
    );

    let applied = server
        .ipc(&cookie, "apply", json!({"revision": 1, "domain": "claude"}))
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(settings["modelPicker"]["replaceBuiltInOptions"], true);
    let options = settings["modelPicker"]["options"].as_array().unwrap();
    assert_eq!(options.len(), 1, "{settings}");
    let model = options[0]["model"].as_str().unwrap();
    assert_eq!(model.trim_end_matches("[1m]"), "claude-mythos-06ace4");
    assert_eq!(options[0]["label"], "default-chat");
    let record: Value =
        serde_json::from_str(&fs::read_to_string(desktop_record_path(server.dir.path())).unwrap())
            .unwrap();
    assert_eq!(record["claudeCode"], json!(["default-chat"]));

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let disabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "claude",
                    "type": "claude_models_set",
                    "payload": {"client": "claudeCode", "model_list_enabled": false}
                }
            }),
        )
        .await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    assert_eq!(disabled["result"]["revision"], revision + 1, "{disabled}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": revision + 1, "domain": "claude"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(settings.get("modelPicker").is_none(), "{settings}");
    assert!(!desktop_record_path(server.dir.path()).exists());
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["clients"]["claudeCode"]["model_list_enabled"],
        false,
        "{snapshot}"
    );
}

#[tokio::test]
async fn claude_desktop_model_list_switch_derives_aliases_and_clears_to_discovery() {
    // Ported from test_core_claude_desktop.py::test_desktop_model_list_replaces_its_own_list_and_clears_to_discovery.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let profile = write_desktop_profile(
        dir.path(),
        r#"{"inferenceProvider":"gateway","inferenceModels":[{"name":"hand-written"}]}"#,
    );
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let before = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        before["result"]["snapshot"]["domains"]["claude"]["clients"]["claudeDesktop"]["model_list_enabled"],
        false,
        "{before}"
    );

    let enabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "claude",
                    "type": "claude.models.set",
                    "payload": {"client": "claudeDesktop", "enabled": true}
                }
            }),
        )
        .await;
    assert_eq!(enabled["ok"], true, "{enabled}");
    assert_eq!(enabled["result"]["revision"], 1, "{enabled}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let desktop = &snapshot["result"]["snapshot"]["domains"]["claude"];
    assert_eq!(
        desktop["clients"]["claudeDesktop"]["model_list_enabled"],
        true
    );
    assert_eq!(
        desktop["desktop"]["model_names"],
        json!(["claude-mythos-06ace4"])
    );
    let applied = server
        .ipc(&cookie, "apply", json!({"revision": 1, "domain": "claude"}))
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert_eq!(
        stored["inferenceModels"],
        json!([{"name": "claude-mythos-06ace4", "labelOverride": "default-chat"}])
    );
    let record: Value =
        serde_json::from_str(&fs::read_to_string(desktop_record_path(server.dir.path())).unwrap())
            .unwrap();
    assert_eq!(record["claudeDesktop"], json!(["claude-mythos-06ace4"]));

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let disabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "claude",
                    "type": "claude_models_set",
                    "payload": {"client": "claudeDesktop", "enabled": false}
                }
            }),
        )
        .await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    assert_eq!(disabled["result"]["revision"], revision + 1, "{disabled}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": revision + 1, "domain": "claude"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: Value = serde_json::from_str(&fs::read_to_string(&profile).unwrap()).unwrap();
    assert!(
        stored.get("inferenceModels").is_none(),
        "an empty list clears the key so Desktop returns to discovery: {stored}"
    );
    assert!(!desktop_record_path(server.dir.path()).exists());
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let desktop = &snapshot["result"]["snapshot"]["domains"]["claude"];
    assert_eq!(
        desktop["clients"]["claudeDesktop"]["model_list_enabled"],
        false
    );
    assert_eq!(desktop["desktop"]["model_names"], json!([]));
}

#[tokio::test]
async fn claude_model_list_switch_enforces_plugin_ownership_and_reports_empty_catalog() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let settings = server.dir.path().join(".claude/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(
        &settings,
        json!({
            "enabledPlugins": {"model-list-plugin@example": true},
            "env": {
                "ANTHROPIC_BASE_URL": server.proxy_base,
                "ANTHROPIC_AUTH_TOKEN": "sk-young-router"
            }
        })
        .to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let guarded = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "claude",
                    "type": "claude.models.set",
                    "payload": {"client": "claudeCode", "enabled": true}
                }
            }),
        )
        .await;
    assert_eq!(guarded["ok"], false, "{guarded}");
    assert_eq!(guarded["error"]["code"], "invalid_action", "{guarded}");
    assert_eq!(
        guarded["error"]["message"],
        "The model list plugin manages Claude Code's model list; use it to enable or disable synchronization"
    );

    let invalid = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "claude",
                    "type": "claude.models.set",
                    "payload": {"client": "claudeDesktop", "enabled": "yes"}
                }
            }),
        )
        .await;
    assert_eq!(invalid["ok"], false, "{invalid}");
    assert_eq!(invalid["error"]["code"], "invalid_action", "{invalid}");
    assert_eq!(
        invalid["error"]["message"],
        "The Claude model-list switch is invalid"
    );

    let empty = Server::start("providers: {}\nmodel_list: []\n");
    let cookie = empty.login_cookie().await;
    let unavailable = empty
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "claude",
                    "type": "claude.models.set",
                    "payload": {"client": "claudeDesktop", "enabled": true}
                }
            }),
        )
        .await;
    assert_eq!(unavailable["ok"], false, "{unavailable}");
    assert_eq!(
        unavailable["error"]["code"], "invalid_action",
        "{unavailable}"
    );
    assert_eq!(
        unavailable["error"]["message"],
        "Young Router is not running or exposes no models"
    );
}

#[tokio::test]
async fn codex_search_switch_writes_provider_opt_in_and_live_search_mode() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let home = dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let original = "model = \"default-chat\"\nmodel_provider = \"newapi\"\n\n[model_providers.newapi]\nname = \"newapi\"\nbase_url = \"http://127.0.0.1:4999/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = true\n";
    let config_path = home.join("config.toml");
    fs::write(&config_path, original).unwrap();
    fs::write(home.join("auth.json"), "{}\n").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let enabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "codex",
                    "type": "codex_search_set",
                    "payload": {"enabled": true}
                }
            }),
        )
        .await;
    assert_eq!(enabled["ok"], true, "{enabled}");
    assert_eq!(enabled["result"]["revision"], 1, "{enabled}");
    assert_eq!(fs::read_to_string(&config_path).unwrap(), original);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let codex = &snapshot["result"]["snapshot"]["domains"]["codex"];
    assert_eq!(codex["standalone_search"], true, "{snapshot}");
    assert_eq!(codex["structured"]["web_search"], "live", "{snapshot}");
    let provider = codex["structured"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "newapi")
        .unwrap();
    assert_eq!(provider["supports_standalone_web_search"], true);
    let applied = server
        .ipc(&cookie, "apply", json!({"revision": 1, "domain": "codex"}))
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(stored["web_search"].as_str(), Some("live"));
    assert_eq!(
        stored["model_providers"]["newapi"]["supports_standalone_web_search"].as_bool(),
        Some(true)
    );

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let disabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "codex",
                    "type": "codex_search",
                    "payload": {"enabled": false}
                }
            }),
        )
        .await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let codex = &snapshot["result"]["snapshot"]["domains"]["codex"];
    assert_eq!(codex["standalone_search"], false);
    assert!(codex["structured"]["web_search"].is_null(), "{snapshot}");
    let provider = codex["structured"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "newapi")
        .unwrap();
    assert_eq!(provider["supports_standalone_web_search"], false);
    let revision = disabled["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": revision, "domain": "codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert!(stored.get("web_search").is_none(), "{stored:?}");
    assert_eq!(
        stored["model_providers"]["newapi"]["supports_standalone_web_search"].as_bool(),
        Some(false)
    );

    let invalid = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": applied["result"]["revision"],
                "action": {
                    "domain": "codex",
                    "type": "codex_search_set",
                    "payload": {"enabled": "yes"}
                }
            }),
        )
        .await;
    assert_eq!(invalid["error"]["code"], "invalid_action", "{invalid}");
    assert_eq!(
        invalid["error"]["message"],
        "The Codex search switch is invalid"
    );

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    fs::create_dir_all(dir.path().join(".codex")).unwrap();
    fs::write(
        dir.path().join(".codex/config.toml"),
        "model = \"default-chat\"\nmodel_provider = \"missing\"\n",
    )
    .unwrap();
    fs::write(dir.path().join(".codex/auth.json"), "{}\n").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let unavailable = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "codex",
                    "type": "codex_search_set",
                    "payload": {"enabled": true}
                }
            }),
        )
        .await;
    assert_eq!(
        unavailable["error"]["code"], "invalid_action",
        "{unavailable}"
    );
    assert_eq!(
        unavailable["error"]["message"],
        "The selected Codex provider has no editable row"
    );
}

#[tokio::test]
async fn codex_feature_switch_syncs_discovered_plugin_runtime_and_installs_missing_plugins() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let home = dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let config_path = home.join("config.toml");
    fs::write(&config_path, "[features]\njs_repl = false\n").unwrap();
    fs::write(home.join("auth.json"), "{}\n").unwrap();
    let cache = home.join("plugins/cache/openai-bundled");
    let future = cache.join("future/1.0.0");
    fs::create_dir_all(future.join("skills/future")).unwrap();
    fs::write(future.join(".mcp.json"), "{}\n").unwrap();
    let runtime = cache.join("runtime/1.0.0");
    fs::create_dir_all(&runtime).unwrap();
    fs::write(
        runtime.join(".mcp.json"),
        r#"{"mcpServers":{"cua_repl":{"env":{"CUA_REPL_ENABLED_SURFACES":"future"}}}}"#,
    )
    .unwrap();
    let fake_cli = dir.path().join("fake-codex");
    fs::write(&fake_cli, "#!/bin/sh\nprintf '{\"ok\":true}\\n'\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&fake_cli).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_cli, permissions).unwrap();
    }
    let server = Server::launch_with(
        dir,
        "300",
        &[(
            "YOUNG_ROUTER_CODEX_EXECUTABLE".to_owned(),
            fake_cli.to_string_lossy().into_owned(),
        )],
    );
    let cookie = server.login_cookie().await;
    let enabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "codex",
                    "type": "codex_feature_set",
                    "payload": {"feature": "future_use", "enabled": true}
                }
            }),
        )
        .await;
    assert_eq!(enabled["ok"], true, "{enabled}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let structured = &snapshot["result"]["snapshot"]["domains"]["codex"]["structured"];
    assert_eq!(structured["features"]["future_use"], true, "{snapshot}");
    assert_eq!(structured["features"]["js_repl"], false);
    let plugins = structured["plugins"].as_array().unwrap();
    assert!(
        plugins
            .iter()
            .any(|row| { row["id"] == "future@openai-bundled" && row["enabled"] == true })
    );
    assert!(
        plugins
            .iter()
            .any(|row| { row["id"] == "runtime@openai-bundled" && row["enabled"] == true })
    );
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": enabled["result"]["revision"], "domain": "codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(stored["features"]["future_use"].as_bool(), Some(true));
    assert_eq!(stored["features"]["js_repl"].as_bool(), Some(false));
    assert_eq!(
        stored["plugins"]["future@openai-bundled"]["enabled"].as_bool(),
        Some(true)
    );
    assert_eq!(
        stored["plugins"]["runtime@openai-bundled"]["enabled"].as_bool(),
        Some(true)
    );

    let revision = applied["result"]["revision"].as_u64().unwrap();
    let unknown = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "codex",
                    "type": "codex_feature_set",
                    "payload": {"feature": "unknown_use", "enabled": true}
                }
            }),
        )
        .await;
    assert_eq!(unknown["error"]["code"], "invalid_action", "{unknown}");
    assert_eq!(
        unknown["error"]["message"],
        "Codex did not declare the requested desktop surface"
    );
    let invalid = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "codex",
                    "type": "codex_feature_set",
                    "payload": {"feature": "not_a_surface", "enabled": true}
                }
            }),
        )
        .await;
    assert_eq!(
        invalid["error"]["message"],
        "The Codex feature switch is invalid"
    );

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let disabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "codex",
                    "type": "codex_feature_set",
                    "payload": {"feature": "future_use", "enabled": false}
                }
            }),
        )
        .await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": disabled["result"]["revision"], "domain": "codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(stored["features"]["future_use"].as_bool(), Some(false));
    assert_eq!(
        stored["plugins"]["future@openai-bundled"]["enabled"].as_bool(),
        Some(false)
    );
    assert_eq!(
        stored["plugins"]["runtime@openai-bundled"]["enabled"].as_bool(),
        Some(false)
    );
}

#[tokio::test]
async fn codex_structured_patch_round_trips_permissions_agents_and_advanced() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let home = dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let original = r#"unknown_setting = "preserve"
sandbox_mode = "workspace-write"
approval_policy = "on-request"
file_opener = "cursor"

[sandbox_workspace_write]
network_access = true
writable_roots = ["/tmp"]

[agents]
max_threads = 2
max_depth = 1
job_max_runtime_seconds = 300
interrupt_message = false
unknown_agent = "keep"

[shell_environment_policy]
inherit = "all"
unrelated = "keep"

[history]
persistence = "none"
unrelated = 7

[skills]
zeta = {}
alpha = {}
"#;
    let config_path = home.join("config.toml");
    fs::write(&config_path, original).unwrap();
    fs::write(home.join("auth.json"), "{}\n").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {
                        "file_opener": "windsurf",
                        "permissions": {
                            "mode": "profile",
                            "default_permissions": ":workspace",
                            "approval_policy": {"granular": {"sandbox_approval": true}},
                            "approvals_reviewer": "guardian_subagent",
                            "sandbox_mode": "ignored-in-profile-mode",
                            "network_access": "ignored-in-profile-mode",
                            "writable_roots": [""]
                        },
                        "agents": {
                            "max_threads": 4,
                            "max_depth": null,
                            "job_max_runtime_seconds": null,
                            "interrupt_message": true
                        },
                        "advanced": {
                            "shell_environment_inherit": "core",
                            "history_persistence": "save-all",
                            "agents_max_threads": " 8 ",
                            "agents_max_depth": 3,
                            "file_opener": "vscode",
                            "mcp_oauth_credentials_store": "keyring"
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(fs::read_to_string(&config_path).unwrap(), original);

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let structured = &snapshot["result"]["snapshot"]["domains"]["codex"]["structured"];
    assert_eq!(
        structured["permissions"],
        json!({
            "mode": "profile",
            "sandbox_mode": null,
            "approval_policy": {"granular": {"sandbox_approval": true}},
            "approvals_reviewer": "guardian_subagent",
            "default_permissions": ":workspace",
            "network_access": null,
            "writable_roots": null
        }),
        "{snapshot}"
    );
    assert_eq!(
        structured["agents"],
        json!({
            "max_threads": 8,
            "max_depth": 3,
            "interrupt_message": true,
            "unknown_agent": "keep"
        }),
        "{snapshot}"
    );
    assert_eq!(structured["skills"], json!(["alpha", "zeta"]));
    assert_eq!(
        structured["advanced"],
        json!({
            "shell_environment_inherit": "core",
            "history_persistence": "save-all",
            "agents_max_threads": "8",
            "agents_max_depth": "3",
            "mcp_oauth_credentials_store": "configured"
        }),
        "{snapshot}"
    );
    assert_eq!(
        structured["file_opener"], "windsurf",
        "top-level file_opener must win over advanced.file_opener: {snapshot}"
    );

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": staged["result"]["revision"], "domain": "codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(stored["unknown_setting"].as_str(), Some("preserve"));
    assert!(stored.get("sandbox_mode").is_none());
    assert!(stored.get("sandbox_workspace_write").is_none());
    assert_eq!(stored["default_permissions"].as_str(), Some(":workspace"));
    assert_eq!(
        stored["approval_policy"]["granular"]["sandbox_approval"].as_bool(),
        Some(true)
    );
    assert_eq!(
        stored["approvals_reviewer"].as_str(),
        Some("guardian_subagent")
    );
    assert_eq!(stored["file_opener"].as_str(), Some("windsurf"));
    assert_eq!(
        stored["mcp_oauth_credentials_store"].as_str(),
        Some("keyring")
    );
    assert_eq!(stored["agents"]["max_threads"].as_integer(), Some(8));
    assert_eq!(stored["agents"]["max_depth"].as_integer(), Some(3));
    assert_eq!(stored["agents"]["interrupt_message"].as_bool(), Some(true));
    assert_eq!(stored["agents"]["unknown_agent"].as_str(), Some("keep"));
    assert!(stored["agents"].get("job_max_runtime_seconds").is_none());
    assert_eq!(
        stored["shell_environment_policy"]["inherit"].as_str(),
        Some("core")
    );
    assert_eq!(
        stored["shell_environment_policy"]["unrelated"].as_str(),
        Some("keep")
    );
    assert_eq!(stored["history"]["persistence"].as_str(), Some("save-all"));
    assert_eq!(stored["history"]["unrelated"].as_integer(), Some(7));

    let legacy = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": applied["result"]["revision"],
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {
                        "permissions": {"mode": "legacy"},
                        "agents": {"max_threads": null, "interrupt_message": null},
                        "advanced": {
                            "shell_environment_inherit": null,
                            "history_persistence": null,
                            "agents_max_threads": "",
                            "agents_max_depth": null,
                            "file_opener": null,
                            "mcp_oauth_credentials_store": null
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(legacy["ok"], true, "{legacy}");
    let legacy_applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": legacy["result"]["revision"], "domain": "codex"}),
        )
        .await;
    assert_eq!(legacy_applied["ok"], true, "{legacy_applied}");
    let stored: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(stored["sandbox_mode"].as_str(), Some("workspace-write"));
    assert!(stored.get("default_permissions").is_none());
    assert!(stored.get("sandbox_workspace_write").is_none());
    assert_eq!(
        stored["approvals_reviewer"].as_str(),
        Some("guardian_subagent")
    );
    assert_eq!(stored["agents"]["unknown_agent"].as_str(), Some("keep"));
    assert!(stored["agents"].get("max_threads").is_none());
    assert!(stored["agents"].get("max_depth").is_none());
    assert!(stored["agents"].get("interrupt_message").is_none());
    assert!(stored["shell_environment_policy"].get("inherit").is_none());
    assert_eq!(
        stored["shell_environment_policy"]["unrelated"].as_str(),
        Some("keep")
    );
    assert!(stored["history"].get("persistence").is_none());
    assert_eq!(stored["history"]["unrelated"].as_integer(), Some(7));
    assert!(stored.get("file_opener").is_none());
    assert!(stored.get("mcp_oauth_credentials_store").is_none());

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let structured = &snapshot["result"]["snapshot"]["domains"]["codex"]["structured"];
    assert_eq!(structured["permissions"]["mode"], "legacy", "{snapshot}");
    assert!(structured["advanced"]["shell_environment_inherit"].is_null());
    assert!(structured["advanced"]["agents_max_threads"].is_null());
    assert!(structured["advanced"]["agents_max_depth"].is_null());

    let unset = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": legacy_applied["result"]["revision"],
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {
                        "permissions": {
                            "mode": "unset",
                            "approval_policy": null,
                            "approvals_reviewer": null
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(unset["ok"], true, "{unset}");
    let unset_applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": unset["result"]["revision"], "domain": "codex"}),
        )
        .await;
    assert_eq!(unset_applied["ok"], true, "{unset_applied}");
    let stored: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert!(stored.get("sandbox_mode").is_none());
    assert!(stored.get("default_permissions").is_none());
    assert!(stored.get("approval_policy").is_none());
    assert!(stored.get("approvals_reviewer").is_none());

    let rejected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": unset_applied["result"]["revision"],
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {"advanced": {"unknown": true}}
                }
            }),
        )
        .await;
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["error"]["code"], "invalid_action", "{rejected}");
}

#[tokio::test]
async fn codex_structured_patch_preserves_toml_text_and_redacts_runtime_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let home = dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let original = r#"# top-level comment must survive
model = "original"
openai_base_url = "https://openai.example.test/v1?token=openai-secret&mode=normal"
file_opener = "cursor"
model_provider = "custom"
unknown_setting = "preserve"  # trailing spacing

[sandbox_workspace_write]
network_access = false
writable_roots = ["/tmp"]

[agents]
max_threads = 2
unknown_agent = "keep"  # untouched

[features]
future_keep = true
# keep feature comment
js_repl = false

[history]
persistence = "none"
unknown_history = 7

[model_providers.custom]
name = "Custom"
base_url = "https://provider.example.test/v1?token=provider-secret&mode=normal"
model_catalog_url = "https://catalog.example.test/models?key=catalog-secret&x=1"
wire_api = "responses"

[plugins.old-plugin]
enabled = false

[mcp_servers.keep]
command = "tool --token=command-secret"
url = ""
env = { OPENAI_API_KEY = "env-secret", NORMAL = "safe-value" }

[mcp_servers.empty]
command = ""
url = ""

[mcp_servers.stdio]
command = "run"
url = ""

[mcp_servers.http]
command = ""
url = "https://mcp.example.test/run?key=mcp-secret&safe=yes"

[mcp_servers.delete]
command = "old"
"#;
    let config_path = home.join("config.toml");
    fs::write(&config_path, original).unwrap();
    fs::write(
        home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"snapshot-auth-secret","extra":"keep"}"#,
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let codex = &initial["result"]["snapshot"]["domains"]["codex"];
    let structured = &codex["structured"];
    let serialized = initial.to_string();
    for secret in [
        "snapshot-auth-secret",
        "openai-secret",
        "provider-secret",
        "catalog-secret",
        "command-secret",
        "env-secret",
        "mcp-secret",
    ] {
        assert!(!serialized.contains(secret), "{secret}: {initial}");
    }
    assert_eq!(structured["api_key"], "configured", "{initial}");
    assert_eq!(
        structured["openai_base_url"],
        "https://openai.example.test/v1?token=configured&mode=normal"
    );
    let provider = structured["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "custom")
        .unwrap();
    assert_eq!(
        provider["base_url"],
        "https://provider.example.test/v1?token=configured&mode=normal"
    );
    assert_eq!(
        provider["model_catalog_url"],
        "https://catalog.example.test/models?key=configured&x=1"
    );
    assert_eq!(codex["direct_api"]["base_url"], "", "{initial}");
    assert_eq!(codex["direct_api"]["model_catalog_url"], "", "{initial}");
    let server_row = |id: &str| {
        structured["mcp_servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap()
    };
    assert_eq!(server_row("empty")["transport"], "unknown");
    assert_eq!(server_row("stdio")["transport"], "stdio");
    assert_eq!(server_row("http")["transport"], "http");
    assert_eq!(server_row("keep")["command"], "tool --token=configured");
    assert_eq!(server_row("keep")["env"]["OPENAI_API_KEY"], "configured");
    assert_eq!(server_row("keep")["env"]["NORMAL"], "safe-value");
    assert_eq!(
        server_row("http")["url"],
        "https://mcp.example.test/run?key=configured&safe=yes"
    );

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {
                        "file_opener": "windsurf",
                        "permissions": {
                            "mode": "profile",
                            "default_permissions": ":workspace"
                        },
                        "features": {
                            "js_repl": true,
                            "future_use": true
                        },
                        "agents": {
                            "max_threads": 4,
                            "max_depth": 2,
                            "interrupt_message": true
                        },
                        "mcp_servers": [
                            {"id":"keep","enabled":true},
                            {
                                "id":"added",
                                "command":"new-mcp",
                                "args":["--flag"],
                                "env":{"NORMAL":"one"},
                                "transport":"stdio"
                            },
                            {"id":"delete","delete":true}
                        ],
                        "plugins": [{"id":"new-plugin","enabled":true}],
                        "apps": [{"id":"new-app","enabled":false}],
                        "advanced": {
                            "file_opener": "cursor",
                            "agents_max_threads": " 8 ",
                            "history_persistence": "save-all"
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(
        fs::read_to_string(&config_path).unwrap(),
        original,
        "staging must not change the disk"
    );
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": staged["result"]["revision"], "domain": "codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");

    let saved = fs::read_to_string(&config_path).unwrap();
    assert!(saved.starts_with("# top-level comment must survive\n"));
    assert!(saved.contains("unknown_setting = \"preserve\"  # trailing spacing"));
    assert!(saved.contains("# keep feature comment\njs_repl = true"));
    assert!(saved.contains("future_keep = true"));
    assert!(saved.contains("future_use = true"));
    assert!(saved.contains("unknown_agent = \"keep\"  # untouched"));
    assert!(saved.contains("max_threads = 8"));
    assert!(saved.contains("max_depth = 2"));
    assert!(saved.contains("interrupt_message = true"));
    assert!(saved.contains("file_opener = \"windsurf\""));
    assert!(!saved.contains("file_opener = \"cursor\""));
    assert!(saved.contains("default_permissions = \":workspace\""));
    assert!(!saved.contains("[sandbox_workspace_write]"));
    assert!(saved.contains("[history]\npersistence = \"save-all\"\nunknown_history = 7"));
    assert!(saved.contains("[plugins.new-plugin]\nenabled = true"));
    assert!(!saved.contains("[plugins.old-plugin]"));
    assert!(saved.contains("[apps.new-app]\nenabled = false"));
    assert!(saved.contains("[mcp_servers.keep]"));
    assert!(saved.contains("[mcp_servers.added]"));
    for removed in [
        "[mcp_servers.empty]",
        "[mcp_servers.stdio]",
        "[mcp_servers.http]",
        "[mcp_servers.delete]",
    ] {
        assert!(!saved.contains(removed), "{removed}: {saved}");
    }
    let parsed: toml::Value = toml::from_str(&saved).unwrap();
    assert_eq!(parsed["file_opener"].as_str(), Some("windsurf"));
    assert_eq!(parsed["agents"]["max_threads"].as_integer(), Some(8));
    assert_eq!(
        parsed["mcp_servers"]["keep"]["enabled"].as_bool(),
        Some(true)
    );
    assert_eq!(
        parsed["mcp_servers"]["added"]["args"][0].as_str(),
        Some("--flag")
    );

    let revision = applied["result"]["revision"].as_u64().unwrap();
    let rejected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {"features": {"js_repl": "not-a-bool"}}
                }
            }),
        )
        .await;
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["error"]["code"], "invalid_action", "{rejected}");
    assert_eq!(
        rejected["error"]["message"], "The Codex settings patch is invalid",
        "{rejected}"
    );
    assert_eq!(fs::read_to_string(&config_path).unwrap(), saved);
    let after = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        after["result"]["snapshot"]["domains"]["codex"]["structured"]["features"]["js_repl"],
        true
    );
    assert_eq!(
        after["result"]["snapshot"]["domains"]["codex"]["structured"]["file_opener"],
        "windsurf"
    );
}

#[tokio::test]
async fn codex_inline_sandbox_patch_requires_raw_toml() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let home = dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let original = r#"# inline sandbox comment
unknown_setting = "preserve"
sandbox_workspace_write = { network_access = false, custom = "keep" }
"#;
    let config_path = home.join("config.toml");
    fs::write(&config_path, original).unwrap();
    fs::write(home.join("auth.json"), "{}\n").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let rejected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {"permissions": {"network_access": true}}
                }
            }),
        )
        .await;
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["error"]["code"], "invalid_action", "{rejected}");
    assert_eq!(
        rejected["error"]["message"],
        "sandbox_workspace_write uses inline TOML; edit the raw TOML instead",
        "{rejected}"
    );
    assert_eq!(fs::read_to_string(&config_path).unwrap(), original);

    let switched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {"permissions": {"mode": "profile"}}
                }
            }),
        )
        .await;
    assert_eq!(switched["ok"], true, "{switched}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": switched["result"]["revision"], "domain": "codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved = fs::read_to_string(&config_path).unwrap();
    assert!(saved.starts_with("# inline sandbox comment\n"));
    assert!(saved.contains("unknown_setting = \"preserve\""));
    assert!(saved.contains("default_permissions = \":workspace\""));
    assert!(!saved.contains("sandbox_workspace_write"));
}

#[tokio::test]
async fn codex_patch_provider_list_replaces_removed_rows_and_updates_direct_connection() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let home = dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let config_path = home.join("config.toml");
    fs::write(
        &config_path,
        "model = \"direct-model\"\nmodel_provider = \"relay\"\n\n[model_providers.relay]\nname = \"Relay\"\nbase_url = \"https://old-relay.example.test/v1\"\nwire_api = \"responses\"\n",
    )
    .unwrap();
    fs::write(home.join("auth.json"), "{}\n").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {
                        "providers": [{
                            "id": "renamed-relay",
                            "name": "Relay",
                            "base_url": "https://new-relay.example.test/v1",
                            "wire_api": "responses",
                            "auth_mode": "none"
                        }],
                        "direct_connection": {
                            "provider": "renamed-relay",
                            "base_url": "https://new-relay.example.test/v1"
                        },
                        "model_provider": "renamed-relay"
                    }
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": staged["result"]["revision"], "domain": "codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(stored["model_provider"].as_str(), Some("renamed-relay"));
    assert!(stored["model_providers"].get("relay").is_none());
    assert_eq!(
        stored["model_providers"]["renamed-relay"]["base_url"].as_str(),
        Some("https://new-relay.example.test/v1")
    );

    let rejected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": applied["result"]["revision"],
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {"providers": [{"id": "renamed-relay", "wire_api": "chat"}]}
                }
            }),
        )
        .await;
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["error"]["code"], "invalid_action", "{rejected}");
}

#[tokio::test]
async fn codex_patch_select_model_reset_and_legacy_aliases_work() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let home = dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let original = "model = \"old-model\"\nmodel_provider = \"local\"\n\n[model_providers.local]\nname = \"Local\"\nbase_url = \"https://old.example/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = true\n";
    let config_path = home.join("config.toml");
    fs::write(&config_path, original).unwrap();
    fs::write(home.join("auth.json"), "{}\n").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {
                    "domain": "codex",
                    "type": "patch",
                    "payload": {"model_reasoning_effort": "high"}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(fs::read_to_string(&config_path).unwrap(), original);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["codex"]["dirty"],
        true
    );
    let applied = server
        .ipc(&cookie, "apply", json!({"revision": 1, "domain": "codex"}))
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(stored["model_reasoning_effort"].as_str(), Some("high"));

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let alias = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {"domain": "codex", "type": "codex.uselocalapi", "payload": {}}
            }),
        )
        .await;
    assert_eq!(alias["ok"], true, "{alias}");
    let revision = alias["result"]["revision"].as_u64().unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["codex"]["dirty"], true,
        "{snapshot}"
    );
    let cancelled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision": revision, "action": {"domain": "codex", "type": "cancel"}}),
        )
        .await;
    assert_eq!(cancelled["ok"], true, "{cancelled}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["codex"]["dirty"],
        false
    );

    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let selected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "codex",
                    "type": "select_model",
                    "payload": {"selection": {"model": "default-chat", "provider": "default", "deployment_id": "a1b2c3d4"}}
                }
            }),
        )
        .await;
    assert_eq!(selected["ok"], true, "{selected}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": selected["result"]["revision"], "domain": "codex"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(stored["model"].as_str(), Some("default-chat"));
    assert_eq!(stored["model_provider"].as_str(), Some("local"));
    assert_eq!(stored["web_search"].as_str(), Some("live"));
    assert_eq!(
        stored["model_providers"]["local"]["base_url"].as_str(),
        Some(format!("{}/v1", server.proxy_base).as_str())
    );
    assert_eq!(
        stored["model_providers"]["local"]["model_catalog_url"].as_str(),
        Some(format!("{}/codex/models", server.proxy_base).as_str())
    );
    assert_eq!(
        stored["model_providers"]["local"]["requires_openai_auth"].as_bool(),
        Some(true)
    );
    assert_eq!(
        stored["model_providers"]["local"]["supports_standalone_web_search"].as_bool(),
        Some(true)
    );
    let auth: Value =
        serde_json::from_str(&fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-young-router");

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let mut revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    for (action, value) in [
        ("reset", "low"),
        ("cancel", "medium"),
        ("reload", "minimal"),
        ("restore_defaults", "low"),
    ] {
        let staged = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision": revision,
                    "action": {
                        "domain": "codex",
                        "type": "patch",
                        "payload": {"model_verbosity": value}
                    }
                }),
            )
            .await;
        assert_eq!(staged["ok"], true, "{staged}");
        revision = staged["result"]["revision"].as_u64().unwrap();
        let reset = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision": revision, "action": {"domain": "codex", "type": action}}),
            )
            .await;
        assert_eq!(reset["ok"], true, "{action}: {reset}");
        revision = reset["result"]["revision"].as_u64().unwrap();
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(
            snapshot["result"]["snapshot"]["drafts"]["codex"]["dirty"], false,
            "{action}: {snapshot}"
        );
    }

    let left_alias = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {"domain": "codex", "type": "codex.leavelocalapi", "payload": {}}
            }),
        )
        .await;
    assert_eq!(left_alias["ok"], true, "{left_alias}");
}

#[tokio::test]
async fn antigravity_and_clients_legacy_reset_and_default_model_aliases_work() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let antigravity_path = dir.path().join(".gemini/config/config.json");
    fs::create_dir_all(antigravity_path.parent().unwrap()).unwrap();
    fs::write(&antigravity_path, "{\"models\":{}}").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let missing = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {"domain": "antigravity", "type": "setdefaultmodel", "payload": {"model": ""}}
            }),
        )
        .await;
    assert_eq!(missing["ok"], false, "{missing}");
    assert_eq!(missing["error"]["message"], "A model is required");
    let selected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": 0,
                "action": {"domain": "antigravity", "type": "setdefaultmodel", "payload": {"model": "default-chat"}}
            }),
        )
        .await;
    assert_eq!(selected["ok"], true, "{selected}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": selected["result"]["revision"], "domain": "antigravity"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: Value =
        serde_json::from_str(&fs::read_to_string(&antigravity_path).unwrap()).unwrap();
    assert_eq!(stored["models"]["defaultModelId"], "default-chat");

    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain": "antigravity", "document": "config"}),
        )
        .await;
    assert_eq!(opened["ok"], true, "{opened}");
    let staged = server
        .ipc(
            &cookie,
            "editor",
            json!({"editor_token": opened["result"]["editor_token"], "text": "{\"models\":{\"defaultModelId\":\"draft\"}}"}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let reset = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": staged["result"]["revision"],
                "action": {"domain": "antigravity", "type": "antigravity.reset"}
            }),
        )
        .await;
    assert_eq!(reset["ok"], true, "{reset}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["antigravity"]["dirty"],
        false
    );

    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain": "clients", "document": "pi_settings"}),
        )
        .await;
    assert_eq!(opened["ok"], true, "{opened}");
    let staged = server
        .ipc(
            &cookie,
            "editor",
            json!({"editor_token": opened["result"]["editor_token"], "text": "{\"model\":\"draft\"}"}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let reset = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": staged["result"]["revision"],
                "action": {"domain": "clients", "type": "restore_defaults"}
            }),
        )
        .await;
    assert_eq!(reset["ok"], true, "{reset}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["clients"]["dirty"],
        false
    );
}

#[tokio::test]
async fn codex_snapshot_and_validation_report_safe_ordered_editor_errors() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let config = home.join("config.toml");
    let auth = home.join("auth.json");
    let cookie = server.login_cookie().await;
    fs::write(&config, "api_key = 'sk-test-never-echo'\nmodel = !\n").unwrap();
    fs::write(&auth, "{\"OPENAI_API_KEY\":\"sk-test-never-echo\",\n!").unwrap();
    let snap = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(!snap.to_string().contains("sk-test-never-echo"));
    assert_eq!(
        snap["result"]["snapshot"]["domains"]["codex"]["validation_errors"],
        json!([
            "config.toml is not valid TOML (line 2, column 9)",
            "auth.json is not valid JSON (line 2, column 1)"
        ])
    );
    let conflicted = r#"model = 'test-model'
sandbox_mode = 'workspace-write'
default_permissions = ':workspace'
[features]
goals = 3
fast_mode = 'on'
[model_providers.OpenAI]
wire_api = 'chat'
env_key = 'TEST_KEY'
experimental_bearer_token = 'sk-test-never-echo'
requires_openai_auth = true
auth = {}
[mcp_servers.test]
command = 'test'
url = 'http://127.0.0.1/test'
"#;
    fs::write(&config, conflicted).unwrap();
    fs::write(&auth, "[]").unwrap();
    let snap = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snap["result"]["snapshot"]["domains"]["codex"]["validation_errors"],
        json!(["auth.json must be a JSON object"])
    );
    fs::write(&auth, r#"{"OPENAI_API_KEY":"sk-test-never-echo"}"#).unwrap();
    let snap = server.ipc(&cookie, "snapshot", json!({})).await;
    let codex = &snap["result"]["snapshot"]["domains"]["codex"];
    assert!(!snap.to_string().contains("sk-test-never-echo"));
    assert_eq!(codex["structured"]["permissions"]["mode"], "mixed");
    assert_eq!(codex["structured"]["model"], "test-model");
    assert_eq!(
        codex["validation_errors"],
        json!([
            "Permissions conflict: this config contains both Legacy sandbox and Permission profile. Select one in Settings; Apply removes the other.",
            "features.fast_mode must be true or false",
            "features.goals must be true or false",
            "A custom provider uses a reserved built-in provider id",
            "A custom provider wire_api must be responses",
            "A custom provider command auth cannot be combined with env_key, bearer token, or requires_openai_auth",
            "A custom provider requires_openai_auth cannot be combined with env_key or bearer token",
            "A custom provider cannot define both env_key and a bearer token",
            "An MCP server cannot define both command and url"
        ])
    );
    let validated = server
        .ipc(&cookie, "validate", json!({"domain":"codex"}))
        .await;
    let issues: Vec<_> = codex["validation_errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| json!({"message":message,"code":"invalid","path":"","severity":"error"}))
        .collect();
    assert_eq!(
        validated["result"]["validate"],
        json!({"valid":false,"issues":issues}),
        "{validated}"
    );
    let staged = server
        .ipc(&cookie, "staged", json!({"domains":["codex"]}))
        .await;
    assert_eq!(
        staged["result"]["drafts"]["codex"]["validation"],
        validated["result"]["validate"]
    );
    let refused = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":snap["result"]["snapshot"]["revision"], "domains":["codex"]}),
        )
        .await;
    assert_eq!(refused["error"]["code"], "validation_failed", "{refused}");
    assert_eq!(fs::read_to_string(&config).unwrap(), conflicted);
    fs::write(&config, "model = 'test-model'\n").unwrap();
    fs::remove_file(&auth).unwrap();
    let snap = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snap["result"]["snapshot"]["domains"]["codex"]["validation_errors"],
        json!([])
    );
    let validated = server
        .ipc(&cookie, "validate", json!({"domain":"codex"}))
        .await;
    assert_eq!(
        validated["result"]["validate"],
        json!({"valid":true,"issues":[]})
    );
}

#[tokio::test]
async fn codex_snapshot_warns_when_local_key_is_missing() {
    let server = Server::start("model_list: []\n");
    let cookie = server.login_cookie().await;
    let snap = server.ipc(&cookie, "snapshot", json!({})).await;
    let codex = &snap["result"]["snapshot"]["domains"]["codex"];
    assert_eq!(
        codex["warnings"],
        json!([
            "LiteLLM master key is unavailable or malformed: the proxy would refuse a client that presented a placeholder key."
        ])
    );
    assert_eq!(codex["models"], json!([]));
    assert_eq!(codex["validation_errors"], json!([]));
}

#[tokio::test]
async fn codex_snapshot_key_fingerprint_tracks_key_and_auth_carrier() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let config_path = home.join("config.toml");
    let auth_path = home.join("auth.json");
    fs::write(
        &config_path,
        "model = 'default-chat'\nmodel_provider = 'custom'\n[model_providers.custom]\nbase_url = 'https://relay.example.test/v1'\nrequires_openai_auth = true\n",
    )
    .unwrap();
    fs::write(&auth_path, r#"{"OPENAI_API_KEY":"sk-synthetic-master"}"#).unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let form = snapshot["result"]["snapshot"]["domains"]["codex"]["direct_api"].clone();
    assert_eq!(form["key_configured"], true);
    let first = form["key_fingerprint"].as_str().unwrap().to_owned();
    assert!(!first.is_empty());
    assert!(!snapshot.to_string().contains("sk-synthetic-master"));

    fs::write(&auth_path, r#"{"OPENAI_API_KEY":"sk-synthetic-other"}"#).unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let second =
        snapshot["result"]["snapshot"]["domains"]["codex"]["direct_api"]["key_fingerprint"]
            .as_str()
            .unwrap()
            .to_owned();
    assert_ne!(second, first);

    fs::write(
        &config_path,
        "model = 'default-chat'\nmodel_provider = 'custom'\n[model_providers.custom]\nbase_url = 'https://relay.example.test/v1'\nexperimental_bearer_token = 'sk-synthetic-other'\n",
    )
    .unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let form = snapshot["result"]["snapshot"]["domains"]["codex"]["direct_api"].clone();
    assert_eq!(form["key_configured"], true);
    let bearer = form["key_fingerprint"].as_str().unwrap().to_owned();
    assert_ne!(bearer, second);

    fs::write(
        &config_path,
        "model = 'default-chat'\nmodel_provider = 'custom'\n[model_providers.custom]\nbase_url = 'https://relay.example.test/v1'\nenv_key = 'YOUNG_ROUTER_WEB_PASSWORD'\n",
    )
    .unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let form = snapshot["result"]["snapshot"]["domains"]["codex"]["direct_api"].clone();
    assert_eq!(form["key_configured"], true);
    let env_fp = form["key_fingerprint"].as_str().unwrap().to_owned();
    assert_ne!(env_fp, bearer);

    fs::write(
        &config_path,
        "model = 'default-chat'\nmodel_provider = 'custom'\n[model_providers.custom]\nbase_url = 'https://relay.example.test/v1'\nauth = 'codex auth'\n",
    )
    .unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let form = snapshot["result"]["snapshot"]["domains"]["codex"]["direct_api"].clone();
    assert_eq!(form["key_configured"], false);
    assert_eq!(form["key_fingerprint"], "");
}

#[tokio::test]
async fn claude_trimmed_disable_literals_and_null_unsets_apply() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let home = server.dir.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    let settings = home.join(".claude/settings.json");
    fs::write(&settings, "{\"model\":\"demo\",\"env\":{}}\n").unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"claude","type":"patch","payload":{
                "disableAutoMode":" disable ",
                "disableDeepLinkRegistration":" disable ",
                "autoUpdatesChannel":" latest ",
                "permissions":{"disableBypassPermissionsMode":" disable "}
            }}}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":staged["result"]["revision"],"domains":["claude"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(saved["disableAutoMode"], "disable");
    assert_eq!(saved["disableDeepLinkRegistration"], "disable");
    assert_eq!(saved["autoUpdatesChannel"], "latest");
    assert_eq!(
        saved["permissions"]["disableBypassPermissionsMode"],
        "disable"
    );

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"claude","type":"patch","payload":{
                "disableAutoMode":null,
                "permissions":{"disableBypassPermissionsMode":null}
            }}}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":staged["result"]["revision"],"domains":["claude"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert!(saved.get("disableAutoMode").is_none(), "{saved}");
    assert!(
        saved["permissions"]
            .get("disableBypassPermissionsMode")
            .is_none(),
        "{saved}"
    );

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    for payload in [
        json!({"disableAutoMode":" enabled "}),
        json!({"permissions":{"disableBypassPermissionsMode":" enabled "}}),
        json!({"autoUpdatesChannel":" latest2 "}),
    ] {
        let rejected = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision":revision,"action":{"domain":"claude","type":"patch","payload":payload}}),
            )
            .await;
        assert_eq!(rejected["ok"], false, "{payload}: {rejected}");
        assert_eq!(
            rejected["error"]["code"], "invalid_action",
            "{payload}: {rejected}"
        );
    }
}

fn codex_catalog_config(models: &[&str]) -> String {
    let rows = models
        .iter()
        .enumerate()
        .map(|(index, name)| {
            format!(
                "  - model_name: {name}\n    litellm_params: {{model: openai/{name}, api_key: local, api_base: 'http://127.0.0.1:9/v1'}}\n    model_info: {{id: a1b2c3d{index}, provider: local}}\n"
            )
        })
        .collect::<String>();
    format!(
        "general_settings: {{master_key: client}}\nproviders:\n  local:\n    enabled: true\n    api_base: 'http://127.0.0.1:9/v1'\n    api_keys:\n      - {{name: default, value: local}}\nmodel_list:\n{rows}"
    )
}

fn managed_catalog_home(models: &[&str], catalog: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), codex_catalog_config(models)).unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let path = codex.join("model-catalog.json");
    fs::write(
        codex.join("config.toml"),
        format!("model_catalog_json = {:?}\n", path.to_string_lossy()),
    )
    .unwrap();
    let rows: Vec<Value> = catalog.iter().map(|slug| json!({"slug": slug})).collect();
    fs::write(&path, json!({"models": rows}).to_string()).unwrap();
    dir
}

fn catalog_slugs(path: &std::path::Path) -> Vec<String> {
    let value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    value["models"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row["slug"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

async fn wait_for_listing_names(server: &Server, expected: &[&str]) {
    let mut last: Vec<String> = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            let listing = server.catalog().await;
            let mut names: Vec<&str> = listing["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| row["id"].as_str())
                .collect();
            names.sort();
            last = names.iter().map(|name| (*name).to_owned()).collect();
            let mut wanted = expected.to_vec();
            wanted.sort();
            if names == wanted {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("listing never reached {expected:?}; last={last:?}"));
}

#[tokio::test]
async fn codex_managed_catalog_requires_two_consecutive_stable_observations() {
    let dir = managed_catalog_home(&["before"], &["before"]);
    let catalog = dir.path().join(".codex/model-catalog.json");
    let server = Server::launch(dir);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(catalog_slugs(&catalog), ["before"]);

    fs::write(
        server.dir.path().join("router.yaml"),
        codex_catalog_config(&["before", "added"]),
    )
    .unwrap();
    wait_for_listing_names(&server, &["before", "added"]).await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(
        catalog_slugs(&catalog),
        ["before"],
        "a single observation must not rewrite the managed catalog"
    );

    let raw = fs::read_to_string(server.dir.path().join("router.yaml")).unwrap();
    fs::write(server.dir.path().join("router.yaml"), format!("{raw}\n")).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            if catalog_slugs(&catalog) == ["before", "added"] {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("two consecutive stable observations should repair the catalog");
}

#[tokio::test]
async fn codex_managed_catalog_ignores_order_churn_and_nine_ten_jitter() {
    let stable = ["m0", "m1", "m2", "m3", "m4", "m5", "m6", "m7", "m8", "m9"];
    let nine_a = ["m0", "m1", "m2", "m3", "m4", "m5", "m6", "m7", "m8"];
    let nine_b = ["m8", "m7", "m6", "m5", "m4", "m3", "m2", "m1", "m0"];
    let dir = managed_catalog_home(&stable, &stable);
    let catalog = dir.path().join(".codex/model-catalog.json");
    let server = Server::launch(dir);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(catalog_slugs(&catalog).len(), 10);

    for names in [&nine_a[..], &stable[..], &nine_a[..], &stable[..]] {
        fs::write(
            server.dir.path().join("router.yaml"),
            codex_catalog_config(names),
        )
        .unwrap();
        wait_for_listing_names(&server, names).await;
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert_eq!(
            catalog_slugs(&catalog).len(),
            10,
            "9/10 jitter must not rewrite the catalog: {names:?}"
        );
    }

    // Two consecutive observations of the same ID set complete the repair even
    // when the endpoint lists them in a different order.
    fs::write(
        server.dir.path().join("router.yaml"),
        codex_catalog_config(&nine_a),
    )
    .unwrap();
    wait_for_listing_names(&server, &nine_a).await;
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(catalog_slugs(&catalog).len(), 10);
    fs::write(
        server.dir.path().join("router.yaml"),
        codex_catalog_config(&nine_b),
    )
    .unwrap();
    wait_for_listing_names(&server, &nine_b).await;
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            if catalog_slugs(&catalog).len() == 9 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a second identical ID set in another order should repair the catalog");
}

#[tokio::test]
async fn codex_managed_catalog_dangling_retired_pointer_is_dropped_when_target_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        "general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n",
    )
    .unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let current = codex.join("model-catalog.json");
    let legacy = codex.join("young-router-model-catalog.json");
    fs::write(&current, r#"{"models":[{"slug":"kept"}]}"#).unwrap();
    fs::write(
        codex.join("config.toml"),
        format!("model_catalog_json = {:?}\n", legacy.to_string_lossy()),
    )
    .unwrap();
    let server = Server::launch(dir);
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            let config = fs::read_to_string(codex.join("config.toml")).unwrap();
            if !config.contains("model_catalog_json") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect(
        "a dangling retired managed pointer should be dropped even when the current file is usable",
    );
    assert!(!legacy.exists());
    assert!(
        current.exists(),
        "the current managed catalog should be preserved while the dangling retired pointer is dropped"
    );
    drop(server);
}
