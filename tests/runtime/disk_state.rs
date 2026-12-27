use super::*;
use std::os::unix::fs::PermissionsExt;

fn write_executable(path: &std::path::Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn router(models: &[&str]) -> String {
    let rows = models
        .iter()
        .enumerate()
        .map(|(index, name)| {
            format!(
                "  - model_name: {name}\n    litellm_params:\n      model: openai/{name}\n      api_base: http://127.0.0.1:9/v1\n      api_key: local\n    model_info:\n      id: a1b2c3d{index}\n      provider: local\n"
            )
        })
        .collect::<String>();
    format!(
        "general_settings: {{master_key: client}}\nproviders:\n  local:\n    api_base: http://127.0.0.1:9/v1\n    api_keys:\n      - name: default\n        value: local\nmodel_list:\n{rows}"
    )
}

fn server_with_claude(settings: &str) -> Server {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), router(&["before"])).unwrap();
    let claude = dir.path().join(".claude/settings.json");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    fs::write(claude, settings).unwrap();
    Server::launch(dir)
}

fn disk_record(record: &Value) -> Value {
    json!({
        "changed": record["changed"],
        "generation": record["generation"],
        "keep_draft": record["keep_draft"],
    })
}

async fn next_event(server: &Server, cookie: &str, subscription: &str) -> Value {
    server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={subscription}&timeout=2",
            server.base
        ))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()
}

#[tokio::test]
async fn disk_state_probes_requested_domains_and_snapshot_refreshes_the_rest() {
    let server = Server::start(&router(&["before"]));
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let mut revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();
    assert_eq!(
        disk_record(&initial["result"]["snapshot"]["disk"]["language"]),
        json!({"changed":false,"generation":0,"keep_draft":false})
    );
    for domain in [
        "providers_models",
        "codex",
        "runtime",
        "webdav",
        "claude",
        "antigravity",
        "clients",
        "language",
        "relay_accounts",
        "logs",
    ] {
        let record = &initial["result"]["snapshot"]["disk"][domain];
        assert_eq!(
            disk_record(record),
            json!({"changed":false,"generation":0,"keep_draft":false}),
            "{domain}: {initial}"
        );
    }

    fs::write(
        server.dir.path().join("language.json"),
        "{\"language\":\"en\"}\n",
    )
    .unwrap();
    fs::write(
        server.dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=4\n",
    )
    .unwrap();
    fs::write(
        server.dir.path().join("webdav-sync.json"),
        "{\"url\":\"https://example.test/read/\",\"remote_name\":\"config.json\"}\n",
    )
    .unwrap();

    let only_language = server
        .ipc(&cookie, "disk_state", json!({"domains": ["language"]}))
        .await;
    assert_eq!(only_language["ok"], true, "{only_language}");
    assert_eq!(
        only_language["result"]["disk"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        vec!["language"]
    );
    assert_eq!(
        disk_record(&only_language["result"]["disk"]["language"]),
        json!({"changed":false,"generation":0,"keep_draft":false}),
        "{only_language}"
    );
    assert_eq!(
        only_language["result"]["revision"], revision,
        "{only_language}"
    );

    let only_runtime = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(only_runtime["ok"], true, "{only_runtime}");
    assert_eq!(
        only_runtime["result"]["disk"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        vec!["runtime"]
    );
    assert_eq!(
        disk_record(&only_runtime["result"]["disk"]["runtime"]),
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{only_runtime}"
    );
    assert_eq!(only_runtime["result"]["revision"], revision + 1);
    revision += 1;

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["revision"], revision + 1);
    assert_eq!(
        disk_record(&snapshot["result"]["snapshot"]["disk"]["webdav"]),
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{snapshot}"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["webdav"]["url"],
        "https://example.test/read/"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["language"]["choice"],
        "system"
    );
    assert_eq!(
        disk_record(&snapshot["result"]["snapshot"]["disk"]["language"]),
        json!({"changed":false,"generation":0,"keep_draft":false})
    );
}

#[tokio::test]
async fn clean_provider_runtime_and_webdav_edits_reload_with_generation_and_event() {
    let server = Server::start(&router(&["before"]));
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let mut revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();
    let subscription = server.ipc(&cookie, "subscribe", json!({})).await;
    let subscription = subscription["result"]["subscription_id"].as_str().unwrap();

    fs::write(server.dir.path().join("router.yaml"), router(&["after"])).unwrap();
    let disk = server
        .ipc(
            &cookie,
            "disk_state",
            json!({"domains": ["providers_models"]}),
        )
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["providers_models"]),
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], revision + 1);
    revision += 1;
    let event = next_event(&server, &cookie, subscription).await;
    assert_eq!(event["event"]["revision"], revision, "{event}");
    assert_eq!(server.catalog().await["data"][0]["id"], "after");

    let runtime_path = server.dir.path().join("runtime-settings.env");
    fs::write(&runtime_path, "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=4\n").unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["runtime"]),
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], revision + 1);
    revision += 1;

    fs::write(
        server.dir.path().join("webdav-sync.json"),
        "{\"url\":\"https://example.test/webdav/\",\"remote_name\":\"config.json\"}\n",
    )
    .unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["webdav"]}))
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["webdav"]),
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], revision + 1);

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let snapshot = &snapshot["result"]["snapshot"];
    assert_eq!(snapshot["revision"], revision + 1);
    assert_eq!(
        snapshot["domains"]["runtime"]["values"]["YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS"],
        "4"
    );
    assert_eq!(snapshot["domains"]["webdav"]["enabled"], false);
    assert_eq!(
        snapshot["domains"]["webdav"]["url"],
        "https://example.test/webdav/"
    );
    for domain in ["providers_models", "runtime", "webdav"] {
        assert_eq!(
            disk_record(&snapshot["disk"][domain]),
            json!({"changed":false,"generation":1,"keep_draft":false}),
            "{domain}: {snapshot}"
        );
    }
}

