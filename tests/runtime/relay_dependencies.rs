use super::*;

fn linked_relay_config() -> String {
    r#"
general_settings: {master_key: client}
providers:
  Relay:
    enabled: true
    api_base: https://old.example.test/v1
    api_keys: []
    x-young-router-provider-source: {kind: relay, station_id: station-a}
    x-young-router-relay-keys:
      version: 1
      slots:
        - id: slot-a
          api_key_name: Alpha
          source: {kind: relay, station_id: station-a, account_id: account-a, resource_id: newapi-21}
model_list:
  - model_name: linked
    litellm_params: {model: openai/linked}
    model_info: {id: a1b2c3d4, provider: Relay, x-young-router-provider-key-id: slot-a, api_key_name: Alpha}
  - model_name: unbound
    litellm_params: {model: openai/unbound}
    model_info: {id: a1b2c3d5, provider: Relay}
"#
    .to_owned()
}

fn signed_in_relay_fixture(dir: &std::path::Path, origin: &str) {
    fs::write(
        relay_fixture(dir),
        serde_json::to_vec(&json!({
            "version":3,
            "stations":[{"id":"station-a","name":"Old","origin":origin,"type":"newapi"}],
            "accounts":[{
                "id":"account-a",
                "station_id":"station-a",
                "type":"newapi",
                "label":"Alpha",
                "login_status":"signed_in",
                "session":{"cookie":"synthetic=session"},
                "groups":[{"id":"g","name":"Group"}],
                "resources":[{"id":"newapi-21","name":"Alpha","enabled":true}]
            }]
        }))
        .unwrap(),
    )
    .unwrap();
}

fn linked_relay_config_with_materialized_key() -> String {
    linked_relay_config().replace(
        "api_keys: []",
        "api_keys: [{name: Alpha, value: synthetic-alpha-key}]",
    )
}

fn linked_relay_config_at(origin: &str) -> String {
    linked_relay_config_with_materialized_key()
        .replace("https://old.example.test/v1", &format!("{origin}/v1"))
}

async fn detach_fixture() -> (
    Server,
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::Mutex<Option<String>>>,
    tokio::task::JoinHandle<()>,
) {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = Server::start(&linked_relay_config_at(&origin));
    signed_in_relay_fixture(server.dir.path(), &origin);
    let config_path = server.dir.path().join("router.yaml");
    let deleted = Arc::new(AtomicUsize::new(0));
    let config_at_delete = Arc::new(Mutex::new(None));
    let rows = Arc::new(Mutex::new(vec![
        json!({"id":21,"name":"Alpha","group":"g","status":1}),
        json!({"id":22,"name":"Beta","group":"g","status":1}),
    ]));
    let router_rows = rows.clone();
    let router_deleted = deleted.clone();
    let router_observed = config_at_delete.clone();
    let router = Router::new().fallback(move |method: Method, uri: Uri, body: String| {
        let rows = router_rows.clone();
        let deleted = router_deleted.clone();
        let observed = router_observed.clone();
        let config_path = config_path.clone();
        async move {
            match (method.as_str(), uri.path()) {
                ("GET", "/api/token/") => {
                    let items = rows.lock().unwrap().clone();
                    Json(json!({"data":{"items":items}})).into_response()
                }
                ("GET", "/api/token/22") => {
                    let row = rows
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|row| row["id"] == 22)
                        .cloned()
                        .unwrap();
                    Json(json!({"data":row})).into_response()
                }
                ("PUT", "/api/token/") => {
                    let sent: Value = serde_json::from_str(&body).unwrap();
                    let mut rows = rows.lock().unwrap();
                    if let Some(row) = rows.iter_mut().find(|row| row["id"] == sent["id"]) {
                        if let Some(name) = sent.get("name") {
                            row["name"] = name.clone();
                        }
                        if let Some(group) = sent.get("group") {
                            row["group"] = group.clone();
                        }
                    }
                    Json(json!({"code":0,"success":true,"data":{}})).into_response()
                }
                ("POST", "/api/token/21/key" | "/api/token/22/key") => {
                    Json(json!({"data":{"key":"synthetic-alpha-key"}})).into_response()
                }
                ("GET", "/v1/models") => {
                    Json(json!({"data":[{"id":"group-model"}]})).into_response()
                }
                ("DELETE", "/api/token/21") => {
                    *observed.lock().unwrap() =
                        Some(std::fs::read_to_string(config_path).unwrap_or_default());
                    deleted.fetch_add(1, SeqCst);
                    rows.lock().unwrap().retain(|row| row["id"] != 21);
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => panic!("unexpected station request {method} {uri}"),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let cookie = server.login_cookie().await;
    (server, cookie, deleted, config_at_delete, task)
}

async fn dispatch_relay(
    server: &Server,
    cookie: &str,
    revision: u64,
    kind: &str,
    payload: Value,
) -> Value {
    server
        .ipc(
            cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{"domain":"relay_accounts","type":kind,"payload":payload}
            }),
        )
        .await
}

async fn wait_for_scheduled_report(server: &Server, cookie: &str, outcome: &str) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let reply = server
                .ipc(cookie, "logs", json!({"tab":"scheduled-tasks"}))
                .await;
            let found = reply["result"]["log"]["records"]
                .as_array()
                .and_then(|records| records.iter().find(|record| record["id"] == "relay-groups"))
                .and_then(|row| row["history"].as_array())
                .and_then(|history| {
                    history
                        .iter()
                        .find(|run| run["outcome"] == outcome)
                        .cloned()
                });
            if let Some(run) = found {
                return run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        }
    })
    .await
    .expect("relay group report")
}

