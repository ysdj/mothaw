use super::*;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
};

fn config(models: &[&str]) -> String {
    let rows = models
        .iter()
        .enumerate()
        .map(|(index, name)| format!(" - model_name: {name}\n   litellm_params: {{model: openai/{name}, api_key: local, api_base: http://127.0.0.1:9/v1}}\n   model_info: {{id: a1b2c3d{index}, provider: local}}\n"))
        .collect::<String>();
    format!(
        "general_settings: {{master_key: client}}\nproviders:\n  local: {{enabled: true, api_base: 'http://127.0.0.1:9/v1', api_keys: [{{name: default, value: local}}]}}\nmodel_list:\n{rows}"
    )
}

#[tokio::test]
async fn generation_models_are_excluded_from_agent_catalogs_and_managed_codex_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc: Value = serde_yaml::from_str(&config(&[
        "MF-B-HappyWanPrime",
        "QH-D-HappyWanPrime",
        "QH-E-HappyWanPrime",
        "QH-F-HappyWanPrime",
        "QK-C-HappyWanPrime",
        "QJ-PixVerseV7",
        "wan-3.0-per-second",
        "image2.6-pro",
        "new-voice",
        "vision-chat",
        "manual-chat",
    ]))
    .unwrap();
    let rows = doc["model_list"].as_array_mut().unwrap();
    for (index, row) in rows.iter_mut().enumerate() {
        row["model_info"]["id"] = json!(format!("{index:08x}"));
    }
    rows[8]["model_info"]["output_modalities"] = json!(["audio"]);
    rows[9]["model_info"]["input_modalities"] = json!(["text", "image", "audio", "video"]);
    rows[9]["model_info"]["output_modalities"] = json!(["text"]);
    rows[9]["model_info"]["description"] = json!("支持: 视频");
    rows[9]["model_info"]["remark"] = json!("支持: 图片");
    rows[10]["model_info"]["mode"] = json!("chat");
    rows[10]["model_info"]["description"] = json!("支持: 视频");
    fs::write(
        dir.path().join("router.yaml"),
        serde_yaml::to_string(&doc).unwrap(),
    )
    .unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let catalog_path = codex.join("model-catalog.json");
    fs::write(
        codex.join("config.toml"),
        format!(
            "model_catalog_json = {:?}\n",
            catalog_path.to_string_lossy()
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let expected = ["vision-chat", "manual-chat"];
    for (path, agent, key, field) in [
        ("/codex/models", "", "models", "slug"),
        ("/v1/models?client_version=0.180.0", "", "models", "slug"),
        ("/models?client_version=0.180.0", "", "models", "slug"),
        ("/v1/models", "codex_cli_rs/0.180.0", "data", "id"),
        ("/api/model_selector/cc", "", "selector", "id"),
    ] {
        let response = server
            .http
            .get(format!("{}{path}", server.base))
            .bearer_auth("client")
            .header("user-agent", agent)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
        let listing: Value = response.json().await.unwrap();
        let names: Vec<_> = if key == "selector" {
            &listing["model_selector_config"][0]["models"]
        } else {
            &listing[key]
        }
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row[field].as_str())
        .collect();
        assert_eq!(names.len(), expected.len(), "{path}: {names:?}");
        assert!(
            names.iter().all(|name| expected.contains(name)),
            "{path}: {names:?}"
        );
    }
    let ordinary = server.catalog().await;
    assert_eq!(ordinary["data"].as_array().unwrap().len(), 11);
    for row in ordinary["data"].as_array().unwrap() {
        let name = row["id"].as_str().unwrap();
        assert_eq!(
            row["conversation"] == false,
            !expected.contains(&name),
            "{name}: {row}"
        );
    }
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            if !catalog_path.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
            let managed: Value = serde_json::from_slice(&fs::read(&catalog_path).unwrap()).unwrap();
            let names: Vec<_> = managed["models"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row["slug"].as_str())
                .collect();
            if names.len() == expected.len() && names.iter().all(|name| expected.contains(name)) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("managed Codex catalog should contain only chat models");
}

#[tokio::test]
async fn startup_refresh_with_context_hook_reports_success() {
    let server = Server::start(&config(&["model"]));
    let cookie = server.login_cookie().await;
    let run = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let reply = server
                .ipc(&cookie, "logs", json!({"tab":"scheduled-tasks"}))
                .await;
            if let Some(run) = reply["result"]["log"]["records"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["id"] == "client-model-sync"))
                .and_then(|row| row["history"].as_array())
                .and_then(|history| history.first())
                .cloned()
            {
                break run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("startup client model refresh history");
    assert_eq!(run["outcome"], "succeeded", "{run}");
    assert!(run.get("detail").is_none());
    assert!(run.get("issues").is_none());
}

#[tokio::test]
async fn external_router_document_change_reloads_the_live_catalog_and_snapshot() {
    let server = Server::start(&config(&["before"]));
    assert_eq!(server.catalog().await["data"].as_array().unwrap().len(), 1);

    fs::write(
        server.dir.path().join("router.yaml"),
        config(&["after", "also-after"]),
    )
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let listing = server.catalog().await;
            let names = listing["data"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row["id"].as_str())
                .collect::<Vec<_>>();
            if names == ["after", "also-after"] {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the running Rust process should adopt the external config edit");

    let snapshot = server
        .ipc(&server.login_cookie().await, "snapshot", json!({}))
        .await;
    let providers = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"];
    let models = providers
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|provider| provider["models"].as_array().unwrap())
        .filter_map(|model| model["model_name"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(models, ["after", "also-after"]);
}

#[tokio::test]
async fn router_document_change_without_a_new_signature_does_not_reload() {
    let server = Server::start(&config(&["before"]));
    let router = server.dir.path().join("router.yaml");
    let stamp = fs::metadata(&router).unwrap().modified().unwrap();

    // Publish both bytes and timestamp together so the watcher cannot see an interim mtime.
    let replacement = server.dir.path().join("replacement.yaml");
    fs::write(&replacement, config(&["after!"])).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    fs::rename(replacement, &router).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1_400)).await;
    assert_eq!(
        server.catalog().await["data"][0]["id"],
        "before",
        "a same-size rewrite with the old mtime is not a new document signature"
    );

    fs::write(&router, config(&["after-later"])).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if server.catalog().await["data"][0]["id"] == "after-later" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the next real signature change should still be adopted");
}