#[tokio::test]
async fn dirty_runtime_and_client_drafts_survive_each_new_external_generation() {
    let server = Server::start(&router(&["before"]));
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "runtime",
                    "type": "set_setting",
                    "payload": {"key":"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS","value":"9"}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let runtime_path = server.dir.path().join("runtime-settings.env");
    fs::write(&runtime_path, "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=4\n").unwrap();
    let first = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(
        disk_record(&first["result"]["disk"]["runtime"]),
        json!({"changed":true,"generation":1,"keep_draft":false}),
        "{first}"
    );
    let same = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(
        disk_record(&same["result"]["disk"]["runtime"]),
        json!({"changed":true,"generation":1,"keep_draft":false}),
        "{same}"
    );
    fs::write(&runtime_path, "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=5\n").unwrap();
    let second = server
        .ipc(&cookie, "disk_state", json!({"domains": ["runtime"]}))
        .await;
    assert_eq!(
        disk_record(&second["result"]["disk"]["runtime"]),
        json!({"changed":true,"generation":2,"keep_draft":false}),
        "{second}"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let runtime = &snapshot["result"]["snapshot"];
    assert_eq!(runtime["drafts"]["runtime"]["dirty"], true);
    assert_eq!(
        runtime["domains"]["runtime"]["values"]["YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS"],
        "9"
    );
    assert_eq!(
        disk_record(&runtime["disk"]["runtime"]),
        json!({"changed":true,"generation":2,"keep_draft":false})
    );

    let pi = server.dir.path().join(".pi/agent/settings.json");
    fs::create_dir_all(pi.parent().unwrap()).unwrap();
    fs::write(&pi, r#"{"model":"baseline"}"#).unwrap();
    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"clients","document":"pi_settings"}),
        )
        .await;
    assert_eq!(opened["ok"], true, "{opened}");
    let staged = server
        .ipc(
            &cookie,
            "editor",
            json!({
                "editor_token": opened["result"]["editor_token"],
                "text": r#"{"model":"draft"}"#
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    fs::write(&pi, r#"{"model":"external-one"}"#).unwrap();
    let first = server
        .ipc(&cookie, "disk_state", json!({"domains": ["clients"]}))
        .await;
    assert_eq!(
        disk_record(&first["result"]["disk"]["clients"]),
        json!({"changed":true,"generation":1,"keep_draft":false}),
        "{first}"
    );
    fs::write(&pi, r#"{"model":"external-two"}"#).unwrap();
    let second = server
        .ipc(&cookie, "disk_state", json!({"domains": ["clients"]}))
        .await;
    assert_eq!(
        disk_record(&second["result"]["disk"]["clients"]),
        json!({"changed":true,"generation":2,"keep_draft":false}),
        "{second}"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["clients"]["dirty"],
        true
    );
    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"clients","document":"pi_settings"}),
        )
        .await;
    assert_eq!(opened["result"]["text"], r#"{"model":"draft"}"#, "{opened}");
}

#[tokio::test]
async fn invalid_clean_claude_file_stays_changed_until_a_valid_repair_reloads() {
    let server = server_with_claude(r#"{"model":"baseline"}"#);
    let cookie = server.login_cookie().await;
    let claude = server.dir.path().join(".claude/settings.json");
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let initial_revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();
    assert_eq!(
        initial["result"]["snapshot"]["domains"]["claude"]["settings"]["model"],
        "baseline"
    );

    fs::write(&claude, r#"{"model":"#).unwrap();
    let invalid = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&invalid["result"]["disk"]["claude"]),
        json!({"changed":true,"generation":1,"keep_draft":false}),
        "{invalid}"
    );
    assert_eq!(invalid["result"]["revision"], initial_revision);
    let still_invalid = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&still_invalid["result"]["disk"]["claude"]),
        json!({"changed":true,"generation":1,"keep_draft":false}),
        "{still_invalid}"
    );
    assert_eq!(still_invalid["result"]["revision"], initial_revision);

    fs::write(&claude, r#"{"model":"repaired"}"#).unwrap();
    let repaired = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&repaired["result"]["disk"]["claude"]),
        json!({"changed":false,"generation":2,"keep_draft":false}),
        "{repaired}"
    );
    assert_eq!(repaired["result"]["revision"], initial_revision + 1);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["settings"]["model"],
        "repaired"
    );
}

