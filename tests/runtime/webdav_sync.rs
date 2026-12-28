use super::*;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, header},
    response::IntoResponse,
};
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn enabled_scheduler_observes_the_first_run_grace_period() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    fs::create_dir_all(dir.path().join(".litellm-runtime")).unwrap();
    fs::write(
        dir.path().join(".litellm-runtime/webdav-sync.enabled"),
        "1\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("webdav-sync.json"),
        json!({"url":"http://127.0.0.1:1/config.json","sync_interval_minutes":1}).to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let tasks = server
        .ipc(&cookie, "logs", json!({"tab":"scheduled-tasks"}))
        .await;
    let webdav = &tasks["result"]["log"]["records"][4];
    assert_eq!(webdav["id"], "webdav-sync");
    assert_eq!(webdav["state"], "waiting");
    assert_eq!(webdav["interval_seconds"], 60.0);
    let next = chrono::DateTime::parse_from_rfc3339(
        webdav["next_run_at"].as_str().expect("next scheduled run"),
    )
    .unwrap();
    assert!(
        next.timestamp() - chrono::Utc::now().timestamp() >= 100,
        "initial WebDAV run should retain its two-minute grace period: {next}"
    );
}

#[tokio::test]
async fn configured_status_reports_human_readable_cli_output() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    fs::write(&config, "providers: {}\nmodel_list: []\n").unwrap();
    let status = dir.path().join("external-status.json");
    let state = dir.path().join("external-state.json");
    fs::write(
        &status,
        r#"{"ok":false,"action":"sync","code":"webdav_sync_conflict"}"#,
    )
    .unwrap();
    fs::write(
        &state,
        r#"{"action":"sync-pull","updated_at":"2026-01-01T00:00:00Z","manifest":{"created_at":"2026-01-01T00:00:00Z","summary":{"providers":1,"active_models":2,"disabled_models":3},"files":[]}}"#,
    )
    .unwrap();
    let app = Router::new().fallback(|| async { (StatusCode::NOT_FOUND, "") });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    fs::write(
        dir.path().join("webdav-sync.json"),
        json!({
            "url":format!("http://{address}/dav/"),
            "username":"demo",
            "password":"fixture-private-password",
            "sync_interval_minutes":0,
            "timeout_seconds":12.5
        })
        .to_string(),
    )
    .unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_young-router-rust"))
        .args(["webdav-status", "--runtime-root"])
        .arg(dir.path())
        .arg("--config")
        .arg(&config)
        .env("LITELLM_WEBDAV_SYNC_STATUS_FILE", &status)
        .env("LITELLM_WEBDAV_SYNC_STATE", &state)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with(&format!(
        "Settings file: {}\nWebDAV URL: http://{address}/dav/\nRemote bundle: http://{address}/dav/young-router-config.json\nUsername: demo\nPassword: set\nSync interval: 0 minutes\nHTTP timeout: 12.5 seconds\nLocal config: {}",
        dir.path().join("webdav-sync.json").display(),
        config.display()
    )), "{text}");
    assert!(
        text.contains("Local snapshot: providers=0 active_models=0 disabled_models=0 created_at="),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "Remote snapshot: missing bundle at http://{address}/dav/young-router-config.json"
        )),
        "{text}"
    );
    assert!(text.contains("Sync baseline: providers=1 active_models=2 disabled_models=3 created_at=2026-01-01T00:00:00Z"), "{text}");
    assert!(
        text.contains("Baseline digests: missing (bytes are compared)"),
        "{text}"
    );
    assert!(
        text.trim_end().ends_with("Remote bundle: missing"),
        "{text}"
    );
    assert!(!text.contains("fixture-private-password"), "{text}");
    assert!(!text.contains("webdav_sync_conflict"), "{text}");
    server_task.abort();
}

#[derive(Clone)]
struct Dav {
    objects: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>,
    puts: Arc<Mutex<Vec<String>>>,
}

