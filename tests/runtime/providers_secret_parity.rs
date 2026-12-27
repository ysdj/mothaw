use super::*;

#[tokio::test]
async fn ordinary_dispatch_rejects_plaintext_secrets_across_settings_domains() {
    let server =
        Server::start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
    let cookie = server.login_cookie().await;
    let cases = [
        (
            json!({"domain":"providers_models","type":" provider/clear-key ","payload":{"provider_id":"demo"}}),
            "Use the native secure input for this secret field",
        ),
        (
            json!({"domain":"providers_models","type":"set-raw","payload":{"config":"providers: {}\n"}}),
            "Use the native secure input for this secret field",
        ),
        (
            json!({"domain":"providers_models","type":"provider.patch","payload":{"provider_id":"demo","changes":{"apiKey":"plaintext-provider-key"}}}),
            "Use the native secure input for this secret field",
        ),
        (
            json!({"domain":"codex","type":"set.raw","payload":{"document":"config","text":"model = 'x'\n"}}),
            "Use the versioned code editor for this document",
        ),
        (
            json!({"domain":"codex","type":"patch","payload":{"settings":{"auth-text":"plaintext-codex-auth"}}}),
            "Use the native secure input for this secret field",
        ),
        (
            json!({"domain":"claude","type":"set/raw","payload":{"raw_json":"{}"}}),
            "Use the versioned code editor for this document",
        ),
        (
            json!({"domain":"claude","type":"patch","payload":{"settings":{"autoMemoryDirectory":"~/private"}}}),
            "Use the native secure input for this secret field",
        ),
        (
            json!({"domain":"webdav","type":"clear-password","payload":{}}),
            "Use the native secure input for this secret field",
        ),
        (
            json!({"domain":"webdav","type":"patch","payload":{"settings":{"password":"plaintext-webdav"}}}),
            "Use the native secure input for this secret field",
        ),
        (
            json!({"domain":"runtime","type":"set-raw","payload":{"raw_text":"LITELLM_PORT=4100\n"}}),
            "Use the native secure input for this secret field",
        ),
        (
            json!({"domain":"runtime","type":"patch","payload":{"values":{"YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON":"{}"}}}),
            "Use the native secure input for this secret field",
        ),
    ];
    for (action, expected_message) in cases {
        let rejected = server
            .ipc(&cookie, "dispatch", json!({"revision":0,"action":action}))
            .await;
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(
            rejected["error"]["code"], "secret_requires_native",
            "{rejected}"
        );
        assert_eq!(rejected["error"]["message"], expected_message, "{rejected}");
    }
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["revision"], 0);
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
        false
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["runtime"]["dirty"],
        false
    );
}