#[tokio::test]
async fn staged_returns_all_drafts_requested_disk_and_claude_risks() {
    let server = server_with_claude(
        r#"{"model":"baseline","permissions":{"defaultMode":"bypassPermissions"},"sandbox":{"enabled":false,"filesystem":{"allowWrite":["*"]},"network":{"allowedDomains":["*"]}}}"#,
    );
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "runtime",
                    "type": "set_setting",
                    "payload": {"key":"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS","value":"7"}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    fs::write(
        server.dir.path().join("language.json"),
        "{\"language\":\"en\"}\n",
    )
    .unwrap();

    let plan = server
        .ipc(&cookie, "staged", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(plan["ok"], true, "{plan}");
    let result = &plan["result"];
    assert_eq!(
        result["disk"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        vec!["claude"]
    );
    assert_eq!(
        disk_record(&result["disk"]["claude"]),
        json!({"changed":false,"generation":0,"keep_draft":false}),
        "{plan}"
    );
    let mut drafts: Vec<_> = result["drafts"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    drafts.sort();
    assert_eq!(
        drafts,
        [
            "antigravity",
            "claude",
            "clients",
            "codex",
            "language",
            "logs",
            "providers_models",
            "relay_accounts",
            "runtime",
            "webdav",
        ]
    );
    assert_eq!(result["drafts"]["runtime"]["dirty"], true);
    assert_eq!(result["drafts"]["language"]["dirty"], false);
    assert_eq!(
        result["risks"],
        json!({"claude":[
            "bypass_permissions",
            "filesystem_scope_broadened",
            "network_scope_broadened",
            "sandbox_disabled"
        ]}),
        "{plan}"
    );

    let without_claude = server
        .ipc(&cookie, "staged", json!({"domains": ["providers_models"]}))
        .await;
    assert_eq!(without_claude["ok"], true, "{without_claude}");
    assert_eq!(
        without_claude["result"]["disk"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        vec!["providers_models"]
    );
    assert_eq!(without_claude["result"]["risks"], json!({}));
    assert_eq!(without_claude["result"]["drafts"]["runtime"]["dirty"], true);
}

#[tokio::test]
async fn requested_disk_domains_are_validated() {
    let server = Server::start(&router(&["before"]));
    let cookie = server.login_cookie().await;
    let unknown = server
        .ipc(&cookie, "disk_state", json!({"domains": ["unknown"]}))
        .await;
    assert_eq!(unknown["ok"], false, "{unknown}");
    assert_eq!(unknown["error"]["code"], "invalid_request");
    let empty = server.ipc(&cookie, "staged", json!({"domains": []})).await;
    assert_eq!(empty["ok"], false, "{empty}");
    assert_eq!(empty["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn clients_disk_identity_uses_file_signatures_and_includes_codex_agents() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), router(&["before"])).unwrap();
    let pi = dir.path().join(".pi/agent/settings.json");
    fs::create_dir_all(pi.parent().unwrap()).unwrap();
    fs::write(&pi, "{}").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let mut revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();

    // Replacing the inode with identical bytes is a new file identity for the
    // original clients adapter, whose detector hashes lstat signatures.
    let replacement = pi.with_extension("replacement");
    fs::write(&replacement, "{}").unwrap();
    fs::rename(&replacement, &pi).unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["clients"]}))
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["clients"]),
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], revision + 1);
    revision += 1;

    // AGENTS.md belongs to the raw clients domain, not the structured Codex
    // config/auth domain.
    let agents = server.dir.path().join(".codex/AGENTS.md");
    fs::create_dir_all(agents.parent().unwrap()).unwrap();
    fs::write(&agents, "instructions").unwrap();
    let clients = server
        .ipc(&cookie, "disk_state", json!({"domains": ["clients"]}))
        .await;
    assert_eq!(
        disk_record(&clients["result"]["disk"]["clients"]),
        json!({"changed":false,"generation":2,"keep_draft":false}),
        "{clients}"
    );
    assert_eq!(clients["result"]["revision"], revision + 1);
    revision += 1;
    let codex = server
        .ipc(&cookie, "disk_state", json!({"domains": ["codex"]}))
        .await;
    assert_eq!(
        disk_record(&codex["result"]["disk"]["codex"]),
        json!({"changed":false,"generation":0,"keep_draft":false}),
        "{codex}"
    );

    // A missing regular document and a symlink both have a None signature.
    let target = server.dir.path().join(".dsh/target.yaml");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, "value: 1\n").unwrap();
    std::os::unix::fs::symlink(&target, server.dir.path().join(".dsh/settings.yaml")).unwrap();
    let linked = server
        .ipc(&cookie, "disk_state", json!({"domains": ["clients"]}))
        .await;
    assert_eq!(
        disk_record(&linked["result"]["disk"]["clients"]),
        json!({"changed":false,"generation":2,"keep_draft":false}),
        "{linked}"
    );
    assert_eq!(linked["result"]["revision"], revision);
}