async fn dav(
    State(state): State<Dav>,
    method: Method,
    uri: axum::http::Uri,
    _headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let path = uri.path().to_owned();
    match method.as_str() {
        "PUT" => {
            state.puts.lock().unwrap().push(path.clone());
            state
                .objects
                .lock()
                .unwrap()
                .insert(path.clone(), body.to_vec());
            (
                StatusCode::CREATED,
                [(header::ETAG, format!("\"{}\"", body.len()))],
                Bytes::new(),
            )
        }
        "GET" | "HEAD" => {
            let value = state.objects.lock().unwrap().get(&path).cloned();
            match value {
                Some(bytes) => (
                    StatusCode::OK,
                    [(header::ETAG, format!("\"{}\"", bytes.len()))],
                    if method == Method::HEAD {
                        Bytes::new()
                    } else {
                        Bytes::from(bytes)
                    },
                ),
                None => (StatusCode::NOT_FOUND, [(header::ETAG, String::new())], Bytes::new()),
            }
        }
        "DELETE" => {
            state.objects.lock().unwrap().remove(&path);
            (StatusCode::NO_CONTENT, [(header::ETAG, String::new())], Bytes::new())
        }
        "PROPFIND" => (
            StatusCode::MULTI_STATUS,
            [(header::CONTENT_TYPE, "application/xml".into())],
            Bytes::from_static(
                br#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:propstat><d:prop><d:current-user-privilege-set><d:privilege><d:write/></d:privilege></d:current-user-privilege-set></d:prop></d:propstat></d:response></d:multistatus>"#,
            ),
        ),
        _ => (StatusCode::METHOD_NOT_ALLOWED, [(header::ETAG, String::new())], Bytes::new()),
    }
}