#[tokio::test]
async fn external_router_document_change_refreshes_managed_static_codex_catalog() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config(&["before"])).unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let catalog_path = codex.join("model-catalog.json");
    fs::write(
        codex.join("config.toml"),
        format!(
            "model_catalog_json = {:?}\n",
            catalog_path.to_string_lossy()
        ),
    )
    .unwrap();
    fs::write(&catalog_path, r#"{"models":[{"slug":"before"}]}"#).unwrap();
    let server = Server::launch(dir);
    assert_eq!(server.catalog().await["data"].as_array().unwrap().len(), 1);
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let body = fs::read_to_string(&catalog_path).unwrap();
            let parsed: Value = serde_json::from_str(&body).unwrap();
            if parsed["models"][0]["slug"] == "before" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    fs::write(
        server.dir.path().join("router.yaml"),
        config(&["after", "also-after"]),
    )
    .unwrap();
    let refreshed = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            let body = fs::read_to_string(&catalog_path).unwrap();
            let parsed: Value = serde_json::from_str(&body).unwrap();
            let names = parsed["models"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row["slug"].as_str())
                .collect::<Vec<_>>();
            if names == ["after", "also-after"] {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    if refreshed.is_err() {
        let tasks = server
            .ipc(
                &server.login_cookie().await,
                "logs",
                json!({"tab":"scheduled-tasks"}),
            )
            .await;
        panic!(
            "managed static Codex catalog did not refresh: {}; codex_config={}; listing={}; tasks={}",
            fs::read_to_string(&catalog_path).unwrap(),
            fs::read_to_string(codex.join("config.toml")).unwrap(),
            server.catalog().await,
            tasks
        )
    }
}

#[tokio::test]
async fn codex_legacy_catalog_pointer_is_migrated_without_leaving_dangling_files() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config(&["current"])).unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let current = codex.join("model-catalog.json");
    let legacy = codex.join("litellm-menu-model-catalog.json");
    fs::write(&legacy, r#"{"models":[{"slug":"old"}]}"#).unwrap();
    fs::write(
        codex.join("config.toml"),
        format!("model_catalog_json = {:?}\n", legacy.to_string_lossy()),
    )
    .unwrap();
    let server = Server::launch(dir);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let config = fs::read_to_string(codex.join("config.toml")).unwrap();
            if config.contains(&current.to_string_lossy().to_string()) && !legacy.exists() {
                let listing: Value = serde_json::from_slice(&fs::read(&current).unwrap()).unwrap();
                assert_eq!(listing["models"][0]["slug"], "current");
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the managed legacy pointer should migrate to the current catalog");
    drop(server);
}

#[tokio::test]
async fn codex_pointer_migration_updates_a_staged_config_draft() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config(&["live-model"])).unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let current = codex.join("model-catalog.json");
    let legacy = codex.join("litellm-menu-model-catalog.json");
    fs::write(&legacy, r#"{"models":[{"slug":"old"}]}"#).unwrap();
    fs::write(
        codex.join("config.toml"),
        format!(
            "model = \"keep-me\"\nmodel_catalog_json = {:?}\n",
            current.to_string_lossy()
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let opened = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"codex","document":"config"}),
        )
        .await;
    assert_eq!(opened["ok"], true, "{opened}");
    let staged = server
        .ipc(
            &cookie,
            "editor",
            json!({
                "editor_token":opened["result"]["editor_token"],
                "text":format!("model = \"draft-model\"\nmodel_catalog_json = {:?}\n", legacy.to_string_lossy())
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    fs::write(
        codex.join("config.toml"),
        format!(
            "model = \"keep-me\"\nmodel_catalog_json = {:?}\n",
            legacy.to_string_lossy()
        ),
    )
    .unwrap();
    fs::write(
        server.dir.path().join("router.yaml"),
        config(&["live-model", "another-live-model"]),
    )
    .unwrap();
    let migrated = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if !legacy.exists() && current.exists() {
                let reopened = server
                    .ipc(
                        &cookie,
                        "editor",
                        json!({"domain":"codex","document":"config"}),
                    )
                    .await;
                let text = reopened["result"]["text"].as_str().unwrap_or_default();
                if text.contains("draft-model")
                    && text.contains(&current.to_string_lossy().to_string())
                {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        migrated.is_ok(),
        "pointer migration should preserve other staged config edits and move the draft pointer; config={}; legacy_exists={}; current_exists={}",
        fs::read_to_string(codex.join("config.toml")).unwrap(),
        legacy.exists(),
        current.exists()
    );
    drop(server);
}

#[tokio::test]
async fn codex_missing_managed_catalog_file_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config(&["rebuilt-model"])).unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let catalog = codex.join("model-catalog.json");
    fs::write(
        codex.join("config.toml"),
        format!("model_catalog_json = {:?}\n", catalog.to_string_lossy()),
    )
    .unwrap();
    let server = Server::launch(dir);
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            if catalog.exists() {
                let value: Value = serde_json::from_slice(&fs::read(&catalog).unwrap()).unwrap();
                if value["models"][0]["slug"] == "rebuilt-model" {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a managed Codex catalog file missing on startup should be rebuilt");
    drop(server);
}

#[tokio::test]
async fn codex_documents_and_managed_catalog_use_custom_codex_home() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        config(&["custom-home-model"]),
    )
    .unwrap();
    let custom = dir.path().join("separate-codex-home");
    fs::create_dir_all(&custom).unwrap();
    let catalog = custom.join("model-catalog.json");
    fs::write(
        custom.join("config.toml"),
        format!("model_catalog_json = {:?}\n", catalog.to_string_lossy()),
    )
    .unwrap();
    fs::write(custom.join("AGENTS.md"), "custom Codex instructions").unwrap();
    let extra = vec![(
        "CODEX_HOME".to_owned(),
        custom.to_string_lossy().into_owned(),
    )];
    let server = Server::launch_with(dir, "300", &extra);
    let cookie = server.login_cookie().await;
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            if catalog.exists() {
                let listing: Value = serde_json::from_slice(&fs::read(&catalog).unwrap()).unwrap();
                if listing["models"][0]["slug"] == "custom-home-model" {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the managed catalog should be written under CODEX_HOME");
    let config_editor = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"codex","document":"config"}),
        )
        .await;
    assert_eq!(config_editor["ok"], true, "{config_editor}");
    assert!(
        config_editor["result"]["baseline"]
            .as_str()
            .unwrap()
            .contains(&catalog.to_string_lossy().to_string())
    );
    let agents_editor = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"clients","document":"codex_agents"}),
        )
        .await;
    assert_eq!(agents_editor["ok"], true, "{agents_editor}");
    assert_eq!(
        agents_editor["result"]["baseline"],
        "custom Codex instructions"
    );
    drop(server);
}