#[tokio::test]
async fn detach_apply_commits_provider_before_remote_delete_and_supports_both_domain_shapes() {
    for dual_domains in [false, true] {
        let (server, cookie, deleted, config_at_delete, task) = detach_fixture().await;
        let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
        let baseline_revision = baseline["result"]["snapshot"]["revision"].as_u64().unwrap();
        let config_path = server.dir.path().join("router.yaml");
        let before_dispatch = fs::read_to_string(&config_path).unwrap();

        let replied = dispatch_relay(
            &server,
            &cookie,
            baseline_revision,
            "api_key.delete",
            json!({
                "account_id":"account-a",
                "resource_id":"newapi-21",
                "dependency_policy":"detach"
            }),
        )
        .await;
        assert_eq!(replied["ok"], true, "{replied}");
        assert_eq!(deleted.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(fs::read_to_string(&config_path).unwrap(), before_dispatch);
        let revision = baseline_revision + 1;
        assert_eq!(replied["result"]["revision"], revision, "{replied}");

        let applied = if dual_domains {
            server
                .ipc(
                    &cookie,
                    "apply",
                    json!({
                        "revision":revision,
                        "domains":["relay_accounts","providers_models"]
                    }),
                )
                .await
        } else {
            server
                .ipc(
                    &cookie,
                    "apply",
                    json!({"revision":revision,"domain":"relay_accounts"}),
                )
                .await
        };
        assert_eq!(applied["ok"], true, "{applied}");
        assert_eq!(applied["result"]["applied"], true, "{applied}");
        assert_eq!(applied["result"]["status"], "applied", "{applied}");
        assert_eq!(applied["result"]["completed_operations"], 1, "{applied}");
        assert_eq!(applied["result"]["pending_operations"], 0, "{applied}");
        assert_eq!(
            applied["result"]["domains"],
            json!(["providers_models", "relay_accounts"]),
            "{applied}"
        );
        assert_eq!(applied["result"]["revision"], revision + 1, "{applied}");
        assert_eq!(deleted.load(std::sync::atomic::Ordering::SeqCst), 1);

        let committed_at_delete = config_at_delete
            .lock()
            .unwrap()
            .clone()
            .expect("DELETE must observe the committed provider document");
        assert!(
            committed_at_delete.contains("Alpha-independent"),
            "{committed_at_delete}"
        );
        assert!(
            !before_dispatch.contains("Alpha-independent"),
            "{before_dispatch}"
        );
        let stored = fs::read_to_string(&config_path).unwrap();
        assert!(stored.contains("Alpha-independent"), "{stored}");
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        let providers = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"];
        assert_eq!(
            providers[0]["key_states"][0]["name"], "Alpha-independent",
            "{snapshot}"
        );
        assert_eq!(
            providers[0]["key_states"][0]["source"]["kind"], "independent",
            "{snapshot}"
        );
        assert_eq!(
            snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["pending_operation_count"],
            0,
            "{snapshot}"
        );
        task.abort();
    }
}

#[tokio::test]
async fn detach_apply_provider_conflict_does_not_delete_remote_key() {
    let (server, cookie, deleted, config_at_delete, task) = detach_fixture().await;
    let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
    let baseline_revision = baseline["result"]["snapshot"]["revision"].as_u64().unwrap();
    let replied = dispatch_relay(
        &server,
        &cookie,
        baseline_revision,
        "api_key.delete",
        json!({
            "account_id":"account-a",
            "resource_id":"newapi-21",
            "dependency_policy":"detach"
        }),
    )
    .await;
    assert_eq!(replied["ok"], true, "{replied}");
    let config_path = server.dir.path().join("router.yaml");
    fs::write(
        &config_path,
        format!(
            "{}\n# external provider edit\n",
            fs::read_to_string(&config_path).unwrap()
        ),
    )
    .unwrap();

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "revision":replied["result"]["revision"],
                "domain":"relay_accounts"
            }),
        )
        .await;
    assert_eq!(applied["ok"], false, "{applied}");
    assert_eq!(applied["error"]["code"], "revision_conflict", "{applied}");
    assert_eq!(deleted.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(config_at_delete.lock().unwrap().is_none());
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["pending_operation_count"], 1,
        "{snapshot}"
    );
    task.abort();
}