#[tokio::test]
async fn cli_push_pull_and_sync_print_the_original_human_summaries() {
    let state = Dav {
        objects: Arc::new(Mutex::new(std::collections::HashMap::new())),
        puts: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .fallback(axum::routing::any(dav))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    let runtime = dir.path().join(".litellm-runtime");
    fs::write(&config, include_str!("../../config.example.yaml")).unwrap();
    fs::create_dir_all(&runtime).unwrap();
    fs::write(
        dir.path().join("router.disabled-models.yaml"),
        "disabled_model_list: []\n",
    )
    .unwrap();
    fs::write(
        runtime.join("relay-accounts.json"),
        "{\"version\":3,\"stations\":[],\"accounts\":[],\"pending_credential_cleanups\":[]}\n",
    )
    .unwrap();
    let remote_url = format!("http://{address}/young-router-config.json");
    fs::write(
        dir.path().join("webdav-sync.json"),
        json!({"url": remote_url}).to_string(),
    )
    .unwrap();

    let run = |action: &str| {
        tokio::process::Command::new(env!("CARGO_BIN_EXE_young-router-rust"))
            .arg(action)
            .arg("--runtime-root")
            .arg(dir.path())
            .arg("--config")
            .arg(&config)
            .output()
    };

    let pushed = run("webdav-push").await.unwrap();
    assert!(
        pushed.status.success(),
        "{}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    let push_lines: Vec<&str> = std::str::from_utf8(&pushed.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(
        push_lines[0],
        format!("Pushed Young Router config to {remote_url}")
    );
    let pushed_bytes: usize = push_lines[1]
        .strip_prefix("Bundle bytes: ")
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        pushed_bytes,
        state
            .objects
            .lock()
            .unwrap()
            .get("/young-router-config.json")
            .unwrap()
            .len()
    );
    assert!(
        push_lines[2].starts_with(
            "Local snapshot: providers=1 active_models=1 disabled_models=0 created_at="
        )
    );
    assert_eq!(push_lines.len(), 3);

    let pulled = run("webdav-pull").await.unwrap();
    assert!(
        pulled.status.success(),
        "{}",
        String::from_utf8_lossy(&pulled.stderr)
    );
    let pull_lines: Vec<&str> = std::str::from_utf8(&pulled.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(
        pull_lines[0],
        format!("Pulled Young Router config from {remote_url}")
    );
    assert!(
        pull_lines[1].starts_with(
            "Remote snapshot: providers=1 active_models=1 disabled_models=0 created_at="
        )
    );
    assert_eq!(pull_lines[2], "WebDAV pull: already up to date");
    assert_eq!(pull_lines.len(), 3);

    fs::write(
        &config,
        format!(
            "{}# local drift\n",
            include_str!("../../config.example.yaml")
        ),
    )
    .unwrap();
    let replaced = run("webdav-pull").await.unwrap();
    assert!(
        replaced.status.success(),
        "{}",
        String::from_utf8_lossy(&replaced.stderr)
    );
    let replace_lines: Vec<&str> = std::str::from_utf8(&replaced.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(
        replace_lines[0],
        format!("Pulled Young Router config from {remote_url}")
    );
    assert!(replace_lines[1].starts_with("Remote snapshot: "));
    assert_eq!(replace_lines[2], format!("Installed: {}", config.display()));
    assert!(
        replace_lines[3].starts_with(&format!("Backup: {}.bak-webdav-", config.display())),
        "{replace_lines:?}"
    );

    let puts_before_unchanged = state.puts.lock().unwrap().len();
    let unchanged = run("webdav-sync").await.unwrap();
    assert!(
        unchanged.status.success(),
        "{}",
        String::from_utf8_lossy(&unchanged.stderr)
    );
    let unchanged_lines: Vec<&str> = std::str::from_utf8(&unchanged.stdout)
        .unwrap()
        .lines()
        .collect();
    assert!(unchanged_lines[0].starts_with("Local snapshot: "));
    assert!(unchanged_lines[1].starts_with("Remote snapshot: "));
    assert_eq!(unchanged_lines[2], "WebDAV sync: already up to date");
    assert_eq!(unchanged_lines.len(), 3);
    assert_eq!(
        state.puts.lock().unwrap().len(),
        puts_before_unchanged,
        "an unchanged sync must not rewrite remote files"
    );

    state.objects.lock().unwrap().clear();
    let recreated = run("webdav-sync").await.unwrap();
    assert!(
        recreated.status.success(),
        "{}",
        String::from_utf8_lossy(&recreated.stderr)
    );
    let recreate_lines: Vec<&str> = std::str::from_utf8(&recreated.stdout)
        .unwrap()
        .lines()
        .collect();
    assert!(recreate_lines[0].starts_with("Local snapshot: "));
    assert_eq!(
        recreate_lines[1],
        format!("Remote snapshot: missing bundle; pushed local config to {remote_url}")
    );
    assert!(recreate_lines[2].starts_with("Bundle bytes: "));
    assert!(recreate_lines[3].starts_with("Synced snapshot: "));
    assert_eq!(recreate_lines.len(), 4);

    let other = tempfile::tempdir().unwrap();
    let other_config = other.path().join("router.yaml");
    let other_runtime = other.path().join(".litellm-runtime");
    fs::create_dir_all(&other_runtime).unwrap();
    fs::write(
        &other_config,
        include_str!("../../config.example.yaml").replace("sk-young-router", "sk-remote-conflict"),
    )
    .unwrap();
    fs::write(
        other.path().join("router.disabled-models.yaml"),
        "disabled_model_list: []\n",
    )
    .unwrap();
    fs::write(
        other_runtime.join("relay-accounts.json"),
        "{\"version\":3,\"stations\":[],\"accounts\":[],\"pending_credential_cleanups\":[]}\n",
    )
    .unwrap();
    fs::write(
        other.path().join("webdav-sync.json"),
        json!({"url": remote_url}).to_string(),
    )
    .unwrap();
    let remote_push = tokio::process::Command::new(env!("CARGO_BIN_EXE_young-router-rust"))
        .args(["webdav-push", "--runtime-root"])
        .arg(other.path())
        .arg("--config")
        .arg(&other_config)
        .output()
        .await
        .unwrap();
    assert!(
        remote_push.status.success(),
        "{}",
        String::from_utf8_lossy(&remote_push.stderr)
    );
    fs::write(
        &config,
        include_str!("../../config.example.yaml").replace("sk-young-router", "sk-local-conflict"),
    )
    .unwrap();
    let conflicted = run("webdav-sync").await.unwrap();
    assert!(!conflicted.status.success());
    let conflict_stdout = String::from_utf8(conflicted.stdout).unwrap();
    let conflict_lines: Vec<&str> = conflict_stdout.lines().collect();
    assert_eq!(conflict_lines.len(), 2, "{conflict_stdout}");
    assert!(conflict_lines[0].starts_with("Local snapshot: "));
    assert!(conflict_lines[1].starts_with("Remote snapshot: "));
    let conflict_stderr = String::from_utf8(conflicted.stderr).unwrap();
    assert!(
        conflict_stderr.contains(
            "WebDAV sync stopped because both ends changed the same content; compare them in the app and keep one side"
        ),
        "{conflict_stderr}"
    );

    server_task.abort();
}

#[tokio::test]
async fn manual_sync_push_reports_ok_and_saves_failure_contract() {
    let state = Dav {
        objects: Arc::new(Mutex::new(std::collections::HashMap::new())),
        puts: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .fallback(axum::routing::any(dav))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let disabled = "disabled_model_list: []\n";
    let relay_accounts = "{\"version\":3,\"accounts\":[],\"stations\":[],\"pending_credential_cleanups\":[],\"removed_stations\":[],\"removed_accounts\":[]}\n";
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    fs::write(dir.path().join("router.disabled-models.yaml"), disabled).unwrap();
    let prepared_runtime = dir.path().join(".litellm-runtime");
    fs::create_dir_all(&prepared_runtime).unwrap();
    fs::write(prepared_runtime.join("relay-accounts.json"), relay_accounts).unwrap();
    fs::write(
        dir.path().join("webdav-sync.json"),
        json!({"url":format!("http://{address}/young-router-config.json")}).to_string(),
    )
    .unwrap();
    fs::write(prepared_runtime.join("webdav-sync.enabled"), "1\n").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["webdav"]["enabled"], true);
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["webdav"]["remote_name"],
        "young-router-config.json"
    );
    let revision = snapshot["result"]["snapshot"]["revision"].clone();
    let synced = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"webdav",
                    "type":"WEBDAV.PUSH",
                    "payload":{"sections":["runtime","providers_models"]}
                }
            }),
        )
        .await;
    assert_eq!(synced["ok"], true, "{synced}");
    assert_eq!(synced["result"]["action_summary"]["action"], "push");
    let after = server.ipc(&cookie, "snapshot", json!({})).await;
    let webdav = &after["result"]["snapshot"]["domains"]["webdav"];
    assert_eq!(webdav["last_sync"]["action"], "push");
    assert_eq!(webdav["last_result"]["ok"], true);
    assert!(webdav["conflict"].is_null());
    {
        let objects = state.objects.lock().unwrap();
        assert_eq!(
            objects.len(),
            3,
            "bundle and both sidecars must be published"
        );
        let manifest: Value =
            serde_json::from_slice(objects.get("/young-router-config.manifest.json").unwrap())
                .unwrap();
        assert_eq!(manifest["app"], "young-router");
        let digests: Value =
            serde_json::from_slice(objects.get("/young-router-config.digests.json").unwrap())
                .unwrap();
        assert_eq!(digests["manifest"].as_str().unwrap().len(), 64);
        assert!(digests["files"]["config.yaml"].is_string());
    }

    // Reject timeout values the original settings parser refuses.
    for (field, value) in [
        ("timeout_seconds", json!("0")),
        ("timeout_seconds", json!("601")),
    ] {
        let revision = after["result"]["snapshot"]["revision"].clone();
        let rejected = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision":revision,
                    "action":{"domain":"webdav","type":"patch","payload":{field:value}}
                }),
            )
            .await;
        assert_eq!(rejected["ok"], false, "{rejected}");
    }
    let runtime = server.dir.path().join(".litellm-runtime");
    let local = fs::read_to_string(server.dir.path().join("router.yaml")).unwrap();
    fs::write(
        runtime.join("webdav-conflict.json"),
        json!({
            "version":1,
            "recorded_at":"2026-12-21T09:00:00Z",
            "remote_created_at":"2026-12-21T08:59:00Z",
            "files":{
                "config.yaml":"remote sentinel\n",
                "config.disabled-models.yaml":"disabled_model_list: []\n"
            }
        })
        .to_string(),
    )
    .unwrap();
    let conflict_snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let conflict_summary =
        &conflict_snapshot["result"]["snapshot"]["domains"]["webdav"]["conflict"];
    assert_eq!(conflict_summary["remote_at"], "2026-12-21T08:59:00Z");
    assert_eq!(conflict_summary["files"][0]["name"], "config");
    assert_eq!(conflict_summary["files"][0]["local_present"], true);
    assert_eq!(conflict_summary["files"][0]["remote_present"], true);
    assert_eq!(conflict_summary["files"][1]["changed"], false);
    assert_eq!(conflict_summary["files"][2]["local_present"], true);
    assert_eq!(conflict_summary["files"][2]["remote_present"], false);
    let conflict = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"webdav","document":"config"}),
        )
        .await;
    assert_eq!(conflict["ok"], true, "{conflict}");
    assert_eq!(conflict["result"]["text"], local);
    assert_eq!(conflict["result"]["baseline"], "remote sentinel\n");
    assert_eq!(conflict["result"]["domain"], "webdav");
    assert_eq!(conflict["result"]["document"], "config");
    assert_eq!(
        conflict["result"]["revision"],
        conflict_snapshot["result"]["snapshot"]["revision"]
    );
    assert!(conflict["result"]["editor_token"].is_string());
    assert!(conflict["result"].get("language").is_none());
    let refused = server
        .ipc(
            &cookie,
            "editor",
            json!({
                "editor_token":conflict["result"]["editor_token"],
                "text":"providers: {}\n"
            }),
        )
        .await;
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "invalid_editor");
    assert_eq!(
        refused["error"]["message"],
        "The requested editor is unavailable"
    );
    let other = server.login_cookie().await;
    let foreign = server
        .ipc(
            &other,
            "editor",
            json!({
                "editor_token":conflict["result"]["editor_token"],
                "text":"providers: {}\n"
            }),
        )
        .await;
    assert_eq!(foreign["error"]["code"], "invalid_editor");
    let unknown = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"webdav","document":"settings"}),
        )
        .await;
    assert_eq!(unknown["error"]["code"], "invalid_editor");
    let disabled_editor = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"webdav","document":"disabled_models"}),
        )
        .await;
    assert_eq!(disabled_editor["ok"], true, "{disabled_editor}");
    assert_eq!(disabled_editor["result"]["text"], disabled);
    assert_eq!(disabled_editor["result"]["baseline"], disabled);
    let relay_editor = server
        .ipc(
            &cookie,
            "editor",
            json!({"domain":"webdav","document":"relay_accounts"}),
        )
        .await;
    assert_eq!(relay_editor["ok"], true, "{relay_editor}");
    assert_eq!(relay_editor["result"]["text"], relay_accounts);
    assert_eq!(relay_editor["result"]["baseline"], "");
    let revision =
        server.ipc(&cookie, "snapshot", json!({})).await["result"]["snapshot"]["revision"].clone();
    let resolved = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{"domain":"webdav","type":"push","payload":{}}
            }),
        )
        .await;
    assert_eq!(resolved["ok"], true, "{resolved}");
    assert_eq!(resolved["result"]["action_summary"]["action"], "push");
    assert!(!runtime.join("webdav-conflict.json").exists());
    server_task.abort();
}