#[tokio::test]
async fn nonregular_client_document_keeps_changed_generation_until_repaired() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), router(&["before"])).unwrap();
    let pi = dir.path().join(".pi/agent/settings.json");
    fs::create_dir_all(pi.parent().unwrap()).unwrap();
    fs::write(&pi, "{}").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();

    fs::remove_file(&pi).unwrap();
    fs::create_dir(&pi).unwrap();
    let blocked = server
        .ipc(&cookie, "disk_state", json!({"domains": ["clients"]}))
        .await;
    assert_eq!(
        disk_record(&blocked["result"]["disk"]["clients"]),
        json!({"changed":true,"generation":1,"keep_draft":false}),
        "{blocked}"
    );
    assert_eq!(blocked["result"]["revision"], revision, "{blocked}");
    let still_blocked = server
        .ipc(&cookie, "disk_state", json!({"domains": ["clients"]}))
        .await;
    assert_eq!(
        disk_record(&still_blocked["result"]["disk"]["clients"]),
        json!({"changed":true,"generation":1,"keep_draft":false}),
        "{still_blocked}"
    );
    assert_eq!(
        still_blocked["result"]["revision"], revision,
        "{still_blocked}"
    );

    fs::remove_dir(&pi).unwrap();
    fs::write(&pi, "{}").unwrap();
    let repaired = server
        .ipc(&cookie, "disk_state", json!({"domains": ["clients"]}))
        .await;
    assert_eq!(
        disk_record(&repaired["result"]["disk"]["clients"]),
        json!({"changed":false,"generation":2,"keep_draft":false}),
        "{repaired}"
    );
    assert_eq!(repaired["result"]["revision"], revision + 1, "{repaired}");
}