#[tokio::test]
async fn detach_apply_reconstructs_the_journal_policy_after_restart() {
    let (mut server, _cookie, deleted, config_at_delete, task) = detach_fixture().await;
    let config_path = server.dir.path().join("router.yaml");
    let linked = fs::read_to_string(&config_path).unwrap();
    assert!(linked.contains("newapi-21"), "{linked}");
    let journal = server.dir.path().join("relay-apply-operations.json");
    fs::write(
        &journal,
        json!({
            "version":1,
            "operations":[{
                "id":"op-staged-delete",
                "kind":"api_key_delete",
                "account_id":"account-a",
                "station_id":"station-a",
                "resource_id":"newapi-21",
                "state":"staged",
                "changes":{"group_id":"g"},
                "automatic_grouping":false,
                "dependency_policy":"detach",
                "known_resource_ids":[],
                "created_at":"2026-01-01T00:00:00Z",
                "updated_at":"2026-01-01T00:00:00Z"
            }],
            "request_cooldowns":{}
        })
        .to_string(),
    )
    .unwrap();

    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["pending_operation_count"], 1,
        "{snapshot}"
    );
    let providers = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"];
    assert_eq!(
        providers[0]["key_states"][0]["source"]["kind"], "relay",
        "{snapshot}"
    );

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"relay_accounts"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["status"], "applied", "{applied}");
    assert_eq!(
        applied["result"]["domains"],
        json!(["providers_models", "relay_accounts"]),
        "{applied}"
    );
    assert_eq!(applied["result"]["revision"], revision + 1, "{applied}");
    assert_eq!(deleted.load(std::sync::atomic::Ordering::SeqCst), 1);
    let committed_at_delete = config_at_delete
        .lock()
        .unwrap()
        .clone()
        .expect("DELETE must observe the reconstructed provider document");
    assert!(
        committed_at_delete.contains("Alpha-independent"),
        "{committed_at_delete}"
    );
    let stored = fs::read_to_string(&config_path).unwrap();
    assert!(stored.contains("Alpha-independent"), "{stored}");
    assert!(!stored.contains("newapi-21"), "{stored}");
    task.abort();
}