#[tokio::test]
async fn http_500_error_never_exposes_arbitrary_response_body() {
    let marker = "sk-synthetic-webdav-leak-marker";
    let response_marker = marker.to_owned();
    let app = Router::new().fallback(axum::routing::any(move || async move {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("upstream echoed Authorization: Bearer {response_marker}"),
        )
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    fs::write(
        dir.path().join("router.disabled-models.yaml"),
        "disabled_model_list: []\n",
    )
    .unwrap();
    let runtime = dir.path().join(".litellm-runtime");
    fs::create_dir_all(&runtime).unwrap();
    fs::write(
        runtime.join("relay-accounts.json"),
        "{\"version\":1,\"accounts\":[]}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("webdav-sync.json"),
        json!({"url":format!("http://{address}/young-router-config.json")}).to_string(),
    )
    .unwrap();
    fs::write(runtime.join("webdav-sync.enabled"), "1\n").unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let failed = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":snapshot["result"]["snapshot"]["revision"],
                "action":{"domain":"webdav","type":"push","payload":{"sections":["runtime"]}}
            }),
        )
        .await;
    assert_eq!(failed["ok"], false, "{failed}");
    let visible = failed.to_string();
    assert!(!visible.contains(marker), "{visible}");
    assert!(!visible.contains("Authorization"), "{visible}");
    let after = server.ipc(&cookie, "snapshot", json!({})).await;
    let persisted = after["result"]["snapshot"]["domains"]["webdav"].to_string();
    assert_eq!(
        after["result"]["snapshot"]["domains"]["webdav"]["last_result"]["ok"],
        false
    );
    assert!(!persisted.contains(marker), "{persisted}");
    assert!(!persisted.contains("Authorization"), "{persisted}");
    server_task.abort();
}