#[tokio::test]
async fn claude_plugin_only_edits_do_not_advance_the_conflict_generation() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), router(&["before"])).unwrap();
    let settings = dir.path().join(".claude/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let plugin_data = dir.path().join("plugin-data");
    fs::create_dir_all(&plugin_data).unwrap();
    fs::write(
        plugin_data.join("config.json"),
        r#"{"enabled":true,"targets":{"claude":true}}"#,
    )
    .unwrap();
    let initial = json!({
        "model":"baseline",
        "theme":"auto",
        "enabledPlugins":{"model-list-plugin@model-list-plugin":true},
        "modelPicker":{"replaceBuiltInOptions":true,"options":[{"model":"old"}]}
    });
    fs::write(&settings, serde_json::to_string_pretty(&initial).unwrap()).unwrap();
    let server = Server::launch_with(
        dir,
        "300",
        &[(
            "MODEL_LIST_PLUGIN_DATA".into(),
            plugin_data.to_string_lossy().into_owned(),
        )],
    );
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();

    let mut plugin_only = initial.clone();
    plugin_only["modelPicker"]["options"] = json!([{"model":"before"}]);
    fs::write(
        &settings,
        serde_json::to_string_pretty(&plugin_only).unwrap(),
    )
    .unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["claude"]),
        json!({"changed":false,"generation":0,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], revision);

    let mut real_edit = plugin_only.clone();
    real_edit["theme"] = "light".into();
    fs::write(&settings, serde_json::to_string_pretty(&real_edit).unwrap()).unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["claude"]),
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], revision + 1);
}

#[tokio::test]
async fn model_list_plugin_write_is_adopted_without_a_disk_conflict() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), router(&["before"])).unwrap();
    let settings = dir.path().join(".claude/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(
        &settings,
        r#"{"model":"baseline","theme":"auto","enabledPlugins":{"model-list-plugin@model-list-plugin":true},"modelPicker":{"replaceBuiltInOptions":true,"options":[{"model":"old"}]}}"#,
    )
    .unwrap();
    let bin = dir.path().join("fake-bin");
    let install = bin.join("install");
    let plugin = install.join("bin/model-list-plugin");
    let listing = json!([{
        "pluginId":"model-list-plugin@model-list-plugin",
        "version":"1.0.0",
        "enabled":true,
        "scope":"user",
        "installPath":install.to_string_lossy()
    }]);
    write_executable(
        &bin.join("claude"),
        &format!(
            "if [ \"$1\" = plugin ] && [ \"$2\" = list ]; then printf '%s' '{}'; exit 0; fi; exit 1",
            listing
        ),
    );
    let installed = install.to_string_lossy();
    let settings_text = settings.to_string_lossy();
    let plugin_script = format!(
        r#"case "$1" in
disable)
  printf '%s\n' '{{"model":"baseline","theme":"auto","enabledPlugins":{{}},"modelPicker":{{"replaceBuiltInOptions":true,"options":[{{"model":"before"}}]}}}}' > '{}'
  printf '%s\n' '{{"enabled":false,"targets":{{"claude":false}},"lastSyncAtByTarget":{{}},"lastErrorByHost":{{}},"lastUpdateErrorByHost":{{}}}}' > '{}/config.json'
  ;;
