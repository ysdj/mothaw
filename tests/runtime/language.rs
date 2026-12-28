use super::*;

#[tokio::test]
async fn language_can_be_applied_by_one_dispatch() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let applied = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"language",
                    "type":"set_apply",
                    "payload":{"language":"en"}
                }
            }),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["revision"], 1);
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(server.dir.path().join("language.json")).unwrap()
        )
        .unwrap()["language"],
        "en"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["language"], "en");
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["language"]["dirty"],
        false
    );
}

#[tokio::test]
async fn language_preference_stages_applies_reloads_and_detects_conflict() {
    let mut server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(initial["result"]["snapshot"]["language"], "system");
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();
    let staged = server.ipc(&cookie, "dispatch", json!({"revision":revision,"action":{"domain":"language","type":"set_language","payload":{"language":"en"}}})).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let revision = staged["result"]["revision"].as_u64().unwrap();
    assert!(!server.dir.path().join("language.json").exists());
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["language"], "en");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"language"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(server.dir.path().join("language.json")).unwrap()
        )
        .unwrap()["language"],
        "en"
    );
    let revision = applied["result"]["revision"].as_u64().unwrap();
    let staged = server.ipc(&cookie, "dispatch", json!({"revision":revision,"action":{"domain":"language","type":"set","payload":{"language":"zh-Hans"}}})).await;
    let revision = staged["result"]["revision"].as_u64().unwrap();
    fs::write(
        server.dir.path().join("language.json"),
        "{\"language\":\"system\"}\n",
    )
    .unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["disk"]["language"]["changed"],
        false
    );
    let conflict = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"language"}),
        )
        .await;
    assert_eq!(conflict["error"]["code"], "revision_conflict", "{conflict}");
    let reloaded = server
        .ipc(
            &cookie,
            "reload",
            json!({"revision":revision,"domain":"language"}),
        )
        .await;
    assert_eq!(
        reloaded["result"].as_object().unwrap().len(),
        1,
        "{reloaded}"
    );
    assert!(reloaded["result"]["revision"].is_u64(), "{reloaded}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["language"]["choice"],
        "system"
    );
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    let restarted = Server::launch(dir);
    let cookie = restarted.login_cookie().await;
    let snapshot = restarted.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["language"], "system");
}

#[tokio::test]
async fn language_dispatch_reload_discards_a_pending_draft_and_uses_disk() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"language",
                    "type":"set_language",
                    "payload":{"language":"en"}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let revision = staged["result"]["revision"].as_u64().unwrap();
    fs::write(
        server.dir.path().join("language.json"),
        "{\"language\":\"zh-Hans\"}\n",
    )
    .unwrap();

    let reloaded = server
        .ipc(
            &cookie,
            "dispatch",
            json!(
                {
                    "revision":revision,
                    "action":{"domain":"language","type":"reload"}
                }
            ),
        )
        .await;
    assert_eq!(reloaded["ok"], true, "{reloaded}");
    assert_eq!(reloaded["result"].as_object().unwrap().len(), 1);
    assert_eq!(reloaded["result"]["revision"], revision + 1);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let language = &snapshot["result"]["snapshot"];
    assert_eq!(language["language"], "zh-Hans");
    assert_eq!(language["domains"]["language"]["choice"], "zh-Hans");
    assert_eq!(language["drafts"]["language"]["dirty"], false);
}

#[tokio::test]
async fn language_package_round_trip_imports_only_selected_section() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let source = Server::start(include_str!("../../config.example.yaml"));
    let cookie = source.login_cookie().await;
    let stage = source.ipc(&cookie, "dispatch", json!({"revision":0,"action":{"domain":"language","type":"set","payload":{"language":"zh-Hans"}}})).await;
    let applied = source
        .ipc(
            &cookie,
            "apply",
            json!({"revision":stage["result"]["revision"],"domain":"language"}),
        )
        .await;
    assert_eq!(applied["ok"], true);
    let cap: Value = source
        .http
        .post(format!("{}/ipc/host/file-download", source.base))
        .header("cookie", &cookie)
        .json(&json!({"purpose":"export","name":"config.json"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let exported = source
        .ipc(
            &cookie,
            "export",
            json!({"destination_token":cap["token"],"sections":["providers_models","language"]}),
        )
        .await;
    assert_eq!(exported["ok"], true, "{exported}");
    let download: Value = source
        .http
        .post(format!("{}/ipc/host/file-download", source.base))
        .header("cookie", &cookie)
        .json(&json!({"token":cap["token"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes = STANDARD.decode(download["data"].as_str().unwrap()).unwrap();
    let package: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(package["sections"]["language"]["choice"], "zh-Hans");
    let target = Server::start(include_str!("../../config.example.yaml"));
    let cookie = target.login_cookie().await;
    let upload: Value = target.http.post(format!("{}/ipc/host/file-upload",target.base)).header("cookie",&cookie)
        .json(&json!({"purpose":"import","name":"config.json","size":bytes.len(),"data":STANDARD.encode(bytes)})).send().await.unwrap().json().await.unwrap();
    let preview = target
        .ipc(
            &cookie,
            "import_preview",
            json!({"source_token":upload["token"],"revision":0}),
        )
        .await;
    assert_eq!(preview["ok"], true, "{preview}");
    let imported = target.ipc(&cookie,"import",json!({"import_plan_token":preview["result"]["import_plan_token"],"revision":0,"sections":["language"]})).await;
    assert_eq!(imported["ok"], true, "{imported}");
    let snapshot = target.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["language"], "zh-Hans");
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
        false
    );
    let applied = target
        .ipc(
            &cookie,
            "apply",
            json!({"revision":imported["result"]["revision"],"domain":"language"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(target.dir.path().join("language.json")).unwrap()
        )
        .unwrap()["language"],
        "zh-Hans"
    );
}