#[tokio::test]
async fn webdav_settings_refuse_unknown_patch_fields_without_staging_them() {
    // Ported from tests/test_core_domains_webdav_edges.py. The IPC path must
    // preserve the domain allow-list and must not silently discard a field.
    let dir = tempfile::tempdir().unwrap();
    let settings = r#"{"url":"https://dav.invalid/config.json","remote_name":"config.json"}"#;
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    fs::write(dir.path().join("webdav-sync.json"), settings).unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let before = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = before["result"]["snapshot"]["revision"].clone();

    let refused = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "webdav",
                    "type": "patch",
                    "payload": {"keep_password": true}
                }
            }),
        )
        .await;
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "invalid_config", "{refused}");

    let after = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(after["result"]["snapshot"]["revision"], revision);
    assert_eq!(
        after["result"]["snapshot"]["drafts"]["webdav"]["dirty"],
        false
    );
    assert_eq!(
        fs::read_to_string(server.dir.path().join("webdav-sync.json")).unwrap(),
        settings
    );
}

#[tokio::test]
async fn webdav_draft_aliases_stage_and_reload_the_original_settings() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    fs::write(
        dir.path().join("webdav-sync.json"),
        json!({
            "url":"https://original.example.test/root/config.json",
            "username":"original",
            "password":"original-password",
            "sync_interval_minutes":0
        })
        .to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let mut revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"webdav",
                    "type":"set.raw",
                    "payload":{"username":"draft","sync_interval_minutes":60}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    revision = staged["result"]["revision"].as_u64().unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let webdav = &snapshot["result"]["snapshot"]["domains"]["webdav"];
    assert_eq!(webdav["username"], "draft");
    assert_eq!(webdav["sync_interval_minutes"], 60);
    assert_eq!(webdav["password_configured"], true);
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["webdav"]["dirty"],
        true
    );

    let cleared = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"webdav",
                    "type":"patch",
                    "payload":{"enabled":true,"clear_password":true}
                }
            }),
        )
        .await;
    assert_eq!(cleared["ok"], true, "{cleared}");
    revision = cleared["result"]["revision"].as_u64().unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let webdav = &snapshot["result"]["snapshot"]["domains"]["webdav"];
    assert_eq!(webdav["enabled"], true);
    assert_eq!(webdav["password_configured"], false);

    let reloaded = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{"domain":"webdav","type":"RELOAD"}
            }),
        )
        .await;
    assert_eq!(reloaded["ok"], true, "{reloaded}");
    assert_eq!(reloaded["result"].as_object().unwrap().len(), 1);
    assert_eq!(reloaded["result"]["revision"], revision + 1);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let view = &snapshot["result"]["snapshot"];
    assert_eq!(view["domains"]["webdav"]["username"], "original");
    assert_eq!(view["domains"]["webdav"]["enabled"], false);
    assert_eq!(view["domains"]["webdav"]["sync_interval_minutes"], 0);
    assert_eq!(view["domains"]["webdav"]["password_configured"], true);
    assert_eq!(view["drafts"]["webdav"]["dirty"], false);
}