status)
  cat '{}/config.json'
  ;;
*) exit 1 ;;
esac"#,
        settings_text, installed, installed
    );
    write_executable(&plugin, &plugin_script);
    let config = plugin
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("config.json");
    fs::write(
        &config,
        r#"{"enabled":true,"targets":{"claude":true},"lastSyncAtByTarget":{},"lastErrorByHost":{},"lastUpdateErrorByHost":{}}"#,
    )
    .unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.to_string_lossy());
    let server = Server::launch_with(dir, "300", &[("PATH".into(), path)]);
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let window_revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();
    let dispatched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":window_revision,"action":{"type":"model_list_plugin","payload":{"host":"claude","operation":"disable"}}}),
        )
        .await;
    assert_eq!(dispatched["ok"], true, "{dispatched}");
    assert_eq!(
        dispatched["result"]["revision"],
        window_revision + 1,
        "{dispatched}"
    );
    let written: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(written["modelPicker"]["options"][0]["model"], "before");
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["claude"]),
        json!({"changed":false,"generation":0,"keep_draft":false}),
        "{disk}"
    );
    // The adoption advances only the projection revision, so the gesture's
    // original revision remains usable for the next staged action.
    let next = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":window_revision,"action":{"domain":"language","type":"set","payload":{"language":"en"}}}),
        )
        .await;
    assert_eq!(next["ok"], true, "{next}");
}

#[tokio::test]
async fn model_list_plugin_does_not_adopt_an_edit_beside_its_own() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), router(&["before"])).unwrap();
    let settings = dir.path().join(".claude/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(
        &settings,
        r#"{"model":"baseline","theme":"auto","enabledPlugins":{"model-list-plugin@model-list-plugin":true},"modelPicker":{"replaceBuiltInOptions":true,"options":[{"model":"old"}]}}"#,
    )
    .unwrap();
    let bin = dir.path().join("fake-bin");
    let install = bin.join("install");
    let plugin = install.join("bin/model-list-plugin");
    let listing = json!([{
        "pluginId":"model-list-plugin@model-list-plugin",
        "version":"1.0.0",
        "enabled":true,
        "scope":"user",
        "installPath":install.to_string_lossy()
    }]);
    write_executable(
        &bin.join("claude"),
        &format!(
            "if [ \"$1\" = plugin ] && [ \"$2\" = list ]; then printf '%s' '{}'; exit 0; fi; exit 1",
            listing
        ),
    );
    let installed = install.to_string_lossy();
    let settings_text = settings.to_string_lossy();
    let plugin_script = format!(
        r#"case "$1" in
disable)
  printf '%s\n' '{{"model":"baseline","theme":"auto","enabledPlugins":{{}},"modelPicker":{{"replaceBuiltInOptions":true,"options":[{{"model":"before"}}]}},"permissions":{{"allow":["Bash"]}}}}' > '{}'
  printf '%s\n' '{{"enabled":false,"targets":{{"claude":false}},"lastSyncAtByTarget":{{}},"lastErrorByHost":{{}},"lastUpdateErrorByHost":{{}}}}' > '{}/config.json'
  ;;
status)
  cat '{}/config.json'
  ;;
*) exit 1 ;;
esac"#,
        settings_text, installed, installed
    );
    write_executable(&plugin, &plugin_script);
    let config = plugin
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("config.json");
    fs::write(
        &config,
        r#"{"enabled":true,"targets":{"claude":true},"lastSyncAtByTarget":{},"lastErrorByHost":{},"lastUpdateErrorByHost":{}}"#,
    )
    .unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.to_string_lossy());
    let server = Server::launch_with(dir, "300", &[("PATH".into(), path)]);
    let cookie = server.login_cookie().await;
    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"claude","document":"settings"}),
        )
        .await;
    let draft = r#"{"model":"baseline","theme":"light","enabledPlugins":{"model-list-plugin@model-list-plugin":true},"modelPicker":{"replaceBuiltInOptions":true,"options":[{"model":"old"}]}}"#;
    let staged = server
        .ipc(
            &cookie,
            "editor",
            json!({"editor_token":opened["result"]["editor_token"],"text":draft}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let staged_revision = staged["result"]["revision"].as_u64().unwrap();
    let dispatched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":staged_revision,"action":{"type":"model_list_plugin","payload":{"host":"claude","operation":"disable"}}}),
        )
        .await;
    assert_eq!(dispatched["ok"], true, "{dispatched}");
    assert_eq!(
        dispatched["result"]["revision"], staged_revision,
        "{dispatched}"
    );
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["claude"]),
        json!({"changed":true,"generation":1,"keep_draft":false}),
        "{disk}"
    );
    let reopened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"claude","document":"settings"}),
        )
        .await;
    assert_eq!(reopened["result"]["text"], draft, "{reopened}");
}