#[tokio::test]
async fn provider_moves_relay_bindings_and_discard_work_through_core_dispatch() {
    let config = r#"general_settings: {master_key: client}
providers:
  source:
    api_base: https://source.example/v1
    api_keys: [{name: Default, value: sk-source}]
    x-young-router-relay-keys:
      version: 1
      slots:
        - {id: source-default, api_key_name: Default, source: {kind: independent}}
  destination:
    api_base: https://destination.example/v1
    api_keys:
      - {name: Default, value: sk-destination}
      - {name: Relay, value: sk-relay}
    x-young-router-relay-keys:
      version: 1
      slots:
        - {id: destination-default, api_key_name: Default, source: {kind: independent}}
        - {id: destination-relay, api_key_name: Relay, source: {kind: relay, station_id: station-a, account_id: account-a, resource_id: resource-a}}
model_list:
  - model_name: movable
    litellm_params: {model: openai/movable, api_key: sk-source}
    model_info:
      id: aaaaaaaa
      provider: source
      api_key_name: Default
      x-young-router-provider-key-id: source-default
      supports_codex_persistent_mode: true
"#;
    let server = Server::start(config);
    let cookie = server.login_cookie().await;
    let moved = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{
                "domain":"providers_models",
                "type":"model.move_provider",
                "payload":{"provider_id":"source","model_id":"aaaaaaaa","destination_provider_id":"destination"}
            }}),
        )
        .await;
    assert_eq!(moved["ok"], true, "{moved}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let providers = snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap();
    let destination = providers
        .iter()
        .find(|provider| provider["id"] == "destination")
        .unwrap();
    let route = &destination["models"][0];
    assert_eq!(route["provider"], "destination");
    assert_eq!(route["api_key_name"], "Default");
    assert_eq!(route["provider_key_id"], "destination-default");
    assert_eq!(route["api_base"], "");
    assert_eq!(route["catalog_mode"], "independent");
    assert_eq!(route["order_mode"], "manual");

    let linked = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":1,"action":{
                "domain":"providers_models",
                "type":"model.rebind-relay-key",
                "payload":{"provider_id":"destination","model_id":"aaaaaaaa","provider_key_id":"destination-relay"}
            }}),
        )
        .await;
    assert_eq!(linked["ok"], true, "{linked}");
    let linked = server.ipc(&cookie, "snapshot", json!({})).await;
    let route = &linked["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "destination")
        .unwrap()["models"][0];
    assert_eq!(route["provider_key_id"], "destination-relay");
    assert_eq!(route["catalog_mode"], "relay_linked");
    assert_eq!(route["source_model_id"], "movable");

    let detached = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":2,"action":{
                "domain":"providers_models",
                "type":"model.detach_relay_key",
                "payload":{"provider_id":"destination","model_id":"aaaaaaaa","api_key_name":"Detached"}
            }}),
        )
        .await;
    assert_eq!(detached["ok"], true, "{detached}");
    let detached = server.ipc(&cookie, "snapshot", json!({})).await;
    let destination = detached["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "destination")
        .unwrap()
        .clone();
    let route = &destination["models"][0];
    assert_eq!(route["api_key_name"], "Detached");
    assert_eq!(route["catalog_mode"], "independent");
    assert_eq!(route["source_model_id"], "");
    assert_eq!(route["order_mode"], "manual");
    assert_eq!(route["api_key_configured"], true);

    let added = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":3,"action":{
                "domain":"providers_models",
                "type":"model/add",
                "payload":{"provider_id":"destination","model":{"name":"temporary","upstream_model":"temporary"}}
            }}),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
    let staged = server.ipc(&cookie, "snapshot", json!({})).await;
    let destination = staged["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "destination")
        .unwrap()
        .clone();
    let temporary_id = destination["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["name"] == "temporary")
        .unwrap()["editor_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let discarded = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":4,"action":{
                "domain":"providers_models",
                "type":"model_discard_added",
                "payload":{"provider_id":"destination","model_ids":[temporary_id]}
            }}),
        )
        .await;
    assert_eq!(discarded["ok"], true, "{discarded}");
    let discarded = server.ipc(&cookie, "snapshot", json!({})).await;
    let destination = discarded["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "destination")
        .unwrap()
        .clone();
    assert_eq!(destination["models"].as_array().unwrap().len(), 1);

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":5}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(saved["model_list"].as_array().unwrap().len(), 1);
    assert_eq!(
        saved["model_list"][0]["model_info"]["provider"],
        "destination"
    );
    assert_eq!(
        saved["model_list"][0]["model_info"]["api_key_name"],
        "Detached"
    );
    assert_eq!(
        saved["model_list"][0]["litellm_params"]["api_key"],
        "sk-relay"
    );
}

#[tokio::test]
async fn raw_provider_replace_stages_and_applies_the_replacement_document() {
    let server =
        Server::start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
    let cookie = server.login_cookie().await;
    let replacement = "general_settings: {master_key: client}\nproviders:\n  staged:\n    api_base: https://staged.example/v1\n    api_keys: []\nmodel_list: []\n";
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{
                "domain":"providers_models",
                "type":" REPLACE ",
                "payload":{"config":replacement}
            }}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["id"],
        "staged"
    );
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":1}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        saved["providers"]["staged"]["api_base"],
        "https://staged.example/v1"
    );
}