#[tokio::test]
async fn pull_does_not_rewrite_a_store_that_only_differs_in_observations() {
    let state = Dav {
        objects: Arc::new(Mutex::new(std::collections::HashMap::new())),
        puts: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .fallback(axum::routing::any(dav))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    fs::write(&config, include_str!("../../config.example.yaml")).unwrap();
    fs::write(
        dir.path().join("router.disabled-models.yaml"),
        "disabled_model_list: []\n",
    )
    .unwrap();
    let runtime = dir.path().join(".litellm-runtime");
    fs::create_dir_all(&runtime).unwrap();
    let relay_path = runtime.join("relay-accounts.json");
    let mut relay = json!({
        "version": 3,
        "stations": [{
            "id": "station-nimbus",
            "name": "nimbus",
            "origin": "https://relay.example.test",
            "type": "newapi"
        }],
        "accounts": [{
            "id": "account-nimbus",
            "station_id": "station-nimbus",
            "type": "newapi",
            "label": "nimbus",
            "origin": "https://relay.example.test",
            "username": "person@example.test",
            "login_status": "unknown",
            "balance": 1.0,
            "last_updated_at": ""
        }],
        "pending_credential_cleanups": []
    });
    fs::write(&relay_path, relay.to_string()).unwrap();
    fs::write(
        dir.path().join("webdav-sync.json"),
        json!({"url": format!("http://{address}/dav/")}).to_string(),
    )
    .unwrap();

    let push = tokio::process::Command::new(env!("CARGO_BIN_EXE_young-router-rust"))
        .args(["webdav-push", "--runtime-root"])
        .arg(dir.path())
        .arg("--config")
        .arg(&config)
        .output()
        .await
        .unwrap();
    assert!(
        push.status.success(),
        "{}",
        String::from_utf8_lossy(&push.stderr)
    );

    relay["accounts"][0]["balance"] = json!(99.0);
    relay["accounts"][0]["last_updated_at"] = json!("2026-12-21T10:00:00Z");
    fs::write(&relay_path, relay.to_string()).unwrap();
    let before = fs::read(&relay_path).unwrap();
    let modified = fs::metadata(&relay_path).unwrap().modified().unwrap();

    let pull = tokio::process::Command::new(env!("CARGO_BIN_EXE_young-router-rust"))
        .args(["webdav-pull", "--runtime-root"])
        .arg(dir.path())
        .arg("--config")
        .arg(&config)
        .output()
        .await
        .unwrap();
    assert!(
        pull.status.success(),
        "{}",
        String::from_utf8_lossy(&pull.stderr)
    );
    assert_eq!(fs::read(&relay_path).unwrap(), before);
    assert_eq!(
        fs::metadata(&relay_path).unwrap().modified().unwrap(),
        modified
    );
    let saved_state: Value =
        serde_json::from_slice(&fs::read(runtime.join("webdav-sync-state.json")).unwrap()).unwrap();
    assert_eq!(saved_state["action"], "pull");
    assert!(fs::read_dir(&runtime).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".bak-webdav-")
    }));

    server_task.abort();
}