#[tokio::test]
async fn codex_current_catalog_removes_retired_orphan() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config(&["current"])).unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let config_path = codex.join("config.toml");
    let current = codex.join("model-catalog.json");
    fs::write(
        &config_path,
        format!("model_catalog_json = {:?}\n", current.to_string_lossy()),
    )
    .unwrap();
    let orphan = codex.join("young-router-model-catalog.json");
    fs::write(&orphan, r#"{"models":[]}"#).unwrap();
    let server = Server::launch(dir);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while orphan.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("an orphaned retired catalog should be removed");
    assert_eq!(
        fs::read_to_string(config_path).unwrap(),
        format!("model_catalog_json = {:?}\n", current.to_string_lossy())
    );
    assert!(current.exists());
    drop(server);
}

#[tokio::test]
async fn codex_dangling_managed_pointer_is_dropped_when_router_has_no_models() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        "general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n",
    )
    .unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let catalog = codex.join("model-catalog.json");
    fs::write(
        codex.join("config.toml"),
        format!("model_catalog_json = {:?}\n", catalog.to_string_lossy()),
    )
    .unwrap();
    let server = Server::launch(dir);
    assert!(
        server.catalog().await["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            let config = fs::read_to_string(codex.join("config.toml")).unwrap();
            if !config.contains("model_catalog_json") && !catalog.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a dangling managed pointer should be removed while the router has no models");
    drop(server);
}

#[tokio::test]
async fn codex_foreign_catalog_pointer_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config(&["current"])).unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let foreign = dir.path().join("my-catalog.json");
    let config_path = codex.join("config.toml");
    fs::write(
        &config_path,
        format!("model_catalog_json = {:?}\n", foreign.to_string_lossy()),
    )
    .unwrap();
    let before = fs::read(&config_path).unwrap();
    let server = Server::launch(dir);
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    assert_eq!(fs::read(config_path).unwrap(), before);
    assert!(!codex.join("model-catalog.json").exists());
    drop(server);
}

#[tokio::test]
async fn external_runtime_settings_change_reloads_the_live_snapshot() {
    let server = Server::start(&config(&["stable"]));
    let cookie = server.login_cookie().await;
    let settings = server.dir.path().join("runtime-settings.env");
    fs::write(&settings, "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=4\n").unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
            if snapshot["result"]["snapshot"]["domains"]["runtime"]["values"]["YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS"] == "4" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the running Rust process should adopt an external runtime settings edit");
}