#[tokio::test]
async fn journal_preflight_failure_does_not_stage_provider_or_advance_revision() {
    for mode in ["session", "target"] {
        let (mut server, _cookie, deleted, config_at_delete, task) = detach_fixture().await;
        let config_path = server.dir.path().join("router.yaml");
        let linked = fs::read_to_string(&config_path).unwrap();
        let relay_path = relay_fixture(server.dir.path());
        if mode == "session" {
            let mut document: Value =
                serde_json::from_slice(&fs::read(&relay_path).unwrap()).unwrap();
            document["accounts"][0]["session"] = json!({});
            fs::write(&relay_path, document.to_string()).unwrap();
        }
        let operation = if mode == "session" {
            json!({
                "id":"op-session-missing",
                "kind":"api_key_delete",
                "account_id":"account-a",
                "station_id":"station-a",
                "resource_id":"newapi-21",
                "state":"staged",
                "changes":{"group_id":"g"},
                "automatic_grouping":false,
                "dependency_policy":"detach",
                "known_resource_ids":[],
                "created_at":"2026-01-01T00:00:00Z",
                "updated_at":"2026-01-01T00:00:00Z"
            })
        } else {
            json!({
                "id":"op-target-missing",
                "kind":"api_key_update",
                "account_id":"account-a",
                "station_id":"station-a",
                "resource_id":"newapi-missing",
                "state":"staged",
                "changes":{"name":"Renamed"},
                "automatic_grouping":false,
                "dependency_policy":"detach",
                "known_resource_ids":[],
                "created_at":"2026-01-01T00:00:00Z",
                "updated_at":"2026-01-01T00:00:00Z"
            })
        };
        fs::write(
            server.dir.path().join("relay-apply-operations.json"),
            json!({
                "version":1,
                "operations":[operation],
                "request_cooldowns":{}
            })
            .to_string(),
        )
        .unwrap();

        server.child.kill().unwrap();
        server.child.wait().unwrap();
        let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
        drop(server);
        let server = Server::launch(dir);
        let cookie = server.login_cookie().await;
        let before = server.ipc(&cookie, "snapshot", json!({})).await;
        let revision = before["result"]["snapshot"]["revision"].as_u64().unwrap();
        assert_eq!(
            before["result"]["snapshot"]["drafts"]["providers_models"]["dirty"], false,
            "{mode}: {before}"
        );

        let refused = server
            .ipc(
                &cookie,
                "apply",
                json!({"revision":revision,"domain":"relay_accounts"}),
            )
            .await;
        assert_eq!(refused["ok"], false, "{mode}: {refused}");
        assert_eq!(
            refused["error"]["code"], "relay_preflight_failed",
            "{mode}: {refused}"
        );
        let after = server.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(
            after["result"]["snapshot"]["revision"], revision,
            "{mode}: {after}"
        );
        assert_eq!(
            after["result"]["snapshot"]["drafts"]["providers_models"]["dirty"], false,
            "{mode}: {after}"
        );
        assert_eq!(
            after["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["key_states"]
                [0]["source"]["kind"],
            "relay",
            "{mode}: {after}"
        );
        assert_eq!(fs::read_to_string(&config_path).unwrap(), linked, "{mode}");
        assert_eq!(
            deleted.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{mode}"
        );
        assert!(config_at_delete.lock().unwrap().is_none(), "{mode}");
        task.abort();
    }
}

#[tokio::test]
async fn maintenance_detach_apply_commits_provider_before_remote_delete() {
    let (mut server, _cookie, deleted, config_at_delete, task) = detach_fixture().await;
    let config_path = server.dir.path().join("router.yaml");
    let linked = fs::read_to_string(&config_path).unwrap();
    assert!(linked.contains("newapi-21"), "{linked}");
    let relay_path = relay_fixture(server.dir.path());
    let mut relay_document: Value =
        serde_json::from_slice(&fs::read(&relay_path).unwrap()).unwrap();
    relay_document["accounts"][0]["auto_grouping"] = true.into();
    fs::write(&relay_path, relay_document.to_string()).unwrap();
    fs::write(
        server.dir.path().join("relay-apply-operations.json"),
        json!({
            "version":1,
            "operations":[{
                "id":"op-maintenance-delete",
                "kind":"api_key_delete",
                "account_id":"account-a",
                "station_id":"station-a",
                "resource_id":"newapi-21",
                "state":"staged",
                "changes":{"group_id":"g"},
                "automatic_grouping":true,
                "scheduled":true,
                "dependency_policy":"detach",
                "known_resource_ids":[],
                "created_at":"2026-01-01T00:00:00Z",
                "updated_at":"2026-01-01T00:00:00Z"
            }],
            "request_cooldowns":{}
        })
        .to_string(),
    )
    .unwrap();

    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    wait_for_scheduled_report(&server, &cookie, "succeeded").await;

    assert_eq!(deleted.load(std::sync::atomic::Ordering::SeqCst), 1);
    let committed_at_delete = config_at_delete
        .lock()
        .unwrap()
        .clone()
        .expect("maintenance DELETE must observe the committed provider document");
    assert!(
        committed_at_delete.contains("Alpha-independent"),
        "{committed_at_delete}"
    );
    let stored = fs::read_to_string(&config_path).unwrap();
    assert!(stored.contains("Alpha-independent"), "{stored}");
    assert!(!stored.contains("newapi-21"), "{stored}");
    task.abort();
}

#[tokio::test]
async fn detach_apply_provider_commit_then_relay_save_failure_is_partial_once() {
    use std::os::unix::fs::PermissionsExt;

    let (server, cookie, deleted, _config_at_delete, task) = detach_fixture().await;
    let relay_path = relay_fixture(server.dir.path());
    let mut relay_document: Value =
        serde_json::from_slice(&fs::read(&relay_path).unwrap()).unwrap();
    relay_document["accounts"][0]["resources"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"newapi-22","name":"Beta","enabled":true}));
    fs::write(&relay_path, relay_document.to_string()).unwrap();
    let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
    let baseline_revision = baseline["result"]["snapshot"]["revision"].as_u64().unwrap();
    let updated = dispatch_relay(
        &server,
        &cookie,
        baseline_revision,
        "api_key_update",
        json!({
            "account_id":"account-a",
            "resource_id":"newapi-22",
            "name":"Beta-renamed"
        }),
    )
    .await;
    assert_eq!(updated["ok"], true, "{updated}");
    let revision = updated["result"]["revision"].as_u64().unwrap();
    let detached = dispatch_relay(
        &server,
        &cookie,
        revision,
        "api_key.delete",
        json!({
            "account_id":"account-a",
            "resource_id":"newapi-21",
            "dependency_policy":"detach"
        }),
    )
    .await;
    assert_eq!(detached["ok"], true, "{detached}");
    let revision = detached["result"]["revision"].as_u64().unwrap();

    let config_path = server.dir.path().join("router.yaml");
    let relay_before = fs::read(&relay_path).unwrap();
    let runtime_dir = relay_path.parent().unwrap();
    let original_permissions = fs::metadata(runtime_dir).unwrap().permissions();
    fs::set_permissions(runtime_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"relay_accounts"}),
        )
        .await;
    fs::set_permissions(runtime_dir, original_permissions).unwrap();

    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["status"], "partial", "{applied}");
    assert_eq!(applied["result"]["applied"], false, "{applied}");
    assert_eq!(
        applied["result"]["domains"],
        json!(["providers_models"]),
        "{applied}"
    );
    assert_eq!(applied["result"]["revision"], revision + 1, "{applied}");
    assert!(applied["result"]["pending_operations"].as_u64().unwrap() > 0);
    assert_eq!(deleted.load(std::sync::atomic::Ordering::SeqCst), 0);
    let stored = fs::read_to_string(&config_path).unwrap();
    assert!(stored.contains("Alpha-independent"), "{stored}");
    assert_eq!(fs::read(&relay_path).unwrap(), relay_before);
    task.abort();
}