#[tokio::test]
async fn legacy_relay_import_dispatch_stages_reuses_and_materializes_through_apply() {
    let server = Server::start(
        "general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\nlitellm_settings: {public_model_groups: []}\n",
    );
    let cookie = server.login_cookie().await;
    let relay_dir = server.dir.path().join(".litellm-runtime");
    fs::create_dir_all(&relay_dir).unwrap();
    fs::write(
        relay_dir.join("relay-accounts.json"),
        json!({
            "version":3,
            "stations":[{"id":"station-a","type":"newapi","origin":"https://relay.example.test"}],
            "accounts":[{
                "id":"account-a",
                "station_id":"station-a",
                "type":"newapi",
                "label":"Alpha",
                "login_status":"signed_in",
                "session":{"cookie":"synthetic=session"},
                "resources":[{"id":"resource-a","name":"Relay Key","enabled":true,"models":["Vendor/Chat"]}],
                "resource_keys":{"resource-a":"sk-materialized-secret"}
            }]
        })
        .to_string(),
    )
    .unwrap();
    let source = json!({
        "station_id":"station-a",
        "account_id":"account-a",
        "resource_id":"resource-a",
        "provider_name":"relay-station-a",
        "api_base":"https://relay.example.test/v1",
        "api_key_name":"Relay Key",
        "source_models":["Vendor/Chat", {"id":"Vendor/Chat"}],
        "order_mode":"relay_multiplier",
        "manual_order":7,
        "multiplier":1.25
    });
    let invalid = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"relay_import",
                    "payload":{"import_mode":"copy","sources":[source]}
                }
            }),
        )
        .await;
    assert_eq!(invalid["ok"], false, "{invalid}");
    assert_eq!(invalid["error"]["message"], "Relay import mode is invalid");
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.relay_import",
                    "payload":{"import_mode":"linked","sources":[source]}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(staged["result"], json!({"revision":1}), "{staged}");

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let domain = &snapshot["result"]["snapshot"]["domains"]["providers_models"];
    assert_eq!(
        snapshot["result"]["snapshot"]["action_summaries"]["providers_models"]["operation_summary"],
        json!({
            "operation":"relay_import",
            "import_mode":"linked",
            "resource_count":1,
            "provider_key_count":1,
            "model_count":1,
            "updated_model_count":0
        })
    );
    let provider = domain["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "relay-station-a")
        .unwrap();
    assert_eq!(provider["api_base"], "https://relay.example.test/v1");
    assert_eq!(provider["key_states"][0]["name"], "Relay Key");
    assert_eq!(
        provider["key_states"][0]["source"],
        json!({"kind":"relay","station_id":"station-a","account_id":"account-a","resource_id":"resource-a"})
    );
    let key_id = provider["key_states"][0]["id"].as_str().unwrap();
    assert!(key_id.starts_with("provider-slot-"));
    let model = &provider["models"][0];
    assert_eq!(model["model_name"], "vendor/chat");
    assert_eq!(model["upstream_model"], "Vendor/Chat");
    assert_eq!(model["litellm_model"], "openai/Vendor/Chat");
    assert_eq!(model["catalog_mode"], "relay_linked");
    assert_eq!(model["provider_key_id"], key_id);
    assert_eq!(model["order_mode"], "relay_multiplier");
    assert_eq!(model["manual_order"], 7);
    assert_eq!(model["effective_order"], 1.25);
    assert_eq!(model["upstream_url_surface"], "openai/responses");
    assert!(!snapshot.to_string().contains("sk-materialized-secret"));
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();

    let repeated = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"relay_import",
                    "payload":{"sources":[source]}
                }
            }),
        )
        .await;
    assert_eq!(repeated["ok"], true, "{repeated}");
    assert_eq!(
        repeated["result"],
        json!({"revision":revision + 1}),
        "{repeated}"
    );
    let repeated_snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        repeated_snapshot["result"]["snapshot"]["action_summaries"]["providers_models"]["operation_summary"],
        json!({
            "operation":"relay_import",
            "import_mode":"linked",
            "resource_count":1,
            "provider_key_count":0,
            "model_count":0,
            "updated_model_count":1
        })
    );

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "domain":"providers_models",
                "revision":repeated_snapshot["result"]["snapshot"]["revision"]
            }),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    let saved: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    let provider = &saved["providers"]["relay-station-a"];
    assert_eq!(
        provider["x-young-router-relay-keys"]["slots"][0]["source"],
        json!({"kind":"relay","station_id":"station-a","account_id":"account-a","resource_id":"resource-a"})
    );
    assert_eq!(provider["api_keys"][0]["value"], "sk-materialized-secret");
    let saved_model = &saved["model_list"][0];
    assert_eq!(saved_model["model_name"], "vendor/chat");
    assert_eq!(saved_model["litellm_params"]["model"], "openai/Vendor/Chat");
    assert_eq!(
        saved_model["model_info"]["x-young-router-provider-key-id"],
        key_id
    );
    assert_eq!(
        saved_model["model_info"]["x-young-router-order-mode"],
        "relay_multiplier"
    );
    assert_eq!(saved_model["model_info"]["effective_order"], 1.25);
    assert_eq!(
        saved["litellm_settings"]["public_model_groups"],
        json!(["vendor/chat"])
    );
    let committed = server.ipc(&cookie, "snapshot", json!({})).await;
    let committed_provider =
        committed["result"]["snapshot"]["domains"]["providers_models"]["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["id"] == "relay-station-a")
            .unwrap();
    assert_eq!(committed_provider["key_states"][0]["configured"], true);
    assert_eq!(
        committed_provider["models"][0]["binding_health"]["status"],
        "linked"
    );
    assert!(!committed.to_string().contains("sk-materialized-secret"));
}
