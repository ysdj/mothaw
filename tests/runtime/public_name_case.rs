use super::*;

#[tokio::test]
async fn public_model_description_updates_all_matching_routes_and_listing_once_applied() {
    let server = Server::start(
        r#"general_settings: {master_key: client}
providers:
  demo: {api_base: 'http://127.0.0.1:9/v1'}
  other: {api_base: 'http://127.0.0.1:8/v1'}
model_list:
  - {model_name: Alpha, litellm_params: {model: openai/first}, model_info: {provider: demo, id: a1b2c3d4, x-young-router-note: First, remark: private-one}}
  - {model_name: Alpha, litellm_params: {model: openai/second}, model_info: {provider: other, id: a1b2c3d5, description: Second}}
  - {model_name: Alpha, litellm_params: {model: openai/third}, model_info: {provider: other, id: a1b2c3d6, x-young-router-model-enabled: false, description: Disabled}}
  - {model_name: alpha, litellm_params: {model: openai/fourth}, model_info: {provider: demo, id: a1b2c3d7, description: Separate}}
"#,
    );
    let cookie = server.login_cookie().await;
    let patch = |revision, description: Value| json!({"revision":revision,"action":{"domain":"providers_models","type":"public.model_patch","payload":{"public_model":"Alpha","changes":{"description":description}}}});
    let description = |listing: Value, name: &str| {
        listing["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == name)
            .unwrap()["description"]
            .clone()
    };
    assert_eq!(
        description(server.catalog().await, "Alpha"),
        "First\nSecond"
    );
    let listing = server.catalog().await;
    assert!(!listing.to_string().contains("private-one"));
    assert!(
        listing["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row.get("remark").is_none())
    );
    let mut private_patch = patch(0, json!("invalid"));
    private_patch["action"]["payload"]["changes"] = json!({"remark":"must not propagate"});
    assert_eq!(
        server.ipc(&cookie, "dispatch", private_patch).await["ok"],
        false
    );
    for invalid in [Value::Null, json!(123), json!("x".repeat(2001))] {
        let reply = server.ipc(&cookie, "dispatch", patch(0, invalid)).await;
        assert_eq!(reply["ok"], false, "{reply}");
    }
    let saved = server
        .ipc(
            &cookie,
            "dispatch",
            patch(0, json!("Shared\nPublic description")),
        )
        .await;
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(
        description(server.catalog().await, "Alpha"),
        "First\nSecond"
    );
    let revision = saved["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(
        description(server.catalog().await, "Alpha"),
        "Shared\nPublic description"
    );
    assert_eq!(description(server.catalog().await, "alpha"), "Separate");
    let read = || {
        serde_yaml::from_slice::<Value>(&fs::read(server.dir.path().join("router.yaml")).unwrap())
            .unwrap()
    };
    for row in read()["model_list"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["model_name"] == "Alpha")
    {
        assert_eq!(
            row["model_info"]["description"],
            "Shared\nPublic description"
        );
    }
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let route =
        &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"][0];
    assert_eq!(route["remark"], "private-one");
    assert_eq!(route["description"], "Shared\nPublic description");
    assert!(route.get("note").is_none());
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let cleared = server
        .ipc(&cookie, "dispatch", patch(revision, json!("  \n")))
        .await;
    assert_eq!(cleared["ok"], true, "{cleared}");
    let revision = cleared["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert!(description(server.catalog().await, "Alpha").is_null());
    assert_eq!(description(server.catalog().await, "alpha"), "Separate");
    for row in read()["model_list"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["model_name"] == "Alpha")
    {
        assert!(row["model_info"].get("description").is_none());
    }
}

#[tokio::test]
async fn imported_catalog_models_keep_or_fold_case_by_explicit_choice() {
    let raw = "general_settings: {master_key: client}\nproviders:\n  demo:\n    api_base: http://127.0.0.1:9/v1\n    api_keys:\n      - {name: default, value: local}\nmodel_list: []\n";
    let server = Server::start(raw);
    let cookie = server.login_cookie().await;
    let first = server.ipc(&cookie, "dispatch", json!({"revision":0,"action":{"domain":"providers_models","type":"model.add_many","payload":{"provider_id":"demo","models":[{"name":"MiniMax-M4-Flash","upstream_model":"MiniMax-M4-Flash","imported":true,"imported_name_case":"original"}]}}})).await;
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(
        first["result"]["action_summary"]["operation"], "model_add_many",
        "{first}"
    );
    assert_eq!(
        first["result"]["action_summary"]["added_rows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let revision = first["result"]["revision"].as_u64().unwrap_or(1);
    let second = server.ipc(&cookie, "dispatch", json!({"revision":revision,"action":{"domain":"providers_models","type":"model.add_many","payload":{"provider_id":"demo","models":[{"name":"MiniMax-M5-Flash","upstream_model":"MiniMax-M5-Flash","imported":true,"imported_name_case":"lower"}]}}})).await;
    assert_eq!(second["ok"], true, "{second}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["action_summaries"]["providers_models"]["operation_summary"]
            ["operation"],
        "model_add_many"
    );
    let models =
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"]
            .as_array()
            .unwrap();
    assert!(models.iter().any(|m| m["model_name"] == "MiniMax-M4-Flash"));
    assert!(models.iter().any(|m| m["model_name"] == "minimax-m5-flash"));
    assert!(!snapshot.to_string().contains("imported_name_case"));
}

#[tokio::test]
async fn route_editor_displays_only_owned_transport_prefixes_and_preserves_wire() {
    let raw = "general_settings: {master_key: client}\nproviders:\n  demo: {api_base: 'http://127.0.0.1:9/v1'}\nmodel_list:\n  - model_name: First\n    litellm_params: {model: 'anthropic/vendor/model'}\n    model_info: {provider: demo, id: a1b2c3d4}\n  - model_name: Second\n    litellm_params: {model: 'openrouter/free'}\n    model_info: {provider: demo, id: a1b2c3d5}\n";
    let server = Server::start(raw);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let models =
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"]
            .as_array()
            .unwrap();
    assert_eq!(models[0]["upstream_model"], "vendor/model");
    assert_eq!(models[1]["upstream_model"], "openrouter/free");
    let edit = server.ipc(&cookie, "dispatch", json!({"revision":0,"action":{"domain":"providers_models","type":"model.patch","payload":{"provider_id":"demo","model_id":"a1b2c3d4","patch":{"upstream_model":"vendor/model","description":"edited"}}}})).await;
    assert_eq!(edit["ok"], true, "{edit}");
    let revision = edit["result"]["revision"].as_u64().unwrap();
    let apply = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision}),
        )
        .await;
    assert_eq!(apply["ok"], true, "{apply}");
    let doc: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        doc["model_list"][0]["litellm_params"]["model"].as_str(),
        Some("openai/vendor/model")
    );
}

#[tokio::test]
async fn public_model_merge_keeps_deployments_and_joins_ordered_hops() {
    let server = Server::start(
        r#"general_settings: {master_key: client}
providers:
  demo: {api_base: 'http://127.0.0.1:9/v1'}
litellm_settings: {public_model_groups: [Old, Backup, Live, backup]}
router_settings:
  fallbacks: [{Old: [Backup]}, {Live: [Backup, backup]}, {'*': [Old, Live]}]
  context_window_fallbacks: [{Old: backup, Live: [Backup]}]
  content_policy_fallbacks: [{Backup: [Old]}]
  model_group_alias: {alt: {model: Old, hidden: false}, direct: Old}
model_list:
  - {model_name: Old, litellm_params: {model: openai/first}, model_info: {provider: demo, id: a1b2c3d4}}
  - {model_name: Live, litellm_params: {model: openai/second}, model_info: {provider: demo, id: a1b2c3d5}}
  - {model_name: Backup, litellm_params: {model: openai/third}, model_info: {provider: demo, id: a1b2c3d6}}
  - {model_name: backup, litellm_params: {model: openai/fourth}, model_info: {provider: demo, id: a1b2c3d7}}
"#,
    );
    let cookie = server.login_cookie().await;
    let patch = |revision: u64, name: &str, changes: Value| json!({"revision":revision,"action":{"domain":"providers_models","type":"public.model_patch","payload":{"public_model":name,"changes":changes}}});
    let draft = server
        .ipc(&cookie, "dispatch", patch(0, "Old", json!({"name":"Live"})))
        .await;
    assert_eq!(draft["ok"], true, "{draft}");
    assert_eq!(server.catalog().await["data"].as_array().unwrap().len(), 4);
    for bad in [
        json!({"unknown":true}),
        json!({"max_input_tokens":true}),
        json!({"max_input_tokens":"-1"}),
    ] {
        assert_eq!(
            server.ipc(&cookie, "dispatch", patch(1, "Live", bad)).await["ok"],
            false
        );
    }
    let limit = server
        .ipc(
            &cookie,
            "dispatch",
            patch(1, "Live", json!({"max_input_tokens":"372000"})),
        )
        .await;
    assert_eq!(limit["ok"], true, "{limit}");
    let apply = |revision| json!({"revision":revision,"domain":"providers_models"});
    let applied = server.ipc(&cookie, "apply", apply(2)).await;
    assert_eq!(applied["ok"], true, "{applied}");
    let read = || {
        serde_yaml::from_slice::<Value>(&fs::read(server.dir.path().join("router.yaml")).unwrap())
            .unwrap()
    };
    let doc = read();
    assert_eq!(
        doc["litellm_settings"]["public_model_groups"],
        json!(["Backup", "Live", "backup"])
    );
    let router = &doc["router_settings"];
    assert_eq!(
        router["fallbacks"],
        json!([{"Live":["Backup","backup"]},{"*":["Live"]}])
    );
    assert_eq!(
        router["context_window_fallbacks"],
        json!([{"Live":["backup","Backup"]}])
    );
    assert_eq!(
        router["content_policy_fallbacks"],
        json!([{"Backup":["Live"]}])
    );
    assert_eq!(
        router["model_group_alias"],
        json!({"alt":{"model":"Live","hidden":false},"direct":"Live"})
    );
    for (index, id) in ["a1b2c3d4", "a1b2c3d5"].iter().enumerate() {
        let row = &doc["model_list"][index];
        assert_eq!(row["model_name"], "Live");
        assert_eq!(row["model_info"]["id"], *id);
        assert_eq!(row["model_info"]["max_input_tokens"], 372000);
    }
    assert_eq!(server.catalog().await["data"].as_array().unwrap().len(), 3);
    let clear = server
        .ipc(
            &cookie,
            "dispatch",
            patch(
                3,
                "Live",
                json!({"model_name":"LIVE","max_input_tokens":""}),
            ),
        )
        .await;
    assert_eq!(clear["ok"], true, "{clear}");
    assert_eq!(server.ipc(&cookie, "apply", apply(4)).await["ok"], true);
    for row in &read()["model_list"].as_array().unwrap()[..2] {
        assert_eq!(row["model_name"], "LIVE");
        assert!(row["model_info"].get("max_input_tokens").is_none());
    }
    let zero = server
        .ipc(
            &cookie,
            "dispatch",
            patch(5, "LIVE", json!({"max_input_tokens": 372000})),
        )
        .await;
    assert_eq!(zero["ok"], true, "{zero}");
    let clear_zero = server
        .ipc(
            &cookie,
            "dispatch",
            patch(6, "LIVE", json!({"max_input_tokens": 0})),
        )
        .await;
    assert_eq!(clear_zero["ok"], true, "{clear_zero}");
    assert_eq!(server.ipc(&cookie, "apply", apply(7)).await["ok"], true);
    assert!(
        read()["model_list"][0]["model_info"]
            .get("max_input_tokens")
            .is_none()
    );
}
