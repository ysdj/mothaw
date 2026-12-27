use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

const KEY: &str = "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS";

async fn file(server: &Server, cookie: &str, route: &str, payload: Value) -> Value {
    server
        .http
        .post(format!("{}/ipc/host/file-{route}", server.base))
        .header("cookie", cookie)
        .json(&payload)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn export(server: &Server, cookie: &str, sections: Value) -> Value {
    let token = file(
        server,
        cookie,
        "download",
        json!({"purpose":"export","name":"test.json"}),
    )
    .await;
    let response = server
        .ipc(
            cookie,
            "export",
            json!({"destination_token":token["token"],"sections":sections}),
        )
        .await;
    assert_eq!(response["ok"], true, "{response}");
    let download = file(server, cookie, "download", json!({"token":token["token"]})).await;
    serde_json::from_slice(&STANDARD.decode(download["data"].as_str().unwrap()).unwrap()).unwrap()
}

async fn preview(server: &Server, cookie: &str, revision: u64, pkg: &Value) -> Value {
    let data = serde_json::to_vec(pkg).unwrap();
    let token=file(server,cookie,"upload",json!({"purpose":"import","name":"settings.json","size":data.len(),"data":STANDARD.encode(data)})).await;
    server
        .ipc(
            cookie,
            "import_preview",
            json!({"source_token":token["token"],"revision":revision}),
        )
        .await
}

async fn upload(server: &Server, cookie: &str, name: &str, data: &[u8]) -> String {
    let response = server
        .http
        .post(format!("{}/ipc/host/file-upload", server.base))
        .header("cookie", cookie)
        .json(&json!({
            "purpose":"import",
            "name":name,
            "size":data.len(),
            "data":STANDARD.encode(data),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn register_path(
    server: &Server,
    cookie: &str,
    purpose: &str,
    path: &std::path::Path,
) -> Value {
    server
        .http
        .post(format!("{}/ipc/host/file-capability", server.base))
        .header("cookie", cookie)
        .json(&json!({"purpose":purpose,"path":path}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn runtime_exports_and_selective_import_respect_domain_boundaries() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let saved =
        server.ipc(&cookie, "snapshot", json!({})).await["result"]["snapshot"]["domains"]["runtime"]
            ["values"][KEY]
            .clone();
    let stage=server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"runtime","type":"patch","payload":{"values":{(KEY):"18.5"}}}})).await;
    assert_eq!(stage["ok"], true, "{stage}");
    let single = export(&server, &cookie, json!(["runtime"])).await;
    assert_eq!(single["format"], "young-router-domain-settings");
    assert_eq!(single["settings"]["values"][KEY], "18.5");
    let plan = preview(&server, &cookie, 1, &single).await;
    assert_eq!(
        plan["result"]["preview"],
        json!({"runtime":{"available":true,"will_replace_draft":true}})
    );
    let mut combined = export(&server, &cookie, json!(["providers_models", "runtime"])).await;
    assert_eq!(
        combined["sections"]["runtime_settings"]["values"][KEY],
        saved
    );
    combined["sections"]["runtime_settings"]["values"][KEY] = "-1".into();
    let invalid = preview(&server, &cookie, 1, &combined).await;
    assert_eq!(invalid["error"]["code"], "invalid_package");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["runtime"]["values"][KEY],
        "18.5"
    );
    combined["sections"]["runtime_settings"]["values"][KEY] = "19.5".into();
    combined["sections"]["providers_models"]["document"]["config"] =
        "model_list: []\ngeneral_settings: {master_key: example}".into();
    let plan = preview(&server, &cookie, 1, &combined).await;
    let import=server.ipc(&cookie,"import",json!({"revision":1,"sections":["runtime"],"import_plan_token":plan["result"]["import_plan_token"]})).await;
    assert_eq!(import["result"]["revision"], 2, "{import}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let state = &snapshot["result"]["snapshot"];
    assert_eq!(state["domains"]["runtime"]["values"][KEY], "19.5");
    assert_eq!(state["drafts"]["providers_models"]["dirty"], false);
    let path = server.dir.path().join("runtime-settings.env");
    assert!(!path.exists());
    let applied = server
        .ipc(&cookie, "apply", json!({"revision":2,"domain":"runtime"}))
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert!(
        fs::read_to_string(path)
            .unwrap()
            .contains(&format!("{KEY}=19.5"))
    );
}

// Oracle: CoreStore.prepare_import uses _check_revision, so a projection-only
// service advance between preview and dispatch must not stale the preview.
#[tokio::test]
async fn import_preview_accepts_revision_after_projection_only_advance() {
    let server = Server::start("providers: {}\nmodel_list: []\n");
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let stopped = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"type":"service.stop"}}),
        )
        .await;
    assert_eq!(stopped["ok"], true, "{stopped}");
    let package = json!({
        "format":"young-router-domain-settings",
        "version":1,
        "domain":"runtime",
        "settings":{"values":{(KEY):"9"}}
    });
    let plan = preview(&server, &cookie, revision, &package).await;
    assert_eq!(plan["ok"], true, "{plan}");
    assert_eq!(plan["result"]["detected_sections"], json!(["runtime"]));
}