#[tokio::test]
async fn detach_apply_relay_save_failure_before_remote_boundary_leaves_provider_unchanged() {
    use std::os::unix::fs::PermissionsExt;

    let (server, cookie, deleted, _config_at_delete, task) = detach_fixture().await;
    let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
    let baseline_revision = baseline["result"]["snapshot"]["revision"].as_u64().unwrap();
    let replied = dispatch_relay(
        &server,
        &cookie,
        baseline_revision,
        "api_key.delete",
        json!({
            "account_id":"account-a",
            "resource_id":"newapi-21",
            "dependency_policy":"detach"
        }),
    )
    .await;
    assert_eq!(replied["ok"], true, "{replied}");
    let revision = replied["result"]["revision"].as_u64().unwrap();
    let config_path = server.dir.path().join("router.yaml");
    let linked = fs::read_to_string(&config_path).unwrap();
    let relay_path = relay_fixture(server.dir.path());
    let runtime_dir = relay_path.parent().unwrap();
    let original_permissions = fs::metadata(runtime_dir).unwrap().permissions();
    fs::set_permissions(runtime_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"relay_accounts"}),
        )
        .await;
    fs::set_permissions(runtime_dir, original_permissions).unwrap();

    assert_eq!(applied["ok"], false, "{applied}");
    assert_eq!(applied["error"]["code"], "persistence_error", "{applied}");
    assert_eq!(deleted.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(fs::read_to_string(&config_path).unwrap(), linked);
    assert_eq!(
        server.ipc(&cookie, "snapshot", json!({})).await["result"]["snapshot"]["revision"],
        revision,
        "a refused local commit must not advance revision"
    );
    task.abort();
}