#[tokio::test]
async fn explicit_pull_replaces_a_non_object_local_relay_document() {
    let state = Dav {
        objects: Arc::new(Mutex::new(std::collections::HashMap::new())),
        puts: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .fallback(axum::routing::any(dav))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    fs::write(&config, include_str!("../../config.example.yaml")).unwrap();
    fs::write(
        dir.path().join("router.disabled-models.yaml"),
        "disabled_model_list: []\n",
    )
    .unwrap();
    let runtime = dir.path().join(".litellm-runtime");
    fs::create_dir_all(&runtime).unwrap();
    let relay_path = runtime.join("relay-accounts.json");
    let remote_relay = json!({
        "version": 3,
        "stations": [],
        "accounts": [],
        "pending_credential_cleanups": []
    })
    .to_string();
    fs::write(&relay_path, &remote_relay).unwrap();
    fs::write(
        dir.path().join("webdav-sync.json"),
        json!({"url": format!("http://{address}/dav/")}).to_string(),
    )
    .unwrap();

    let push = tokio::process::Command::new(env!("CARGO_BIN_EXE_young-router-rust"))
        .args(["webdav-push", "--runtime-root"])
        .arg(dir.path())
        .arg("--config")
        .arg(&config)
        .output()
        .await
        .unwrap();
    assert!(
        push.status.success(),
        "{}",
        String::from_utf8_lossy(&push.stderr)
    );

    fs::write(&relay_path, "[]").unwrap();
    let pull = tokio::process::Command::new(env!("CARGO_BIN_EXE_young-router-rust"))
        .args(["webdav-pull", "--runtime-root"])
        .arg(dir.path())
        .arg("--config")
        .arg(&config)
        .output()
        .await
        .unwrap();
    assert!(
        pull.status.success(),
        "{}",
        String::from_utf8_lossy(&pull.stderr)
    );
    assert_eq!(fs::read_to_string(&relay_path).unwrap(), remote_relay);
    let saved_state: Value =
        serde_json::from_slice(&fs::read(runtime.join("webdav-sync-state.json")).unwrap()).unwrap();
    assert_eq!(saved_state["action"], "pull");
    let backups: Vec<_> = fs::read_dir(&runtime)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".bak-webdav-"))
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read(backups[0].path()).unwrap(), b"[]");

    server_task.abort();
}