#[tokio::test]
async fn mixed_import_stages_all_selected_changes_in_one_revision() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let pkg = json!({"version":1,"format":"young-router-core-package","sections":{
        "runtime":{"domain":"runtime","values":{(KEY):"7"}},"language":{"domain":"language","choice":"zh-Hans"}
    }});
    let plan = preview(&server, &cookie, 0, &pkg).await;
    let result=server.ipc(&cookie,"import",json!({"revision":0,"sections":["runtime","language"],"import_plan_token":plan["result"]["import_plan_token"]})).await;
    assert_eq!(result["result"]["revision"], 1, "{result}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let state = &snapshot["result"]["snapshot"];
    assert_eq!(state["language"], "zh-Hans");
    assert_eq!(state["domains"]["language"]["choice"], "zh-Hans");
    assert_eq!(state["domains"]["runtime"]["values"][KEY], "7");
    assert!(!server.dir.path().join("language.json").exists());
}

#[tokio::test]
async fn import_plan_stays_available_after_refusals_and_is_consumed_once() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let owner = server.login_cookie().await;
    let other = server.login_cookie().await;
    let pkg = json!({"version":1,"format":"young-router-core-package","sections":{
        "runtime":{"domain":"runtime","values":{(KEY):"7"}},
        "language":{"domain":"language","choice":"zh-Hans"}
    }});
    let plan = preview(&server, &owner, 0, &pkg).await;
    assert_eq!(plan["ok"], true, "{plan}");
    let token = plan["result"]["import_plan_token"].clone();
    assert_eq!(
        plan["result"]["detected_sections"],
        json!(["runtime", "language"]),
        "{plan}"
    );

    let crossed = server
        .ipc(
            &other,
            "import",
            json!({
                "revision":0,
                "sections":["language"],
                "import_plan_token":token
            }),
        )
        .await;
    assert_eq!(crossed["error"]["code"], "invalid_import_plan", "{crossed}");

    let outside = server
        .ipc(
            &owner,
            "import",
            json!({
                "revision":0,
                "sections":["providers_models"],
                "import_plan_token":token
            }),
        )
        .await;
    assert_eq!(outside["error"]["code"], "invalid_sections", "{outside}");

    let stale = server
        .ipc(
            &owner,
            "import",
            json!({
                "revision":1,
                "sections":["language"],
                "import_plan_token":token
            }),
        )
        .await;
    assert_eq!(stale["error"]["code"], "revision_conflict", "{stale}");

    let imported = server
        .ipc(
            &owner,
            "import",
            json!({
                "revision":0,
                "sections":["language"],
                "import_plan_token":token
            }),
        )
        .await;
    assert_eq!(imported["ok"], true, "{imported}");
    let reused = server
        .ipc(
            &owner,
            "import",
            json!({
                "revision":0,
                "sections":["language"],
                "import_plan_token":token
            }),
        )
        .await;
    assert_eq!(reused["error"]["code"], "invalid_import_plan", "{reused}");
}

#[tokio::test]
async fn refused_preview_spends_its_uploaded_file_capability() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let package = json!({
        "format":"young-router-core-package",
        "version":1,
        "sections":{"language":{"domain":"language","choice":"en"}}
    });
    let token = upload(
        &server,
        &cookie,
        "settings.json",
        &serde_json::to_vec(&package).unwrap(),
    )
    .await;
    let refused = server
        .ipc(
            &cookie,
            "import_preview",
            json!({"source_token":token,"revision":1}),
        )
        .await;
    assert_eq!(refused["error"]["code"], "revision_conflict", "{refused}");
    let retry = server
        .ipc(
            &cookie,
            "import_preview",
            json!({"source_token":token,"revision":0}),
        )
        .await;
    assert_eq!(retry["error"]["code"], "invalid_file_capability", "{retry}");
}