#[tokio::test]
async fn relay_apply_commits_relay_related_provider_draft_without_journal_operations() {
    let server = Server::start(&linked_relay_config());
    let cookie = server.login_cookie().await;
    signed_in_relay_fixture(server.dir.path(), "https://old.example.test");
    let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
    let baseline_revision = baseline["result"]["snapshot"]["revision"].as_u64().unwrap();
    let config_path = server.dir.path().join("router.yaml");
    let before = fs::read_to_string(&config_path).unwrap();

    let switched = dispatch_relay(
        &server,
        &cookie,
        baseline_revision,
        "station.update",
        json!({
            "id":"station-a",
            "name":"Renamed",
            "origin":"https://new.example.test"
        }),
    )
    .await;
    assert_eq!(switched["ok"], true, "{switched}");
    assert_eq!(fs::read_to_string(&config_path).unwrap(), before);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["pending_operation_count"], 0,
        "{snapshot}"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["providers_models"]["dirty"], true,
        "{snapshot}"
    );

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "revision":switched["result"]["revision"],
                "domain":"relay_accounts"
            }),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_eq!(applied["result"]["completed_operations"], 0, "{applied}");
    assert_eq!(
        applied["result"]["domains"],
        json!(["providers_models", "relay_accounts"]),
        "{applied}"
    );
    assert_eq!(
        applied["result"]["revision"],
        baseline_revision + 2,
        "{applied}"
    );
    let stored = fs::read_to_string(&config_path).unwrap();
    assert!(stored.contains("Renamed"), "{stored}");
    assert!(stored.contains("https://new.example.test/v1"), "{stored}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["name"], "Renamed", "{snapshot}");
    assert_eq!(
        provider["api_base"], "https://new.example.test/v1",
        "{snapshot}"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["providers_models"]["dirty"], false,
        "{snapshot}"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["relay_accounts"]["dirty"], false,
        "{snapshot}"
    );
}

#[tokio::test]
async fn relay_apply_leaves_an_unrelated_provider_draft_uncommitted() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let rows = Arc::new(Mutex::new(vec![
        json!({"id":21,"name":"Alpha","group":"g","status":1}),
    ]));
    let router_rows = rows.clone();
    let deleted = Arc::new(AtomicUsize::new(0));
    let router_deleted = deleted.clone();
    let router = Router::new().fallback(move |method: Method, uri: Uri| {
        let rows = router_rows.clone();
        let deleted = router_deleted.clone();
        async move {
            match (method.as_str(), uri.path()) {
                ("GET", "/api/token/") => {
                    let items = rows.lock().unwrap().clone();
                    Json(json!({"data":{"items":items}})).into_response()
                }
                ("DELETE", "/api/token/21") => {
                    deleted.fetch_add(1, SeqCst);
                    rows.lock().unwrap().clear();
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => panic!("unexpected station request {method} {uri}"),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let raw = include_str!("../../config.example.yaml");
    let server = Server::start(raw);
    let cookie = server.login_cookie().await;
    let config_path = server.dir.path().join("router.yaml");
    let original_config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        relay_fixture(server.dir.path()),
        json!({
            "version":3,
            "stations":[{"id":"s","type":"newapi","origin":origin}],
            "accounts":[{
                "id":"a","station_id":"s","type":"newapi","label":"Fixture",
                "login_status":"signed_in","session":{"cookie":"fixture=session"},
                "groups":[{"id":"g","name":"Group"}],
                "resources":[{"id":"newapi-21","name":"Alpha","group_id":"g","enabled":true}]
            }]
        })
        .to_string(),
    )
    .unwrap();

    let provider_edit = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"model.patch",
                    "payload":{
                        "provider_id":"default",
                        "model_id":"a1b2c3d4",
                        "patch":{"enabled":false}
                    }
                }
            }),
        )
        .await;
    assert_eq!(provider_edit["ok"], true, "{provider_edit}");
    let removed = dispatch_relay(
        &server,
        &cookie,
        provider_edit["result"]["revision"].as_u64().unwrap(),
        "api_key.delete",
        json!({"account_id":"a","resource_id":"newapi-21"}),
    )
    .await;
    assert_eq!(removed["ok"], true, "{removed}");

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "revision":removed["result"]["revision"],
                "domain":"relay_accounts"
            }),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_eq!(
        applied["result"]["domains"],
        json!(["relay_accounts"]),
        "{applied}"
    );
    assert_eq!(deleted.load(SeqCst), 1);
    assert_eq!(fs::read_to_string(&config_path).unwrap(), original_config);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["providers_models"]["dirty"], true,
        "{snapshot}"
    );
    task.abort();
}