#[tokio::test]
async fn probe_outcome_is_independent_of_generic_sync_status() {
    let state = Dav {
        objects: Arc::new(Mutex::new(std::collections::HashMap::new())),
        puts: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .fallback(axum::routing::any(dav))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let runtime = dir.path().join(".litellm-runtime");
    fs::create_dir_all(&runtime).unwrap();
    let url = format!("http://{address}/dav/");
    fs::write(
        dir.path().join("webdav-sync.json"),
        json!({"url": url, "sync_interval_minutes": 0}).to_string(),
    )
    .unwrap();
    let status = runtime.join("webdav-sync-status.json");
    fs::write(
        &status,
        json!({
            "ok": false,
            "operation": "sync",
            "action": "sync",
            "code": "webdav_sync_conflict",
            "updated_at": "2026-01-01T00:00:00Z"
        })
        .to_string(),
    )
    .unwrap();

    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["webdav"]["last_probe"],
        "unknown"
    );

    let transient = server
        .ipc(
            &cookie,
            "probe",
            json!({"domain":"webdav","values":{"url":url}}),
        )
        .await;
    assert_eq!(transient["result"]["ok"], true, "{transient}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["webdav"]["last_probe"],
        "unknown"
    );

    let probed = server
        .ipc(&cookie, "probe", json!({"domain":"webdav"}))
        .await;
    assert_eq!(probed["result"]["ok"], true, "{probed}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["webdav"]["last_probe"], "ok");

    fs::write(
        &status,
        json!({
            "ok": false,
            "operation": "sync",
            "action": "sync",
            "code": "webdav_sync_failed",
            "updated_at": "2026-01-01T00:01:00Z"
        })
        .to_string(),
    )
    .unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["webdav"]["last_probe"], "ok");
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["webdav"]["last_probe"],
        "ok"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["webdav"]["last_result"]["code"],
        "webdav_sync_failed"
    );

    server_task.abort();
}

#[tokio::test]
async fn service_webdav_summary_prefers_status_and_falls_back_to_sync_baseline() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let runtime = dir.path().join(".litellm-runtime");
    fs::create_dir_all(&runtime).unwrap();
    fs::write(
        runtime.join("webdav-sync-state.json"),
        json!({
            "updated_at": "2026-07-29T04:42:00Z",
            "action": "sync",
        })
        .to_string(),
    )
    .unwrap();

    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        baseline["result"]["snapshot"]["service"]["webdav"],
        json!({
            "enabled": false,
            "ok": true,
            "checked_at": "2026-07-29T04:42:00Z",
            "action": "sync",
        })
    );

    fs::write(runtime.join("webdav-sync.enabled"), "1\n").unwrap();
    fs::write(
        runtime.join("webdav-sync-status.json"),
        json!({
            "checked_at": "2026-07-29T04:43:00Z",
            "action": "probe",
            "ok": false,
        })
        .to_string(),
    )
    .unwrap();
    let probed = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        probed["result"]["snapshot"]["service"]["webdav"],
        json!({
            "enabled": true,
            "ok": false,
            "checked_at": "2026-07-29T04:43:00Z",
            "action": "probe",
        })
    );
}