#[tokio::test]
async fn full_core_package_exports_and_stages_all_supported_domains() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    fs::create_dir_all(dir.path().join(".codex")).unwrap();
    fs::create_dir_all(dir.path().join(".claude")).unwrap();
    fs::write(
        dir.path().join(".codex/config.toml"),
        "model_provider = \"openai\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join(".codex/auth.json"),
        "{\"OPENAI_API_KEY\":\"fixture-key\"}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join(".claude/settings.json"),
        "{\"model\":\"fixture-model\"}\n",
    )
    .unwrap();
    let claude_library = dir.path().join(".claude-desktop/configLibrary");
    fs::create_dir_all(&claude_library).unwrap();
    fs::write(
        claude_library.join("_meta.json"),
        "{\"appliedId\":\"fixture-desktop\"}",
    )
    .unwrap();
    fs::write(
        claude_library.join("fixture-desktop.json"),
        "{\"inferenceProvider\":\"official\"}\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("Library/Application Support/Claude")).unwrap();
    fs::write(
        dir.path().join(".claude/developer_settings.json"),
        "{\"allowDevTools\":false}\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join(".litellm-runtime")).unwrap();
    fs::write(dir.path().join(".litellm-runtime/relay-accounts.json"), json!({"version":3,"stations":[],"accounts":[],"pending_credential_cleanups":[],"removed_stations":[],"removed_accounts":[]}).to_string()).unwrap();
    fs::write(
        dir.path().join("webdav-sync.json"),
        json!({"url":"https://fixture.invalid/dav","remote_name":"fixture.json"}).to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let listed = server.ipc(&cookie, "files", json!({})).await;
    let listed_files = listed["result"]["files"].as_array().unwrap();
    assert!(listed_files.iter().any(|row| row["id"] == "claude.desktop"));
    assert!(
        listed_files
            .iter()
            .any(|row| row["id"] == "claude.developer")
    );
    let names = json!([
        "providers_models",
        "runtime",
        "relay_accounts",
        "codex",
        "claude",
        "webdav",
        "language"
    ]);
    let mut package = export(&server, &cookie, names.clone()).await;
    assert_eq!(package["format"], "young-router-core-package");
    for name in names.as_array().unwrap() {
        assert!(
            package["sections"].get(name.as_str().unwrap()).is_some(),
            "missing section {name}"
        );
    }
    let single_relay = export(&server, &cookie, json!(["relay_accounts"])).await;
    assert_eq!(single_relay["format"], "young-router-core-package");
    assert!(single_relay["sections"]["relay_accounts"].is_object());
    package["sections"]["codex"]["auth_text"] = "{\"OPENAI_API_KEY\":\"imported-fixture\"}".into();
    package["sections"]["claude"]["settings"]["model"] = "imported-model".into();
    assert!(package["sections"]["claude"]["desktop"]["config"].is_object());
    assert!(package["sections"]["claude"]["developer"].is_object());
    package["sections"]["claude"]["desktop"]["config"]["inferenceProvider"] = "gateway".into();
    package["sections"]["claude"]["developer"]["allowDevTools"] = true.into();
    package["sections"]["relay_accounts"]["storage"]["stations"] = json!([{"id":"station-a","name":"Fixture station","type":"newapi","origin":"https://fixture.invalid"}]);
    package["sections"]["webdav"]["settings"]["remote_name"] = "imported.json".into();
    package["sections"]["language"]["choice"] = "en".into();
    let mut invalid = package.clone();
    invalid["sections"]["codex"]["config_text"] = "not valid TOML = [".into();
    let rejected = preview(&server, &cookie, 0, &invalid).await;
    assert_eq!(rejected["error"]["code"], "invalid_package");
    let unchanged = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(unchanged["result"]["snapshot"]["revision"], 0);
    assert_eq!(
        unchanged["result"]["snapshot"]["drafts"]["relay_accounts"]["dirty"],
        false
    );
    let preview = preview(&server, &cookie, 0, &package).await;
    assert_eq!(preview["ok"], true, "{preview}");
    let imported = server.ipc(&cookie, "import", json!({"revision":0,"sections":names,"import_plan_token":preview["result"]["import_plan_token"]})).await;
    assert_eq!(imported["ok"], true, "{imported}");
    let state = server.ipc(&cookie, "snapshot", json!({})).await["result"]["snapshot"].clone();
    assert_eq!(state["language"], "en");
    assert_eq!(
        state["domains"]["webdav"]["remote_name"],
        "young-router-config.json"
    );
    assert_eq!(
        state["domains"]["relay_accounts"]["stations"][0]["name"],
        "Fixture station"
    );
    let codex = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"codex","document":"auth"}),
        )
        .await;
    assert!(
        codex["result"]["text"]
            .as_str()
            .unwrap()
            .contains("imported-fixture")
    );
    let claude = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"claude","document":"settings"}),
        )
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(claude["result"]["text"].as_str().unwrap()).unwrap()["model"],
        "imported-model"
    );
    let mut revision = imported["result"]["revision"].as_u64().unwrap();
    for domain in ["relay_accounts", "codex", "claude", "webdav", "language"] {
        let applied = server
            .ipc(
                &cookie,
                "apply",
                json!({"revision":revision,"domain":domain}),
            )
            .await;
        assert_eq!(applied["ok"], true, "{domain}: {applied}");
        revision = applied["result"]["revision"].as_u64().unwrap();
    }
    let disk_auth: Value =
        serde_json::from_slice(&fs::read(server.dir.path().join(".codex/auth.json")).unwrap())
            .unwrap();
    assert!(
        disk_auth["OPENAI_API_KEY"]
            .as_str()
            .unwrap()
            .starts_with("imported-")
    );
    let disk_claude: Value =
        serde_json::from_slice(&fs::read(server.dir.path().join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(disk_claude["model"], "imported-model");
    let claude_desktop: Value =
        serde_json::from_slice(&fs::read(claude_library.join("fixture-desktop.json")).unwrap())
            .unwrap();
    assert_eq!(claude_desktop["inferenceProvider"], "gateway");
    let developer: Value = serde_json::from_slice(
        &fs::read(server.dir.path().join(".claude/developer_settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(developer["allowDevTools"], true);
    let disk_relay: Value = serde_json::from_slice(
        &fs::read(
            server
                .dir
                .path()
                .join(".litellm-runtime/relay-accounts.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(disk_relay["stations"][0]["name"], "Fixture station");
    let disk_webdav: Value =
        serde_json::from_slice(&fs::read(server.dir.path().join("webdav-sync.json")).unwrap())
            .unwrap();
    assert_eq!(disk_webdav["remote_name"], "young-router-config.json");
    let disk_language: Value =
        serde_json::from_slice(&fs::read(server.dir.path().join("language.json")).unwrap())
            .unwrap();
    assert_eq!(disk_language["language"], "en");
}

#[tokio::test]
async fn export_refuses_active_provider_and_runtime_settings_files() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let config_path = server.dir.path().join("router.yaml");
    let original = fs::read(&config_path).unwrap();
    for (section, path) in [
        ("providers_models", config_path.clone()),
        (
            "providers_models",
            server.dir.path().join("router.disabled-models.yaml"),
        ),
        ("runtime", server.dir.path().join("runtime-settings.env")),
    ] {
        let capability = register_path(&server, &cookie, "export", &path).await;
        let token = capability["token"].clone();
        let response = server
            .ipc(
                &cookie,
                "export",
                json!({"destination_token":token,"sections":[section]}),
            )
            .await;
        assert_eq!(
            response["error"],
            json!({
                "code":"export_failed",
                "message":"Choose a file outside the active settings files",
                "retryable":false
            }),
            "{path:?}: {response}"
        );
        let retried = server
            .ipc(
                &cookie,
                "export",
                json!({"destination_token":token,"sections":[section]}),
            )
            .await;
        assert_eq!(retried["error"]["code"], "invalid_file_capability");
    }
    assert_eq!(fs::read(&config_path).unwrap(), original);
}

#[tokio::test]
async fn file_capabilities_have_no_capacity_and_import_plans_are_capped_per_session() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let owner = server.login_cookie().await;
    let other = server.login_cookie().await;
    let source = server.dir.path().join("native-import.json");
    fs::write(
        &source,
        json!({
            "format":"young-router-core-package",
            "version":1,
            "sections":{"language":{"domain":"language","choice":"en"}}
        })
        .to_string(),
    )
    .unwrap();
    let mut first_file = None;
    for index in 0..40 {
        let capability = register_path(&server, &owner, "import", &source).await;
        assert!(capability["token"].is_string(), "{capability}");
        if index == 0 {
            first_file = capability["token"].as_str().map(str::to_owned);
        }
    }
    let claude = register_path(&server, &owner, "claude-profile", &source).await;
    assert!(claude["token"].is_string(), "{claude}");
    let live = server
        .ipc(
            &owner,
            "import_preview",
            json!({"source_token":first_file.unwrap(),"revision":0}),
        )
        .await;
    assert_eq!(live["ok"], true, "{live}");

    let package = json!({
        "format":"young-router-core-package",
        "version":1,
        "sections":{"language":{"domain":"language","choice":"zh-Hans"}}
    });
    let other_plan = preview(&server, &other, 0, &package).await;
    assert_eq!(other_plan["ok"], true, "{other_plan}");
    let mut plans = Vec::new();
    for _ in 0..17 {
        let response = preview(&server, &owner, 0, &package).await;
        assert_eq!(response["ok"], true, "{response}");
        plans.push(response["result"]["import_plan_token"].clone());
    }
    let evicted = server
        .ipc(
            &owner,
            "import",
            json!({"revision":0,"sections":["language"],"import_plan_token":plans[0]}),
        )
        .await;
    assert_eq!(evicted["error"]["code"], "invalid_import_plan");
    let retained = server
        .ipc(
            &owner,
            "import",
            json!({"revision":0,"sections":["language"],"import_plan_token":plans[16]}),
        )
        .await;
    assert_eq!(retained["ok"], true, "{retained}");
    let other_still_live = server
        .ipc(
            &other,
            "import",
            json!({"revision":1,"sections":["language"],"import_plan_token":other_plan["result"]["import_plan_token"]}),
        )
        .await;
    assert_eq!(
        other_still_live["error"]["code"], "revision_conflict",
        "{other_still_live}"
    );
}

#[tokio::test]
async fn external_litellm_upload_previews_and_stages_through_import_ipc() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let yaml = br#"providers:
  imported:
    api_base: https://imported.example.test/v1
    api_keys:
      - {name: primary, value: sk-imported}
model_list:
  - model_name: Imported Chat
    litellm_params: {model: openai/upstream-chat, api_base: https://imported.example.test/v1, api_key: sk-imported, order: 2}
    model_info: {provider: imported, api_key_name: primary}
"#;
    let token = upload(&server, &cookie, "providers.yaml", yaml).await;
    let plan = server
        .ipc(
            &cookie,
            "import_preview",
            json!({"source_token":token,"revision":0}),
        )
        .await;
    assert_eq!(plan["ok"], true, "{plan}");
    assert_eq!(
        plan["result"]["detected_sections"],
        json!(["providers_models"])
    );
    let imported = server
        .ipc(
            &cookie,
            "import",
            json!({
                "revision":0,
                "sections":["providers_models"],
                "import_plan_token":plan["result"]["import_plan_token"]
            }),
        )
        .await;
    assert_eq!(imported["ok"], true, "{imported}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let providers = snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap();
    let row = providers.iter().find(|p| p["id"] == "imported").unwrap();
    assert_eq!(row["name"], "imported");
    assert_eq!(row["api_key_names"][0], "primary", "{row}");
    assert_eq!(row["models"][0]["model_name"], "Imported Chat");
}

#[tokio::test]
async fn provider_import_selected_consumes_the_native_file_capability() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let source = server.dir.path().join("selected-provider.yaml");
    fs::write(
        &source,
        r#"providers:
  selected:
    api_base: https://selected.example.test/v1
    api_keys:
      - {name: key-one, value: sk-selected}
model_list:
  - model_name: Selected Chat
    litellm_params: {model: openai/selected-chat, api_base: https://selected.example.test/v1, api_key: sk-selected}
    model_info: {provider: selected, api_key_name: key-one}
"#,
    )
    .unwrap();
    let capability = register_path(&server, &cookie, "import", &source).await;
    let token = capability["token"].clone();
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers_import_selected",
                    "payload":{"file_token":token}
                }
            }),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["action_summary"]["operation"], "import");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let row = snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "selected")
        .unwrap();
    assert_eq!(row["models"][0]["model_name"], "Selected Chat");
    assert_eq!(row["api_key_names"][0], "key-one");

    let reused = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"provider_import_selected",
                    "payload":{"fileToken":token}
                }
            }),
        )
        .await;
    assert_eq!(
        reused["error"]["code"], "invalid_file_capability",
        "{reused}"
    );
}