#[tokio::test]
async fn relay_api_key_delete_applies_provider_dependency_policy() {
    let server = Server::start(&linked_relay_config());
    let cookie = server.login_cookie().await;
    signed_in_relay_fixture(server.dir.path(), "https://old.example.test");
    let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
    let baseline_revision = baseline["result"]["snapshot"]["revision"].as_u64().unwrap();

    let reply = dispatch_relay(
        &server,
        &cookie,
        baseline_revision,
        "api_key.delete",
        json!({
            "account_id":"account-a",
            "resource_id":"newapi-21",
            "dependency_policy":"delete_models"
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(
        reply["result"]["revision"],
        baseline_revision + 1,
        "{reply}"
    );

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let providers = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"];
    assert_eq!(providers.as_array().unwrap().len(), 1, "{snapshot}");
    assert_eq!(providers[0]["name"], "Relay", "{snapshot}");
    assert_eq!(providers[0]["model_count"], 1, "{snapshot}");
    assert_eq!(
        providers[0]["models"][0]["model_name"], "unbound",
        "{snapshot}"
    );
    assert_eq!(providers[0]["key_states"], json!([]), "{snapshot}");
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 1, "{snapshot}");
    assert!(
        relay["accounts"][0]["resources"]
            .as_array()
            .is_some_and(|rows| rows.len() == 1
                && rows[0]["id"] == "newapi-21"
                && rows[0]["pending_delete"] == true
                && rows[0]["pending_operation_kinds"] == json!(["api_key_delete"])),
        "{snapshot}"
    );
}

#[tokio::test]
async fn station_origin_update_projects_to_its_bound_provider() {
    let server = Server::start(&linked_relay_config());
    let cookie = server.login_cookie().await;
    signed_in_relay_fixture(server.dir.path(), "https://old.example.test");
    let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
    let baseline_revision = baseline["result"]["snapshot"]["revision"].as_u64().unwrap();

    let reply = dispatch_relay(
        &server,
        &cookie,
        baseline_revision,
        "station.update",
        json!({
            "id":"station-a",
            "name":"Renamed",
            "origin":"https://new.example.test"
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(
        reply["result"]["revision"],
        baseline_revision + 1,
        "{reply}"
    );

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let providers = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"];
    assert_eq!(providers.as_array().unwrap().len(), 1, "{snapshot}");
    assert_eq!(providers[0]["name"], "Renamed", "{snapshot}");
    assert_eq!(
        providers[0]["api_base"], "https://new.example.test/v1",
        "{snapshot}"
    );
    assert_eq!(
        providers[0]["models"][0]["provider"], "Renamed",
        "{snapshot}"
    );
    assert_eq!(
        providers[0]["models"][1]["provider"], "Renamed",
        "{snapshot}"
    );
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["stations"][0]["name"], "Renamed", "{snapshot}");
    assert_eq!(
        relay["stations"][0]["origin"], "https://new.example.test",
        "{snapshot}"
    );
}

#[tokio::test]
async fn account_delete_detach_clones_the_key_before_removing_the_account() {
    let server = Server::start(&linked_relay_config_with_materialized_key());
    let cookie = server.login_cookie().await;
    signed_in_relay_fixture(server.dir.path(), "https://old.example.test");
    let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
    let baseline_revision = baseline["result"]["snapshot"]["revision"].as_u64().unwrap();

    let reply = dispatch_relay(
        &server,
        &cookie,
        baseline_revision,
        "account.delete",
        json!({"id":"account-a","dependency_policy":"detach"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let providers = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"];
    assert_eq!(
        providers[0]["key_states"].as_array().unwrap().len(),
        1,
        "{snapshot}"
    );
    assert_eq!(
        providers[0]["key_states"][0]["name"], "Alpha-independent",
        "{snapshot}"
    );
    assert_eq!(
        providers[0]["key_states"][0]["source"]["kind"], "independent",
        "{snapshot}"
    );
    assert_eq!(
        providers[0]["models"][0]["api_key_name"], "Alpha-independent",
        "{snapshot}"
    );
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["account_count"], 0, "{snapshot}");
    assert_eq!(relay["station_count"], 0, "{snapshot}");
}

#[tokio::test]
async fn account_delete_rolls_back_when_detach_has_no_materialized_key() {
    let server = Server::start(&linked_relay_config());
    let cookie = server.login_cookie().await;
    signed_in_relay_fixture(server.dir.path(), "https://old.example.test");
    let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
    let baseline_revision = baseline["result"]["snapshot"]["revision"].as_u64().unwrap();

    let reply = dispatch_relay(
        &server,
        &cookie,
        baseline_revision,
        "account.delete",
        json!({"id":"account-a","dependency_policy":"detach"}),
    )
    .await;
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], "domain_error", "{reply}");
    assert_eq!(
        reply["error"]["message"], "Linked model dependency handling could not be completed",
        "{reply}"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["revision"], baseline_revision,
        "{snapshot}"
    );
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["account_count"], 1, "{snapshot}");
    assert_eq!(relay["station_count"], 1, "{snapshot}");
    let providers = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"];
    assert_eq!(
        providers[0]["models"][0]["api_key_name"], "Alpha",
        "{snapshot}"
    );
}

#[tokio::test]
async fn station_update_merge_retargets_and_renames_bound_provider() {
    let server = Server::start(&linked_relay_config());
    let cookie = server.login_cookie().await;
    fs::write(
        relay_fixture(server.dir.path()),
        serde_json::to_vec(&json!({
            "version":3,
            "stations":[
                {"id":"station-a","name":"Old","origin":"https://old.example.test","type":"newapi"},
                {"id":"station-b","name":"Two","origin":"https://two.example.test","type":"newapi"}
            ],
            "accounts":[{
                "id":"account-a",
                "station_id":"station-a",
                "type":"newapi",
                "label":"Alpha",
                "login_status":"signed_in",
                "session":{"cookie":"synthetic=session"},
                "resources":[{"id":"newapi-21","name":"Alpha","enabled":true}]
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let baseline = server.ipc(&cookie, "snapshot", json!({})).await;
    let baseline_revision = baseline["result"]["snapshot"]["revision"].as_u64().unwrap();

    let reply = dispatch_relay(
        &server,
        &cookie,
        baseline_revision,
        "station.update",
        json!({
            "id":"station-a",
            "name":"Merged",
            "origin":"https://two.example.test"
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let providers = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"];
    assert_eq!(providers[0]["name"], "Merged", "{snapshot}");
    assert_eq!(
        providers[0]["api_base"], "https://two.example.test/v1",
        "{snapshot}"
    );
    assert_eq!(
        providers[0]["models"][0]["provider"], "Merged",
        "{snapshot}"
    );
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["station_count"], 1, "{snapshot}");
    assert_eq!(relay["stations"][0]["id"], "station-b", "{snapshot}");
    assert_eq!(relay["stations"][0]["name"], "Merged", "{snapshot}");
    assert_eq!(
        relay["accounts"][0]["station_id"], "station-b",
        "{snapshot}"
    );
}