#[tokio::test]
async fn antigravity_native_stream_uses_gateway_once_and_wraps_terminal_event() {
    use axum::{Router, http::HeaderMap, routing::post};
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let router=Router::new().route("/v1/chat/completions",post({let calls=calls.clone();move |headers:HeaderMap,axum::Json(body):axum::Json<Value>|{
        let calls=calls.clone();async move {
            calls.lock().unwrap().push((headers.get("authorization").is_some_and(|v|v=="Bearer local"),body["model"]=="demo",body["stream"]==true));
            let start=json!({"id":"turn","model":"demo","choices":[{"index":0,"delta":{"role":"assistant","content":"answer"},"finish_reason":null}]});
            let end=json!({"id":"turn","model":"demo","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
            ([("content-type","text/event-stream")],format!("data: {start}\n\ndata: {end}\n\ndata: [DONE]\n\n"))
        }
    }}));
    let upstream = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        config(&["demo"]).replace("127.0.0.1:9", &address.to_string()),
    )
    .unwrap();
    let data = dir.path().join(".gemini/antigravity");
    fs::create_dir_all(&data).unwrap();
    let marker = data.join("native_catalog.on");
    fs::write(&marker, "1\n").unwrap();
    let server = Server::launch_with(dir, "300", &[]);
    let url = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let raw = fs::read_to_string(&marker).unwrap();
            if raw.starts_with(&server.proxy_base) {
                break raw.trim().to_owned();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let res=server.http.post(format!("{url}/v1internal:streamGenerateContent?alt=sse")).bearer_auth("fixture").json(&json!({"model":"MODEL_PLACEHOLDER_M100","request":{"contents":[{"role":"user","parts":[{"text":"test"}]}]}})).send().await.unwrap();
    assert_eq!(res.status(), 200);
    let text = res.text().await.unwrap();
    let events: Vec<Value> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| serde_json::from_str(d).unwrap())
        .collect();
    assert!(
        events
            .iter()
            .any(|v| v["response"]["candidates"][0]["content"]["parts"][0]["text"] == "answer")
    );
    assert_eq!(
        events
            .iter()
            .filter(|v| v["response"]["candidates"][0]["finishReason"] == "STOP")
            .count(),
        1
    );
    assert_eq!(*calls.lock().unwrap(), [(true, true, true)]);
    upstream.abort();
}

#[tokio::test]
async fn antigravity_native_tool_results_reach_chat_upstream_with_matching_ids() {
    use axum::{Router, http::HeaderMap, routing::post};
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |_: HeaderMap, axum::Json(body): axum::Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(body);
                let first = json!({"choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"id":"call_run_command","type":"function","function":{"name":"run_command","arguments":"{\"CommandLine\":\"pwd\"}"}},
                    {"index":1,"id":"call_date","type":"function","function":{"name":"date","arguments":"{}"}}
                ]}}]});
                let second = json!({"choices":[{"index":0,"delta":{"content":"Workspace confirmed."},"finish_reason":"stop"}],"usage":{"prompt_tokens":42,"completion_tokens":5,"total_tokens":47}});
                ([( "content-type","text/event-stream" )], format!("data: {first}\n\ndata: {second}\n\ndata: [DONE]\n\n"))
            }
        }),
    );
    let upstream = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        config(&["demo"]).replace("127.0.0.1:9", &address.to_string()),
    )
    .unwrap();
    let data = dir.path().join(".gemini/antigravity");
    fs::create_dir_all(&data).unwrap();
    let marker = data.join("native_catalog.on");
    fs::write(&marker, "1\n").unwrap();
    let server = Server::launch_with(dir, "300", &[]);
    let url = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(raw) = fs::read_to_string(&marker)
                && raw.starts_with(&server.proxy_base)
            {
                break raw.trim().to_owned();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let call_id = "c4ca20a0-4f68-4a0a-8541-d6a2e633e63a";
    let date_id = "0e5b04e1-0ba9-4db5-96c3-b2bbfe25c372";
    let response = server
        .http
        .post(format!("{url}/v1internal:streamGenerateContent?alt=sse"))
        .bearer_auth("fixture")
        .json(&json!({
            "model":"MODEL_PLACEHOLDER_M100",
            "request":{
                "systemInstruction":{"parts":[{"text":"Use shell tools when needed."}]},
                "tools":[{"functionDeclarations":[
                    {"name":"run_command","parameters":{"type":"OBJECT","properties":{"CommandLine":{"type":"STRING"}},"required":["CommandLine"]}},
                    {"name":"date","parameters":{"type":"OBJECT","properties":{}}}
                ]}],
                "contents":[
                    {"role":"user","parts":[{"text":"Check the workspace, then answer."}]},
                    {"role":"model","parts":[
                        {"functionCall":{"id":call_id,"name":"run_command","args":{"CommandLine":"pwd"}},"thoughtSignature":"fixture"},
                        {"functionCall":{"id":date_id,"name":"date","args":{}}}
                    ]},
                    {"role":"model","parts":[
                        {"functionResponse":{"id":call_id,"name":"run_command","response":{"output":"/Users/mba/www"}}},
                        {"functionResponse":{"id":date_id,"name":"date","response":{"output":"Sat Jan  2 19:48:37 CST 2027"}}}
                    ]}
                ]
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let frames = response.text().await.unwrap();
    assert!(frames.contains("Workspace confirmed."), "{frames}");
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["model"], "demo");
    assert_eq!(calls[0]["stream"], true);
    assert_eq!(
        calls[0]["messages"][0],
        json!({"role":"system","content":"Use shell tools when needed."})
    );
    assert_eq!(
        calls[0]["messages"][1],
        json!({"role":"user","content":"Check the workspace, then answer."})
    );
    assert_eq!(
        calls[0]["messages"][2],
        json!({"role":"assistant","content":null,"tool_calls":[
            {"id":call_id,"type":"function","function":{"name":"run_command","arguments":"{\"CommandLine\": \"pwd\"}"}},
            {"id":date_id,"type":"function","function":{"name":"date","arguments":"{}"}}
        ]})
    );
    assert_eq!(
        calls[0]["messages"].as_array().unwrap()[3..],
        [
            json!({"role":"tool","tool_call_id":call_id,"content":"{\"output\": \"/Users/mba/www\"}"}),
            json!({"role":"tool","tool_call_id":date_id,"content":"{\"output\": \"Sat Jan  2 19:48:37 CST 2027\"}"})
        ]
    );
    drop(calls);
    upstream.abort();
}

#[derive(Clone, Debug)]
struct OfficialRequest {
    method: String,
    uri: String,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

async fn official_antigravity_fixture() -> (
    Server,
    String,
    Arc<Mutex<Vec<OfficialRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    use axum::{Router, body::Bytes, extract::Request, response::IntoResponse, routing::any};
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let router = Router::new().fallback(any(move |request: Request| async move {
        let seen = seen.clone();
        let method = request.method().to_string();
        let uri = request.uri().to_string();
        let headers = request.headers().clone();
        let body = axum::body::to_bytes(request.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec();
        let body_for_reply = body.clone();
        seen.lock().unwrap().push(OfficialRequest {
            method,
            uri: uri.clone(),
            headers,
            body,
        });
        if uri.contains("force=error") {
            return (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                [("content-type", "application/json"), ("retry-after", "17")],
                body_for_reply,
            )
                .into_response();
        }
        if uri.starts_with("/v1internal:fetchAvailableModels") {
            return (
                [("content-type", "application/json")],
                json!({"response":{"models":{"official-model":{"model":"official-model"},"custom-demo":{"model":"official-conflict"}},"groupedModels":{"official":{"displayName":"Official"}},"agentModelSorts":[{"groups":[{"modelIds":["official-model","custom-demo"]}]}]}}).to_string(),
            )
                .into_response();
        }
        let stream = async_stream::stream! {
            yield Ok::<_, std::io::Error>(Bytes::from_static(b"data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"official answer\"}]},\"finishReason\":\"STOP\"}]}}\n\n"));
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            yield Ok::<_, std::io::Error>(Bytes::from_static(b"data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"after first frame\"}]}}]}}\n\n"));
        };
        (
            [("content-type", "text/event-stream; charset=utf-8")],
            axum::body::Body::from_stream(stream),
        )
            .into_response()
    }));
    let upstream = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        config(&["demo"]).replace("127.0.0.1:9", &address.to_string()),
    )
    .unwrap();
    let data = dir.path().join(".gemini/antigravity");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("native_catalog.on"), "1\n").unwrap();
    let marker = data.join("native_catalog.on");
    let server = Server::launch_with(
        dir,
        "300",
        &[(
            "YOUNG_ROUTER_ANTIGRAVITY_GOOGLE_BASE_URL".into(),
            format!("http://{address}"),
        )],
    );
    let url = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let raw = fs::read_to_string(&marker).unwrap();
            if raw.starts_with(&server.proxy_base) {
                break raw.trim().to_owned();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    (server, url, requests, upstream)
}

#[tokio::test]
async fn antigravity_native_official_requests_pass_through_without_local_rewriting() {
    let (server, url, requests, upstream) = official_antigravity_fixture().await;
    let mut official = server
        .http
        .post(format!(
            "{url}/v1internal:streamGenerateContent?alt=sse&trace=original"
        ))
        .header("authorization", "Bearer fixture-oauth")
        .header("cookie", "fixture=companion")
        .header("user-agent", "Antigravity fixture")
        .header("x-goog-api-client", "fixture-client")
        .header("x-goog-user-project", "fixture-project")
        .header("x-cloudaicompanion-trace-id", "fixture-trace")
        .json(&json!({"model":"gemini-helium-high","request":{"contents":[{"role":"user","parts":[{"text":"fixture prompt"}]}]}}))
        .send()
        .await
        .unwrap();
    assert_eq!(official.status(), 200);
    assert_eq!(
        official.headers().get("content-type").unwrap(),
        "text/event-stream; charset=utf-8"
    );
    let first = tokio::time::timeout(std::time::Duration::from_millis(700), official.chunk())
        .await
        .expect("the first official frame should not wait for the complete stream")
        .unwrap()
        .unwrap();
    assert!(
        std::str::from_utf8(&first)
            .unwrap()
            .contains("official answer")
    );
    let rest = official.text().await.unwrap();
    assert!(rest.contains("after first frame"));

    for (path, model) in [
        (
            "v1internal:streamGenerateContent?alt=sse",
            "gemini-helium-high",
        ),
        (
            "v1beta/models/gemini-helium-high:streamGenerateContent?alt=sse",
            "gemini-helium-high",
        ),
        (
            "v1beta/models/gemini-2.5-pro:generateContent?alt=json",
            "gemini-2.5-pro",
        ),
    ] {
        let response = server
            .http
            .post(format!("{url}/{path}"))
            .bearer_auth("fixture-oauth")
            .json(&json!({"model":model,"request":{"contents":[]}}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
        assert!(response.text().await.unwrap().contains("official answer"));
    }
    let counts = server
        .http
        .post(format!("{url}/v1internal:countTokens"))
        .bearer_auth("fixture-oauth")
        .json(&json!({"model":"gemini-helium-high","request":{"contents":[]}}))
        .send()
        .await
        .unwrap();
    assert_eq!(counts.status(), 200);
    assert!(counts.text().await.unwrap().contains("official answer"));

    let failure = server
        .http
        .post(format!(
            "{url}/v1internal:streamGenerateContent?alt=sse&force=error&original=query"
        ))
        .header("authorization", "Bearer fixture-oauth")
        .json(&json!({"model":"gemini-helium-high"}))
        .send()
        .await
        .unwrap();
    assert_eq!(failure.status(), 429);
    assert_eq!(failure.headers().get("retry-after").unwrap(), "17");
    assert_eq!(
        failure.text().await.unwrap(),
        "{\"model\":\"gemini-helium-high\"}"
    );

    let catalog = server
        .http
        .post(format!("{url}/v1internal:fetchAvailableModels?alt=json"))
        .bearer_auth("fixture-oauth")
        .json(&json!({"metadata":"fixture"}))
        .send()
        .await
        .unwrap();
    assert_eq!(catalog.status(), 200);
    let catalog: Value = catalog.json().await.unwrap();
    assert!(catalog["models"]["official-model"].is_object());
    assert!(catalog["models"]["custom-demo"].is_object());
    assert_eq!(
        catalog["models"]["custom-demo"]["model"],
        "MODEL_PLACEHOLDER_M100"
    );
    let groups = catalog["agentModelSorts"][0]["groups"][0]["modelIds"]
        .as_array()
        .unwrap();
    assert!(groups.contains(&json!("official-model")));
    assert!(groups.contains(&json!("custom-demo")));

    let calls = requests.lock().unwrap().clone();
    assert_eq!(calls.len(), 7);
    let first = &calls[0];
    assert_eq!(first.method, "POST");
    assert_eq!(
        first.uri,
        "/v1internal:streamGenerateContent?alt=sse&trace=original"
    );
    assert_eq!(first.headers["authorization"], "Bearer fixture-oauth");
    assert_eq!(first.headers["cookie"], "fixture=companion");
    assert_eq!(first.headers["user-agent"], "Antigravity fixture");
    assert_eq!(first.headers["x-goog-api-client"], "fixture-client");
    assert_eq!(first.headers["x-goog-user-project"], "fixture-project");
    assert_eq!(
        first.headers["x-cloudaicompanion-trace-id"],
        "fixture-trace"
    );
    assert_eq!(first.headers["content-type"], "application/json");
    let first_body: Value = serde_json::from_slice(&first.body).unwrap();
    assert_eq!(first_body["model"], "gemini-helium-high");
    assert_eq!(first_body["request"]["model"], Value::Null);
    assert_eq!(
        calls[3].uri,
        "/v1beta/models/gemini-2.5-pro:generateContent?alt=json"
    );
    let generate_body: Value = serde_json::from_slice(&calls[3].body).unwrap();
    assert_eq!(generate_body["model"], "gemini-2.5-pro");
    assert_eq!(generate_body["request"]["model"], Value::Null);
    assert_eq!(calls[4].uri, "/v1internal:countTokens");
    assert_eq!(
        calls[5].uri,
        "/v1internal:streamGenerateContent?alt=sse&force=error&original=query"
    );
    assert_eq!(calls[5].body, br#"{"model":"gemini-helium-high"}"#);
    assert_eq!(calls[6].uri, "/v1internal:fetchAvailableModels?alt=json");
    assert_eq!(calls[6].body, br#"{"metadata":"fixture"}"#);
    upstream.abort();
}

#[tokio::test]
async fn external_router_change_refreshes_enabled_antigravity_native_catalog() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config(&["before"])).unwrap();
    let antigravity = dir.path().join(".gemini/antigravity");
    fs::create_dir_all(&antigravity).unwrap();
    fs::write(antigravity.join("native_catalog.on"), "1\n").unwrap();
    let path = antigravity.join("custom_models.json");
    fs::write(&path, r#"{"models":[]}"#).unwrap();
    let server = Server::launch_with(dir, "300", &[]);
    let model_ids = || async {
        let raw = fs::read_to_string(&path).unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        value["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["youngRouter"] == true)
            .filter_map(|row| row["youngRouterModelId"].as_str())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if model_ids().await == ["before"] {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("startup should project the enabled native catalog");
    let marker = fs::read_to_string(antigravity.join("native_catalog.on")).unwrap();
    let endpoint = marker.trim();
    assert!(endpoint.starts_with(&format!("{}/antigravity/", server.proxy_base)));
    let count = |text: String, metadata: String| async move {
        reqwest::Client::new().post(format!("{endpoint}/v1internal:countTokens"))
            .json(&json!({"model":"MODEL_PLACEHOLDER_M100","project":metadata,"request":{"contents":[{"role":"user","parts":[{"text":text}]}]}}))
            .send().await.unwrap().json::<Value>().await.unwrap()["totalTokens"].as_u64().unwrap()
    };
    let small = count("test".into(), String::new()).await;
    assert!(small > 0);
    assert_eq!(small, count("test".into(), "irrelevant".repeat(128)).await);
    assert!(count("longer input ".repeat(100), String::new()).await > small);
    assert!(!antigravity.join("native_catalog.port").exists());
    let catalog = || async {
        server
            .http
            .post(format!("{endpoint}/v1internal:fetchAvailableModels"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    assert_eq!(
        catalog().await["models"]["custom-before"]["model"],
        "MODEL_PLACEHOLDER_M100"
    );
    assert_eq!(
        server
            .http
            .post(format!(
                "{}/antigravity/wrong/v1internal:fetchAvailableModels",
                server.proxy_base
            ))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    fs::write(
        server.dir.path().join("router.yaml"),
        config(&["after", "also-after"]),
    )
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            if model_ids().await == ["after", "also-after"] {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("external edits should refresh Antigravity's native catalog");
    let changed = catalog().await;
    assert!(changed["models"]["custom-before"].is_null());
    assert!(changed["models"]["custom-after"].is_object());
    fs::write(
        server.dir.path().join("router.yaml"),
        config(&[]).replace("model_list:\n", "model_list: []\n"),
    )
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            if model_ids().await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("an empty live catalog should retire stale generated Antigravity rows");
}

#[tokio::test]
async fn antigravity_managed_gateway_tracks_overflow_and_an_answered_empty_catalog() {
    let server = Server::start(&config(&["alpha", "beta"]));
    let cookie = server.login_cookie().await;
    let enabled = server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"antigravity","type":"antigravity.api.set","payload":{"enabled":true}}})).await;
    assert_eq!(enabled["ok"], true, "{enabled}");
    let path = server.dir.path().join(".gemini/config/config.json");
    let saved = fs::read(&path).unwrap();
    let original: Value = serde_json::from_slice(&saved).unwrap();
    let initial_default = original["models"]["defaultModelId"]
        .as_str()
        .expect("enabling the managed gateway selects a catalog model")
        .to_owned();
    let beta_catalog: Value = server
        .http
        .get(format!("{}/models?format=antigravity", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let beta_rows = beta_catalog["list"].as_array().unwrap();
    let beta_default = beta_rows
        .iter()
        .find(|row| {
            row["displayName"]
                .as_str()
                .is_some_and(|name| name.starts_with("beta"))
        })
        .and_then(|row| row["modelId"].as_str())
        .unwrap()
        .to_owned();
    let config_path = server.dir.path().join("router.yaml");
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;

    let mut names = vec![String::from("alpha")];
    names.extend((0..34).map(|i| format!("entry-{i:02}")));
    let with_context = |names: &[String]| {
        let rows = names
            .iter()
            .enumerate()
            .map(|(index, name)| format!(" - model_name: {name}\n   litellm_params: {{model: openai/{name}, api_key: local, api_base: http://127.0.0.1:9/v1}}\n   model_info: {{id: {index:08x}, provider: local, max_input_tokens: 200000}}\n"))
            .collect::<String>();
        format!(
            "general_settings: {{master_key: client}}\nproviders:\n  local: {{enabled: true, api_base: 'http://127.0.0.1:9/v1', api_keys: [{{name: default, value: local}}]}}\nmodel_list:\n{rows}"
        )
    };
    let large = with_context(&names);
    for (raw, expected, count) in [
        (large, initial_default, 35),
        (
            with_context(&[String::from("beta"), String::from("gamma")]),
            beta_default,
            0,
        ),
        (
            config(&[]).replace("model_list:\n", "model_list: []\n"),
            String::new(),
            0,
        ),
    ] {
        fs::write(&config_path, raw).unwrap();
        let observed = tokio::time::timeout(std::time::Duration::from_secs(6), async {
            loop {
                let state = server.ipc(&cookie, "snapshot", json!({})).await;
                let snapshot = &state["result"]["snapshot"];
                let view = &snapshot["domains"]["antigravity"];
                if view["default_model"] == expected && view["gateway_catalog_overflow"] == count {
                    assert_eq!(view["api_mode"], "gateway");
                    assert_eq!(snapshot["drafts"]["antigravity"]["dirty"], false);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            }
        })
        .await;
        if observed.is_err() {
            let state = server.ipc(&cookie, "snapshot", json!({})).await;
            let tasks = server
                .ipc(&cookie, "logs", json!({"tab":"scheduled-tasks"}))
                .await;
            panic!(
                "expected default {expected:?} with overflow {count}, service={}, antigravity={}, tasks={}, disk={}, catalog={}",
                state["result"]["snapshot"]["service"],
                state["result"]["snapshot"]["domains"]["antigravity"],
                tasks,
                fs::read_to_string(&path).unwrap(),
                server.catalog().await
            );
        }
        let bytes = fs::read(&path).unwrap();
        let data: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["gateway"], original["gateway"]);
        assert_eq!(
            data["models"]["listSource"],
            original["models"]["listSource"]
        );
        if expected.is_empty() {
            assert!(data["models"].get("defaultModelId").is_none());
        } else {
            assert_eq!(data["models"]["defaultModelId"], expected);
        }
    }
}

#[tokio::test]
async fn external_router_change_repairs_managed_antigravity_gateway_default() {
    let server = Server::start(&config(&["before"]));
    let path = server.dir.path().join(".gemini/config/config.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let gateway = serde_json::json!({
        "gateway": {
            "enabled": true,
            "url": server.proxy_base,
            "apiKey": "client",
            "wireProtocol": "openai"
        },
        "models": {
            "defaultModelId": "before",
            "listSource": format!("{}/v1/models?format=antigravity", server.proxy_base)
        }
    });
    fs::write(&path, serde_json::to_vec_pretty(&gateway).unwrap()).unwrap();
    fs::write(server.dir.path().join("router.yaml"), config(&["after"])).unwrap();
    let cookie = server.login_cookie().await;
    let repaired = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            if value["models"]["defaultModelId"] == "after" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    let state = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(
        repaired.is_ok(),
        "the managed gateway default should remain a model in the live catalog, config was {}, snapshot was {}",
        fs::read_to_string(&path).unwrap(),
        state
    );
    assert_eq!(state["ok"], true, "{state}");
}

#[tokio::test]
async fn external_router_change_waits_for_an_open_draft_to_be_applied_or_discarded() {
    let server = Server::start(&config(&["before"]));
    let cookie = server.login_cookie().await;
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"runtime",
                    "type":"patch",
                    "payload":{"values":{"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS":"9"}}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    fs::write(server.dir.path().join("router.yaml"), config(&["external"])).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
    assert_eq!(server.catalog().await["data"][0]["id"], "before");
    let partial = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let reply = server
                .ipc(&cookie, "logs", json!({"tab":"scheduled-tasks"}))
                .await;
            if let Some(run) = reply["result"]["log"]["records"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["id"] == "client-model-sync"))
                .and_then(|row| row["history"].as_array())
                .and_then(|history| history.first())
                .filter(|run| run["outcome"] == "partial")
                .cloned()
            {
                return run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("blocked client model refresh report");
    assert!(partial.get("detail").is_none());
    assert_eq!(partial["issues"].as_array().unwrap().len(), 1);
    assert_eq!(partial["issues"][0]["phase"], "adopt_external_routes");
    assert_eq!(partial["issues"][0]["code"], "unapplied_changes");
    let discard = server
        .ipc(&cookie, "apply", json!({"domain":"runtime","revision":1}))
        .await;
    assert_eq!(discard["ok"], true, "{discard}");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if server.catalog().await["data"][0]["id"] == "external" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("external config adoption should resume after draft discard");
}

fn claude_route(name: &str, window: u64) -> String {
    config(&[name]).replace(
        "provider: local}",
        &format!("provider: local, max_input_tokens: {window}}}"),
    )
}

async fn wait_for_claude_picker(path: &std::path::Path, id: &str, tier: &str) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            let settings: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            let row = &settings["modelPicker"]["options"][0];
            if row["model"] == id && row["behavesAs"] == tier {
                break settings;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected picker {id} with {tier}, got {}",
            fs::read_to_string(path).unwrap()
        )
    })
}

#[tokio::test]
async fn enabled_claude_code_picker_refreshes_from_live_routes_and_preserves_settings() {
    let dir = tempfile::tempdir().unwrap();
    let router = dir.path().join("router.yaml");
    fs::write(&router, claude_route("before", 200_000)).unwrap();
    let path = dir.path().join(".claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let settings = json!({"modelPicker":{"replaceBuiltInOptions":true,"options":[]},"modelSettings":{"before":{"effortLevel":"high","autoCompactWindow":125000}},"env":{"CUSTOM":"preserve-me"}});
    fs::write(&path, settings.to_string()).unwrap();
    let server = Server::launch(dir);
    let first_id = "claude-mythos-6db7d8";
    let initial = wait_for_claude_picker(&path, first_id, "claude-sonnet-4-6").await;
    assert_eq!(
        initial["modelSettings"][first_id],
        settings["modelSettings"]["before"]
    );
    let snapshot = server
        .ipc(&server.login_cookie().await, "snapshot", json!({}))
        .await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["clients"]["claudeCode"]["model_list_enabled"],
        true
    );
    fs::write(&router, claude_route("before", 300_000)).unwrap();
    let widened = wait_for_claude_picker(&path, first_id, "claude-opus-4-8").await;
    assert_eq!(
        widened["modelSettings"][first_id],
        settings["modelSettings"]["before"]
    );
    fs::write(&router, config(&["after"])).unwrap();
    let updated = wait_for_claude_picker(&path, "claude-mythos-f39592", "claude-opus-4-8").await;
    assert_eq!(
        updated["modelPicker"]["options"].as_array().unwrap().len(),
        1
    );
    assert_eq!(updated["modelPicker"]["options"][0]["label"], "after");
    assert_eq!(updated["env"]["CUSTOM"], "preserve-me");
    assert_eq!(
        updated["modelSettings"]["claude-mythos-f39592"]["autoCompactWindow"],
        500_000
    );
}

#[tokio::test]
async fn claude_code_picker_repairs_the_session_window_and_retires_only_unowned_aliases() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        claude_route("deepseek-v4.1-flash", 1_000_000),
    )
    .unwrap();
    let path = dir.path().join(".claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let base = "claude-mythos-eb1394";
    let id = "claude-mythos-eb1394[1m]";
    let settings = json!({
        "model":"claude-mythos-dead01",
        "env":{"ANTHROPIC_MODEL":"claude-fable-dead02"},
        "modelPicker":{"replaceBuiltInOptions":true,"options":[{"model":base,"label":"My label"}]},
        "modelSettings":{
            (base):{"autoCompactWindow":200000,"effortLevel":"high"},
            (id):{"autoCompactWindow":1000000},
            "deepseek-v4.1-flash":{"autoCompactWindow":"auto"},
            "claude-fable-eb1394":{"autoCompactWindow":200000},
            "claude-mythos-dead01":{"autoCompactWindow":400000},
            "claude-fable-dead02":{"autoCompactWindow":300000},
            "claude-mythos-dead03":{"autoCompactWindow":200000,"effortLevel":"medium"},
            "claude-mythos-dead04[1M]":{"autoCompactWindow":1000000},
            "claude-fable-dead05":{"autoCompactWindow":"auto"},
            "typed-by-user":{"autoCompactWindow":250000}
        }
    });
    fs::write(&path, settings.to_string()).unwrap();
    let _server = Server::launch(dir);
    let refreshed = wait_for_claude_picker(&path, id, "claude-opus-5-5").await;
    let entries = &refreshed["modelSettings"];
    assert_eq!(entries[base]["autoCompactWindow"], 1_000_000);
    assert_eq!(entries[base]["effortLevel"], "high");
    assert_eq!(entries[id]["autoCompactWindow"], 1_000_000);
    assert_eq!(refreshed["modelPicker"]["options"][0]["label"], "My label");
    for removed in [
        "deepseek-v4.1-flash",
        "claude-mythos-dead04[1M]",
        "claude-fable-dead05",
    ] {
        assert!(entries.get(removed).is_none(), "{removed}");
    }
    for kept in [
        "claude-mythos-dead01",
        "claude-fable-dead02",
        "claude-mythos-dead03",
        "typed-by-user",
        "claude-fable-eb1394",
    ] {
        assert_eq!(entries[kept], settings["modelSettings"][kept], "{kept}");
    }
}

#[tokio::test]
async fn claude_code_picker_moves_local_launch_and_preserves_a_custom_row_window() {
    let dir = tempfile::tempdir().unwrap();
    let router = dir.path().join("router.yaml");
    fs::write(&router, config(&["before"])).unwrap();
    let path = dir.path().join(".claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut settings = json!({
        "modelPicker":{"replaceBuiltInOptions":true,"options":[]},
        "model":"gemini-3.8-flash",
        "env":{"ANTHROPIC_MODEL":"gemini-3.8-flash"},
        "modelSettings":{"gemini-3.8-flash":{"autoCompactWindow":500000,"effortLevel":"high"}}
    });
    fs::write(&path, settings.to_string()).unwrap();
    let server = Server::launch(dir);
    settings = wait_for_claude_picker(&path, "claude-mythos-6db7d8", "claude-opus-4-8").await;
    settings["env"]["ANTHROPIC_BASE_URL"] = json!(server.proxy_base);
    fs::write(&path, settings.to_string()).unwrap();
    fs::write(&router, claude_route("gemini-3.8-flash", 1_048_576)).unwrap();
    let id = "claude-mythos-319034[1m]";
    let refreshed = wait_for_claude_picker(&path, id, "claude-opus-5-5").await;
    assert_eq!(refreshed["model"], id);
    assert_eq!(refreshed["env"]["ANTHROPIC_MODEL"], id);
    let entries = &refreshed["modelSettings"];
    assert_eq!(entries[id], settings["modelSettings"]["gemini-3.8-flash"]);
    assert_eq!(entries["gemini-3.8-flash"], entries[id]);
    assert_eq!(
        entries["claude-mythos-319034"]["autoCompactWindow"],
        1_000_000
    );
    assert!(entries.get("claude-mythos-6db7d8").is_none());
}

#[tokio::test]
async fn disabled_claude_code_picker_is_not_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config(&["route"])).unwrap();
    let settings_dir = dir.path().join(".claude");
    fs::create_dir_all(&settings_dir).unwrap();
    let settings_path = settings_dir.join("settings.json");
    let original = json!({"modelPicker":{"replaceBuiltInOptions":false,"options":[{"model":"custom"}]},"env":{"CUSTOM":"keep"}});
    fs::write(&settings_path, original.to_string()).unwrap();
    let server = Server::launch(dir);
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let saved: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
    assert_eq!(saved, original);
    let snapshot = server
        .ipc(&server.login_cookie().await, "snapshot", json!({}))
        .await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["claude"]["clients"]["claudeCode"]["model_list_enabled"],
        false
    );
}

#[tokio::test]
async fn codex_catalog_uses_requesting_release_profiles_without_an_installed_client() {
    let budget = json!({
        "instructions": "Verify the result.",
        "deadline_template": "Finish by {{ deadline }}.",
        "budget_seconds": 3600
    });
    let stock = json!({
        "models": [{
            "slug": "gpt-6.3-astra",
            "display_name": "GPT-6.3-Astra",
            "priority": 1,
            "visibility": "list",
            "supported_reasoning_levels": [
                {"effort": "low", "description": "Low"},
                {"effort": "persistent", "description": "Persistent"}
            ],
            "default_reasoning_level": "low",
            "model_messages": {
                "instructions_template": "Stock prompt",
                "persistent_turn_budget": budget
            }
        }]
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_by_server = seen.clone();
    let release = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0_u8; 4096];
        let read = stream.read(&mut request).unwrap();
        let request = String::from_utf8_lossy(&request[..read]).into_owned();
        seen_by_server
            .lock()
            .unwrap()
            .push(request.lines().next().unwrap_or_default().to_owned());
        let body = stock.to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let server = Server::start_with_env(
        &config(&["gpt-6.3-astra"]),
        &[
            ("PATH".into(), "/missing/young-router-test-path".into()),
            (
                "YOUNG_ROUTER_CODEX_EXECUTABLE".into(),
                "/missing/young-router-test-codex".into(),
            ),
            (
                "YOUNG_ROUTER_CODEX_RELEASE_CATALOG_BASE_URL".into(),
                format!("http://{address}"),
            ),
        ],
    );
    let response = server
        .http
        .get(format!(
            "{}/codex/models?client_version=0.177.4",
            server.base
        ))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let raw = response.text().await.unwrap();
    assert!(
        !raw.contains("\n  "),
        "a versioned client request gets the compact wire body"
    );
    let catalog: Value = serde_json::from_str(&raw).unwrap();
    let [model] = catalog["models"].as_array().unwrap().as_slice() else {
        panic!("expected one model: {catalog}");
    };
    assert_eq!(
        model["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|level| level["effort"].as_str())
            .collect::<Vec<_>>(),
        ["low", "persistent"]
    );
    assert_eq!(model["default_reasoning_level"], "low");
    assert_eq!(
        model["model_messages"],
        json!({
            "instructions_template": "Stock prompt",
            "persistent_turn_budget": budget
        })
    );
    release.join().unwrap();
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["GET /rust-v0.177.4/codex-rs/models-manager/models.json HTTP/1.1"]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn codex_catalog_does_not_downgrade_a_managed_native_profile_when_the_client_read_fails() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config(&["gpt-6.3-astra"])).unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    fs::write(
        codex.join("model-catalog.json"),
        json!({
            "models": [{
                "slug": "gpt-6.3-astra",
                "model_messages": {"instructions_template": "Installed client prompt"}
            }]
        })
        .to_string(),
    )
    .unwrap();
    let binary = dir.path().join("fake-codex");
    fs::write(&binary, "#!/bin/sh\nprintf '%s' '{\"models\":[]}'\n").unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let server = Server::launch_with(
        dir,
        "300",
        &[
            ("PATH".into(), "/missing/young-router-test-path".into()),
            (
                "YOUNG_ROUTER_CODEX_EXECUTABLE".into(),
                binary.to_string_lossy().into_owned(),
            ),
            (
                "YOUNG_ROUTER_CODEX_RELEASE_CATALOG_BASE_URL".into(),
                "http://127.0.0.1:9".into(),
            ),
        ],
    );
    for query in ["?client_version=0.177.4", ""] {
        let response = server
            .http
            .get(format!("{}/codex/models{query}", server.base))
            .bearer_auth("client")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(
            response.headers()["content-type"],
            "application/json; charset=utf-8"
        );
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":{
                "code":"catalog_unavailable",
                "message":"No exposed model is catalogued yet"
            }})
        );
    }

    fs::write(
        &binary,
        r#"#!/bin/sh
printf '%s' '{"models":[{"slug":"gpt-6.3-astra","supported_reasoning_levels":[{"effort":"low"},{"effort":"persistent"}],"model_messages":{"instructions_template":"Recovered client prompt"}}]}'
"#,
    )
    .unwrap();
    let recovered = tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            let response = server
                .http
                .get(format!(
                    "{}/codex/models?client_version=0.177.4",
                    server.base
                ))
                .bearer_auth("client")
                .send()
                .await
                .unwrap();
            if response.status() == 200 {
                break response.json::<Value>().await.unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        }
    })
    .await
    .expect("a later successful client read should replace the temporary failure");
    assert_eq!(
        recovered["models"][0]["model_messages"]["instructions_template"],
        "Recovered client prompt"
    );
    assert_eq!(
        recovered["models"][0]["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|level| level["effort"].as_str())
            .collect::<Vec<_>>(),
        ["low", "persistent"]
    );
}