#[tokio::test]
async fn symlinked_claude_settings_are_skipped_like_the_original_detector() {
    let server = Server::start(&router(&["before"]));
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();
    let target = server.dir.path().join(".claude/target.json");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, r#"{"model":"linked"}"#).unwrap();
    std::os::unix::fs::symlink(&target, server.dir.path().join(".claude/settings.json")).unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["claude"]),
        json!({"changed":false,"generation":0,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], revision);
}

#[tokio::test]
async fn symlinked_claude_settings_recover_after_becoming_a_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), router(&["before"])).unwrap();
    let target = dir.path().join(".claude/target.json");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, r#"{"model":"linked"}"#).unwrap();
    std::os::unix::fs::symlink(&target, dir.path().join(".claude/settings.json")).unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();

    fs::remove_file(server.dir.path().join(".claude/settings.json")).unwrap();
    fs::write(
        server.dir.path().join(".claude/settings.json"),
        r#"{"model":"recovered"}"#,
    )
    .unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["claude"]),
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], revision + 1, "{disk}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["settings"]["model"], "recovered",
        "{snapshot}"
    );
}

#[tokio::test]
async fn claude_plugin_only_settings_change_does_not_mask_desktop_changes() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), router(&["before"])).unwrap();
    let settings = dir.path().join(".claude/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let plugin_data = dir.path().join("plugin-data");
    fs::create_dir_all(&plugin_data).unwrap();
    fs::write(
        plugin_data.join("config.json"),
        r#"{"enabled":true,"targets":{"claude":true}}"#,
    )
    .unwrap();
    fs::write(
        &settings,
        r#"{"model":"baseline","enabledPlugins":{"model-list-plugin@model-list-plugin":true},"modelPicker":{"replaceBuiltInOptions":true,"options":[{"model":"old"}]}}"#,
    )
    .unwrap();
    let server = Server::launch_with(
        dir,
        "300",
        &[(
            "MODEL_LIST_PLUGIN_DATA".into(),
            plugin_data.to_string_lossy().into_owned(),
        )],
    );
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();

    fs::write(
        &settings,
        r#"{"model":"baseline","enabledPlugins":{"model-list-plugin@model-list-plugin":true},"modelPicker":{"replaceBuiltInOptions":true,"options":[{"model":"plugin-rewrite"}]}}"#,
    )
    .unwrap();
    let developer = server.dir.path().join(".claude/developer_settings.json");
    fs::create_dir_all(developer.parent().unwrap()).unwrap();
    fs::write(&developer, r#"{"allowDevTools":true}"#).unwrap();
    let disk = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&disk["result"]["disk"]["claude"]),
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{disk}"
    );
    assert_eq!(disk["result"]["revision"], revision + 1, "{disk}");
}

#[tokio::test]
async fn files_listing_matches_original_order_paths_and_optional_models() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), router(&["before"])).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let custom_claude = dir.path().join("custom-claude/settings-custom.json");
    fs::create_dir_all(custom_claude.parent().unwrap()).unwrap();
    fs::write(&custom_claude, "{}").unwrap();
    let opencode_config = dir.path().join("oc-config");
    fs::create_dir_all(&opencode_config).unwrap();
    fs::write(opencode_config.join("opencode.jsonc"), "{}").unwrap();
    let custom_models = dir.path().join(".gemini/antigravity/custom_models.json");
    fs::create_dir_all(custom_models.parent().unwrap()).unwrap();
    fs::write(&custom_models, "{}").unwrap();
    let pi = outside.path().join("pi");
    let env = [
        ("HOME".into(), dir.path().to_string_lossy().into_owned()),
        (
            "PI_CODING_AGENT_DIR".into(),
            pi.to_string_lossy().into_owned(),
        ),
        (
            "CLAUDE_CONFIG_DIR".into(),
            custom_claude.to_string_lossy().into_owned(),
        ),
        (
            "OPENCODE_CONFIG_DIR".into(),
            opencode_config.to_string_lossy().into_owned(),
        ),
    ];
    let server = Server::launch_with(dir, "300", &env);
    let cookie = server.login_cookie().await;
    let result = server.ipc(&cookie, "files", json!({})).await;
    assert_eq!(result["ok"], true, "{result}");
    let rows = result["result"]["files"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "codex.config",
            "codex.auth",
            "claude.settings",
            "claude.desktop",
            "claude.developer",
            "antigravity.config",
            "antigravity.custom_models",
            "pi_settings",
            "pi_models",
            "pi_auth",
            "dsh_settings",
            "dsh_desktop_settings",
            "opencode_config",
            "opencode_auth",
            "codex_agents",
        ],
        "{result}"
    );
    let by_id: std::collections::BTreeMap<_, _> = rows
        .iter()
        .map(|row| (row["id"].as_str().unwrap(), row))
        .collect();
    assert_eq!(
        by_id["claude.settings"]["path"],
        custom_claude.to_string_lossy().as_ref()
    );
    assert_eq!(
        by_id["claude.settings"]["display_path"],
        "~/custom-claude/settings-custom.json"
    );
    assert_eq!(
        by_id["opencode_config"]["path"],
        opencode_config
            .join("opencode.jsonc")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(
        by_id["opencode_config"]["display_path"],
        "~/oc-config/opencode.jsonc"
    );
    assert_eq!(
        by_id["pi_settings"]["path"],
        pi.join("settings.json").to_string_lossy().as_ref()
    );
    assert_eq!(
        by_id["pi_settings"]["display_path"],
        pi.join("settings.json").to_string_lossy().as_ref()
    );
    assert_eq!(
        by_id["antigravity.custom_models"]["display_path"],
        "~/.gemini/antigravity/custom_models.json"
    );
}

#[tokio::test]
async fn invalid_claude_desktop_metadata_keeps_the_conflict_until_repaired() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), router(&["before"])).unwrap();
    let settings = dir.path().join(".claude/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, r#"{"model":"baseline"}"#).unwrap();
    let library = dir.path().join(".claude-desktop/configLibrary");
    fs::create_dir_all(&library).unwrap();
    fs::write(library.join("_meta.json"), "{}").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();

    fs::write(library.join("_meta.json"), r#"{"appliedId":"../bad"}"#).unwrap();
    let invalid = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&invalid["result"]["disk"]["claude"]),
        json!({"changed":true,"generation":1,"keep_draft":false}),
        "{invalid}"
    );
    assert_eq!(invalid["result"]["revision"], revision, "{invalid}");

    let repaired_id = "11111111-2222-4333-8444-555555555555";
    fs::write(
        library.join("_meta.json"),
        json!({"appliedId":repaired_id,"entries":[{"id":repaired_id,"name":"Default"}]})
            .to_string(),
    )
    .unwrap();
    fs::write(
        library.join(format!("{repaired_id}.json")),
        r#"{"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"http://127.0.0.1:4100"}"#,
    )
    .unwrap();
    let repaired = server
        .ipc(&cookie, "disk_state", json!({"domains": ["claude"]}))
        .await;
    assert_eq!(
        disk_record(&repaired["result"]["disk"]["claude"]),
        json!({"changed":false,"generation":2,"keep_draft":false}),
        "{repaired}"
    );
    assert_eq!(repaired["result"]["revision"], revision + 1, "{repaired}");
}
