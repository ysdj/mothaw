use super::*;

const CONFIG: &str = r#"general_settings: {master_key: client}
providers:
  alpha:
    api_base: https://alpha.example.test/v1
    api_keys: [{name: Main, value: fixture-alpha}]
  beta:
    api_base: https://beta.example.test/v1
    api_keys: [{name: Main, value: fixture-beta}]
model_list:
  - model_name: Public
    litellm_params: {model: openai/actual, order: 0}
    model_info: {id: abcdef01, provider: alpha, api_key_name: Main}
  - model_name: Public
    litellm_params: {model: openai/actual, order: 1}
    model_info: {id: abcdef02, provider: alpha, api_key_name: Main}
  - model_name: Other
    litellm_params: {model: openai/other, order: 2}
    model_info: {id: abcdef03, provider: beta, api_key_name: Main}
"#;

fn edit(revision: u64, action: &str, payload: Value) -> Value {
    json!({"revision":revision,"apply":true,"action":{
        "domain":"providers_models","type":action,"payload":payload
    }})
}

async fn state(server: &Server, cookie: &str) -> Value {
    let reply = server
        .ipc(cookie, "staged", json!({"domains":["providers_models"]}))
        .await;
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}

fn stored(server: &Server) -> Value {
    serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
        .unwrap()
}

async fn assert_clean(server: &Server, cookie: &str, revision: u64) {
    let view = state(server, cookie).await;
    assert_eq!(view["revision"], revision, "{view}");
    assert_eq!(view["drafts"]["providers_models"]["dirty"], false);
    assert_eq!(
        view["drafts"]["providers_models"]["base_revision"],
        revision
    );
    assert_eq!(view["disk"]["providers_models"]["changed"], false);
}

async fn apply_edit(
    server: &Server,
    cookie: &str,
    revision: u64,
    action: &str,
    payload: Value,
) -> u64 {
    let reply = server
        .ipc(cookie, "dispatch", edit(revision, action, payload))
        .await;
    assert_eq!(reply["ok"], true, "{action}: {reply}");
    assert_eq!(
        reply["result"]["action_summary"]["applied"], true,
        "{reply}"
    );
    assert_eq!(reply["result"]["revision"], revision + 1, "{reply}");
    assert_clean(server, cookie, revision + 1).await;
    revision + 1
}

#[tokio::test]
async fn live_station_changes_save_both_documents_and_leave_no_draft() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let path = relay_fixture(server.dir.path());
    fs::write(&path, json!({
        "version":3,
        "stations":[{"id":"site","name":"Station","type":"newapi","origin":"https://test.example.test"}],
        "accounts":[{"id":"account","station_id":"site","type":"newapi","label":"Sample","login_status":"signed_out"}]
    }).to_string()).unwrap();
    let mut rev = apply_edit(&server, &cookie, 0, "provider.add", json!({"provider":{"name":"Wizard","api_base":"https://test.example.test","create_default_api_key":false}})).await;
    rev = apply_edit(
        &server,
        &cookie,
        rev,
        "provider.select_relay_station",
        json!({"provider_id":"Wizard", "station_id":"site"}),
    )
    .await;
    let baseline = fs::read(&path).unwrap();
    let conflict = server
        .ipc(
            &cookie,
            "dispatch",
            edit(
                rev,
                "provider.relay_station_update",
                json!({"id":"site", "name":"alpha"}),
            ),
        )
        .await;
    assert_eq!(conflict["ok"], false);
    assert!(fs::read(&path).unwrap() == baseline);
    assert_clean(&server, &cookie, rev).await;
    rev = apply_edit(
        &server,
        &cookie,
        rev,
        "provider.relay_station_update",
        json!({"id":"site", "name":"New", "origin":"https://updated.example.test"}),
    )
    .await;
    assert_eq!(
        stored(&server)["providers"]["New"]["api_base"],
        "https://updated.example.test"
    );
    let account_doc = || serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(account_doc()["stations"][0]["name"], "New");
    apply_edit(
        &server,
        &cookie,
        rev,
        "provider.relay_account_remove",
        json!({"id":"account","dependency_policy":"detach"}),
    )
    .await;
    assert_eq!(account_doc()["accounts"], json!([]));
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["relay_accounts"]["dirty"],
        false
    );
}

#[tokio::test]
async fn provider_secret_save_updates_routes_without_staging() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let secret = |op: &str, body: Value| {
        server
            .http
            .post(format!("{}/ipc/host/secret/{op}", server.base))
            .header("cookie", &cookie)
            .json(&body)
            .send()
    };
    let lease = secret(
        "capability",
        json!({"domain":"providers_models", "field":"api_key", "target":"alpha\u{1f}Main"}),
    )
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    let result = secret(
        "save",
        json!({"secret_token":lease["secret_token"],"value":"replacement"}),
    )
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(result["present"], true, "{result}");
    assert_clean(&server, &cookie, 1).await;
    let disk = stored(&server);
    assert_eq!(
        disk["providers"]["alpha"]["api_keys"][0]["value"],
        "replacement"
    );
    for row in &disk["model_list"].as_array().unwrap()[..2] {
        assert_eq!(row["litellm_params"]["api_key"], "replacement");
    }
    assert!(
        !server
            .ipc(&cookie, "snapshot", json!({}))
            .await
            .to_string()
            .contains("replacement")
    );
}

#[tokio::test]
async fn immediate_public_edit_is_effective_durable_and_clean_in_one_dispatch() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    // Warm the projected view, so read-after-write also exercises its revision guard.
    assert_eq!(server.ipc(&cookie, "snapshot", json!({})).await["ok"], true);
    apply_edit(
        &server,
        &cookie,
        0,
        "public.model_patch",
        json!({
            "public_model":"Public", "changes":{"new_name":"PUBLIC","max_input_tokens":64000}
        }),
    )
    .await;
    let catalog = server.catalog().await;
    assert!(
        catalog["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "PUBLIC")
    );
    assert!(
        !catalog["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "Public")
    );
    let disk = stored(&server);
    assert_eq!(disk["model_list"][0]["model_name"], "PUBLIC");
    assert_eq!(
        disk["model_list"][1]["model_info"]["max_input_tokens"],
        64000
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["revision"], 1);
    assert_eq!(snapshot["result"]["snapshot"]["projected_revision"], 1);
    assert_eq!(
        snapshot["result"]["snapshot"]["action_summaries"]["providers_models"]["operation_summary"]
            ["applied"],
        true
    );
    let server = server.restart_with(|_| {});
    assert!(
        server.catalog().await["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "PUBLIC")
    );
}

#[tokio::test]
async fn immediate_model_toggle_updates_disabled_sidecar_and_live_catalog() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let mut revision = 0;
    for (id, enabled) in [
        ("abcdef01", false),
        ("abcdef02", false),
        ("abcdef01", true),
        ("abcdef02", true),
    ] {
        revision = apply_edit(
            &server,
            &cookie,
            revision,
            "model.patch",
            json!({
                "provider_id":"alpha","model_id":id,"changes":{"enabled":enabled}
            }),
        )
        .await;
        let catalog = server.catalog().await;
        let available = catalog["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "Public");
        assert_eq!(available, revision != 2);
    }
    assert!(
        !server
            .dir
            .path()
            .join("router.disabled-models.yaml")
            .exists()
    );
    assert_eq!(stored(&server)["model_list"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn immediate_main_page_actions_keep_the_provider_draft_clean() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let mut revision = apply_edit(
        &server,
        &cookie,
        0,
        "model.duplicate",
        json!({
            "provider_id":"alpha", "model_id":"abcdef01"
        }),
    )
    .await;
    assert_eq!(stored(&server)["model_list"].as_array().unwrap().len(), 4);
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "model.add",
        json!({
            "provider_id":"beta", "model":{"public_model":"Added","upstream_model":"openai/added"}
        }),
    )
    .await;
    assert!(
        server.catalog().await["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "Added")
    );
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "routes.reorder_group",
        json!({
            "public_model":"Public","route_ids":["abcdef02","abcdef01"]
        }),
    )
    .await;
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "model.move_provider",
        json!({
            "provider_id":"alpha", "model_id":"abcdef01", "destination_provider_id":"beta"
        }),
    )
    .await;
    let disk = stored(&server);
    let moved = disk["model_list"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model_info"]["id"] == "abcdef01")
        .unwrap();
    assert_eq!(moved["model_info"]["provider"], "beta");
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "provider.key_add",
        json!({
            "provider_id":"beta", "name":"Unused"
        }),
    )
    .await;
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "provider.key_patch",
        json!({
            "provider_id":"beta", "old_name":"Unused", "name":"Unused renamed"
        }),
    )
    .await;
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "provider.key_delete",
        json!({
            "provider_id":"beta", "name":"Unused renamed"
        }),
    )
    .await;
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "provider.patch",
        json!({
            "provider_id":"alpha", "changes":{"name":"renamed"}
        }),
    )
    .await;
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "service_provider.patch",
        json!({
            "provider_id":"renamed", "changes":{"name":"renamed again"}
        }),
    )
    .await;
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "model.delete",
        json!({
            "provider_id":"beta", "model_id":"abcdef01"
        }),
    )
    .await;
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "public.model_delete",
        json!({
            "public_model":"Added"
        }),
    )
    .await;
    revision = apply_edit(
        &server,
        &cookie,
        revision,
        "provider.delete",
        json!({"provider_id":"beta"}),
    )
    .await;
    apply_edit(
        &server,
        &cookie,
        revision,
        "service_provider.delete",
        json!({"provider_id":"renamed again"}),
    )
    .await;
    assert!(stored(&server)["providers"].as_object().unwrap().is_empty());
    assert!(
        server.catalog().await["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn immediate_edit_rebases_nonconflicting_draft_and_skips_conflicts() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let mut staged = edit(
        0,
        "public.model_patch",
        json!({"public_model":"Public","changes":{"new_name":"Draft"}}),
    );
    staged.as_object_mut().unwrap().remove("apply");
    let reply = server.ipc(&cookie, "dispatch", staged).await;
    assert_eq!(reply["ok"], true, "{reply}");
    let applied = server
        .ipc(
            &cookie,
            "dispatch",
            edit(
                1,
                "provider.patch",
                json!({"provider_id":"alpha","changes":{"enabled":false}}),
            ),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["action_summary"]["applied"], true);
    let durable = stored(&server);
    assert_eq!(durable["providers"]["alpha"]["enabled"], false);
    assert_eq!(durable["model_list"][0]["model_name"], "Public");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "alpha")
        .unwrap();
    assert_eq!(provider["enabled"], false);
    assert!(
        provider["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["public_model"] == "Draft")
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
        true
    );

    let conflict = server
        .ipc(
            &cookie,
            "dispatch",
            edit(
                applied["result"]["revision"].as_u64().unwrap(),
                "public.model_patch",
                json!({"public_model":"Public","changes":{"new_name":"External"}}),
            ),
        )
        .await;
    assert_eq!(conflict["error"]["code"], "revision_conflict", "{conflict}");
    assert_eq!(stored(&server)["model_list"][0]["model_name"], "Public");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "alpha")
        .unwrap();
    assert!(
        provider["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["public_model"] == "Draft")
    );
}

#[tokio::test]
async fn immediate_edit_validation_and_unknown_action_fail_without_staging() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let raw = fs::read(server.dir.path().join("router.yaml")).unwrap();
    for (action, payload) in [
        (
            "model.patch",
            json!({"provider_id":"alpha","model_id":"abcdef01","changes":{"max_concurrency":4097}}),
        ),
        (
            "public.model_patch",
            json!({"public_model":"Public","changes":{"new_name":"Changed","max_input_tokens":"invalid"}}),
        ),
        (
            "provider.patch",
            json!({"provider_id":"alpha","changes":{"api_base":"not a url"}}),
        ),
        ("not.an.action", json!({})),
        ("provider.add", json!({"name":"unfinished wizard"})),
        ("model.add_many", json!({"provider_id":"alpha","models":[]})),
    ] {
        let reply = server
            .ipc(&cookie, "dispatch", edit(0, action, payload))
            .await;
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["retryable"], false);
        assert_eq!(
            fs::read(server.dir.path().join("router.yaml")).unwrap(),
            raw
        );
        assert_clean(&server, &cookie, 0).await;
    }
}

#[tokio::test]
async fn immediate_flag_is_explicit_and_rejected_outside_provider_dispatch() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    for params in [
        json!({"apply":true,"action":{"domain":"language","type":"set_apply","payload":{"language":"en"}}}),
        json!({"apply":true,"revision":0,"action":{"type":"service.stop"}}),
        json!({"apply":true,"revision":0,"action":{"domain":"providers_models","type":"probe","payload":{}}}),
        json!({"apply":true,"revision":0,"action":{"domain":"providers_models","type":"provider.clear_key","payload":{"provider_id":"alpha"}}}),
        json!({"apply":true,"action":{"domain":"providers_models","type":"model.delete","payload":{"model_id":"abcdef01"}}}),
        json!({"apply":false,"revision":0,"action":{"domain":"providers_models","type":"model.delete","payload":{"model_id":"abcdef01"}}}),
    ] {
        let reply = server.ipc(&cookie, "dispatch", params).await;
        assert_eq!(reply["error"]["code"], "invalid_request", "{reply}");
    }
    assert_eq!(
        server
            .ipc(
                &cookie,
                "apply",
                json!({"revision":0,"domain":"providers_models","apply":true})
            )
            .await["error"]["code"],
        "invalid_request"
    );
    assert_clean(&server, &cookie, 0).await;
    assert_eq!(stored(&server)["model_list"].as_array().unwrap().len(), 3);
    // Use the same normalization as ordinary dispatch, not just exact dotted spellings.
    apply_edit(
        &server,
        &cookie,
        0,
        "  MoDeL/PATCH  ",
        json!({
            "provider_id":"alpha","model_id":"abcdef01","changes":{"order":7}
        }),
    )
    .await;
}

#[tokio::test]
async fn immediate_edit_rejects_stale_revision_without_changes() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    apply_edit(
        &server,
        &cookie,
        0,
        "public.model_patch",
        json!({"public_model":"Public","changes":{"new_name":"Current"}}),
    )
    .await;
    let raw = fs::read(server.dir.path().join("router.yaml")).unwrap();
    let reply = server
        .ipc(
            &cookie,
            "dispatch",
            edit(
                0,
                "public.model_patch",
                json!({
                    "public_model":"Current","changes":{"new_name":"Stale"}
                }),
            ),
        )
        .await;
    assert_eq!(reply["error"]["code"], "revision_conflict", "{reply}");
    assert_eq!(reply["error"]["retryable"], false);
    assert_eq!(
        fs::read(server.dir.path().join("router.yaml")).unwrap(),
        raw
    );
    assert_clean(&server, &cookie, 1).await;
}

#[tokio::test]
async fn immediate_edit_preserves_external_config_and_disabled_bytes() {
    for sidecar in [false, true] {
        let server = Server::start(CONFIG);
        let cookie = server.login_cookie().await;
        let path = server.dir.path().join(if sidecar {
            "router.disabled-models.yaml"
        } else {
            "router.yaml"
        });
        let external = if sidecar {
            "disabled_model_list: []\n# external sidecar\n".to_owned()
        } else {
            CONFIG.replace("model_name: Public", "model_name: External")
        };
        fs::write(&path, &external).unwrap();
        let reply = server
            .ipc(
                &cookie,
                "dispatch",
                edit(
                    0,
                    "public.model_patch",
                    json!({
                        "public_model":"Public","changes":{"new_name":"Must not commit"}
                    }),
                ),
            )
            .await;
        assert_eq!(reply["error"]["code"], "revision_conflict", "{reply}");
        assert_eq!(fs::read_to_string(&path).unwrap(), external);
        // The normal disk watcher may publish the external edit before this
        // read. A rejected dispatch must never publish its own candidate.
        let catalog = server.catalog().await;
        let models = catalog["data"].as_array().unwrap();
        assert!(models.iter().all(|model| model["id"] != "Must not commit"));
        assert!(
            models.iter().any(|model| {
                model["id"] == "Public" || (!sidecar && model["id"] == "External")
            })
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), external);
        if sidecar {
            assert_eq!(
                fs::read_to_string(server.dir.path().join("router.yaml")).unwrap(),
                CONFIG
            );
        }
    }
}

#[tokio::test]
async fn legacy_dispatch_remains_staged_until_explicit_apply() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let mut params = edit(
        0,
        "public.model_patch",
        json!({"public_model":"Public","changes":{"new_name":"Staged"}}),
    );
    params.as_object_mut().unwrap().remove("apply");
    let staged = server.ipc(&cookie, "dispatch", params).await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_ne!(staged["result"]["action_summary"]["applied"], true);
    assert_eq!(
        fs::read_to_string(server.dir.path().join("router.yaml")).unwrap(),
        CONFIG
    );
    assert!(
        server.catalog().await["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "Public")
    );
    assert_eq!(
        state(&server, &cookie).await["drafts"]["providers_models"]["dirty"],
        true
    );
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":1}),
        )
        .await;
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_clean(&server, &cookie, 2).await;
    assert!(
        server.catalog().await["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "Staged")
    );
}

#[tokio::test]
async fn relay_resource_chooser_acquires_and_saves_without_a_draft() {
    use axum::{
        Json, Router,
        http::HeaderMap,
        routing::{get, post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use tokio::sync::Notify;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let key_reads = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let authorized = Arc::new(AtomicBool::new(false));
    let observed_reads = key_reads.clone();
    let observed_start = started.clone();
    let observed_release = release.clone();
    let observed_auth = authorized.clone();
    let station = Router::new()
        .route("/api/token/", get(|| async { Json(json!({"success":true,"data":{
            "items":[{"id":21,"name":"Chosen","status":1,"group":"g"}],"total":1
        }})) }))
        .route("/api/token/21/key", post(move || {
            let reads = observed_reads.clone();
            let started = observed_start.clone();
            let release = observed_release.clone();
            async move {
                reads.fetch_add(1, Ordering::SeqCst);
                started.notify_one();
                release.notified().await;
                Json(json!({"success":true,"data":{"key":"sk-chooser-fixture"}}))
            }
        }))
        .route("/v1/chat/completions", post(move |headers: HeaderMap| {
            let authorized = observed_auth.clone();
            async move {
                authorized.store(headers.get("authorization").is_some_and(|value| value == "Bearer sk-chooser-fixture"), Ordering::SeqCst);
                Json(json!({"id":"fixture","object":"chat.completion","model":"actual","choices":[{
                    "index":0,"message":{"role":"assistant","content":"fixture response"},"finish_reason":"stop"
                }]}))
            }
        }));
    let mock = tokio::spawn(async move { axum::serve(listener, station).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let config = json!({
        "general_settings":{"master_key":"client"},
        "providers":{"Relay":{"api_base":format!("{origin}/v1"),"api_keys":[]}},
        "model_list":[{"model_name":"Public","litellm_params":{"model":"openai/actual"},"model_info":{"id":"abcdef01","provider":"Relay"}}]
    }).to_string();
    fs::write(dir.path().join("router.yaml"), &config).unwrap();
    fs::write(relay_fixture(dir.path()), json!({
        "version":3,"stations":[{"id":"station","name":"Fixture","type":"newapi","origin":origin}],
        "accounts":[{"id":"account","station_id":"station","type":"newapi","label":"Fixture","login_status":"signed_in",
            "session":{"cookie":"fixture=session"},"groups":[{"id":"g","name":"Group"}],
            "resources":[{"id":"newapi-21","name":"Chosen","enabled":true,"group_id":"g","api_base":format!("{origin}/v1")}]}]
    }).to_string()).unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let params = edit(
        0,
        "model.select_relay_resource",
        json!({
            "provider_id":"Relay","model_id":"abcdef01","station_id":"station","account_id":"account","resource_id":"newapi-21"
        }),
    );
    let request = server.http.post(format!("{}/ipc", server.base))
        .header("cookie", &cookie)
        .json(&json!({"protocol_version":1,"request_id":uuid::Uuid::new_v4().simple().to_string(),"method":"dispatch",
            "params":params}));
    let applying =
        tokio::spawn(async move { request.send().await.unwrap().json::<Value>().await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
        .await
        .unwrap();
    // Acquiring the remote key must not hold Core while the fixture waits.
    let snapshot = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        server.ipc(&cookie, "snapshot", json!({})),
    )
    .await
    .unwrap();
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    assert_eq!(snapshot["result"]["snapshot"]["revision"], 0);
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
        false
    );
    assert_eq!(
        fs::read_to_string(server.dir.path().join("router.yaml")).unwrap(),
        config
    );
    release.notify_one();
    let applied = tokio::time::timeout(std::time::Duration::from_secs(15), applying)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        applied["result"]["action_summary"]["applied"], true,
        "{applied}"
    );
    assert_clean(&server, &cookie, 1).await;
    assert_eq!(key_reads.load(Ordering::SeqCst), 1);
    let disk = stored(&server);
    assert!(
        disk["providers"]["Relay"]["api_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key["value"] == "sk-chooser-fixture")
    );
    assert_eq!(
        disk["model_list"][0]["model_info"]["api_key_name"],
        "Chosen"
    );
    let reply = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({"model":"Public","messages":[{"role":"user","content":"fixture request"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    assert!(authorized.load(Ordering::SeqCst));
    let restarted = server.restart_with(|_| {});
    assert!(
        stored(&restarted)["providers"]["Relay"]["api_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key["value"] == "sk-chooser-fixture")
    );
    assert_eq!(restarted.catalog().await["data"][0]["id"], "Public");
    mock.abort();
}

#[tokio::test]
async fn enabling_a_provider_materializes_its_newly_active_relay_binding() {
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let authorized = Arc::new(AtomicBool::new(false));
    let observed = authorized.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Router::new().route("/v1/chat/completions", post(move |headers: HeaderMap| {
        let observed = observed.clone();
        async move {
            observed.store(headers.get("authorization").is_some_and(|value| value == "Bearer sk-activation-fixture"), Ordering::SeqCst);
            Json(json!({"id":"fixture","object":"chat.completion","choices":[{
                "index":0,"message":{"role":"assistant","content":"fixture response"},"finish_reason":"stop"
            }]}))
        }
    }));
    let mock = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), json!({
        "general_settings":{"master_key":"client"},
        "providers":{"Relay":{"enabled":false,"api_base":format!("{origin}/v1"),"api_keys":[{"name":"Main","value":"fixture-main"}],
            "x-young-router-relay-keys":{"version":1,"slots":[
                {"id":"chosen","api_key_name":"Chosen","source":{"kind":"relay","station_id":"station","account_id":"account","resource_id":"newapi-21"}},
                {"id":"unused","api_key_name":"Unused","source":{"kind":"relay","station_id":"station","account_id":"account","resource_id":"newapi-22"}}
            ]}}},
        "model_list":[{"model_name":"Public","litellm_params":{"model":"openai/actual"},
            "model_info":{"id":"abcdef01","provider":"Relay","api_key_name":"Chosen","x-young-router-provider-key-id":"chosen"}}]
    }).to_string()).unwrap();
    fs::write(relay_fixture(dir.path()), json!({
        "version":3,"stations":[{"id":"station","type":"newapi","origin":origin}],
        "accounts":[{"id":"account","station_id":"station","type":"newapi","label":"Fixture","login_status":"signed_in","resource_keys":{"newapi-21":"sk-activation-fixture"}}]
    }).to_string()).unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    assert!(
        server.catalog().await["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    apply_edit(
        &server,
        &cookie,
        0,
        "provider.patch",
        json!({"provider_id":"Relay","changes":{"enabled":true}}),
    )
    .await;
    let disk = stored(&server);
    assert!(
        disk["providers"]["Relay"]["api_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key["name"] == "Chosen")
    );
    assert!(
        !disk["providers"]["Relay"]["api_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key["name"] == "Unused")
    );
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({"model":"Public","messages":[{"role":"user","content":"fixture request"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(authorized.load(Ordering::SeqCst));
    let restarted = server.restart_with(|_| {});
    assert_eq!(restarted.catalog().await["data"][0]["id"], "Public");
    mock.abort();
}

#[tokio::test]
async fn an_unbound_wizard_credential_does_not_block_other_sessions_live_edits() {
    let server = Server::start(CONFIG);
    let wizard = server.login_cookie().await;
    let editor = server.login_cookie().await;
    let capability: Value = server.http.post(format!("{}/ipc/host/secret/capability", server.base))
        .header("cookie", &wizard)
        .json(&json!({"domain":"providers_models","field":"api_key","target":"__wizard_provider__abandoned"}))
        .send().await.unwrap().json().await.unwrap();
    let staged: Value = server
        .http
        .post(format!("{}/ipc/host/secret/stage", server.base))
        .header("cookie", &wizard)
        .json(&json!({"secret_token":capability["secret_token"],"value":"sk-wizard-fixture"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(staged["present"], true, "{staged}");
    let revision = staged["revision"].as_u64().unwrap();
    assert_eq!(
        state(&server, &editor).await["drafts"]["providers_models"]["dirty"],
        false
    );
    let revision = apply_edit(
        &server,
        &editor,
        revision,
        "model.patch",
        json!({
            "provider_id":"beta","model_id":"abcdef03","changes":{"remark":"another session"}
        }),
    )
    .await;
    let reply = server.ipc(&editor, "dispatch", json!({"revision":revision,"action":{
        "domain":"providers_models","type":"provider.delete","payload":{"provider_id":"beta"}
    }})).await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(!stored(&server).to_string().contains("sk-wizard-fixture"));
    let logout = server
        .http
        .post(format!("{}/ipc/web/logout", server.base))
        .header("cookie", &wizard)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), 200);
    apply_edit(
        &server,
        &editor,
        reply["result"]["revision"].as_u64().unwrap(),
        "model.patch",
        json!({
            "provider_id":"alpha","model_id":"abcdef01","changes":{"remark":"after logout"}
        }),
    )
    .await;
}

#[tokio::test]
async fn unrelated_live_edits_preserve_inflight_probes_and_completed_overlays() {
    use axum::{Json, Router, routing::post};
    use std::sync::Arc;
    use tokio::sync::{Notify, Semaphore};

    let started = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let observed_start = started.clone();
    let observed_release = release.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Router::new().route("/v1/chat/completions", post(move || {
        let started = observed_start.clone();
        let release = observed_release.clone();
        async move {
            started.notify_one();
            release.acquire().await.unwrap().forget();
            Json(json!({"choices":[{"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}))
        }
    }));
    let mock = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = CONFIG.replace("https://alpha.example.test/v1", &format!("{origin}/v1"));
    let server = Server::start(&config);
    let cookie = server.login_cookie().await;
    let request = server.http.post(format!("{}/ipc", server.base)).header("cookie", &cookie)
        .json(&json!({"protocol_version":1,"request_id":"delayed-probe","method":"probe","params":{
            "domain":"providers_models","provider_id":"alpha","model_id":"abcdef01","kind":"reachability"
        }}));
    let probe =
        tokio::spawn(async move { request.send().await.unwrap().json::<Value>().await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
        .await
        .unwrap();
    let revision = apply_edit(
        &server,
        &cookie,
        0,
        "model.patch",
        json!({
            "provider_id":"beta","model_id":"abcdef03","changes":{"remark":"during another probe"}
        }),
    )
    .await;
    release.add_permits(1);
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), probe)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["available"], true, "{result}");
    assert_ne!(result["result"]["status"], "cancelled");
    let before = server.ipc(&cookie, "snapshot", json!({})).await["result"]["snapshot"]["domains"]
        ["providers_models"]
        .clone();
    assert!(before.to_string().contains("Model probe completed"));
    let revision = apply_edit(
        &server,
        &cookie,
        revision,
        "model.patch",
        json!({
            "provider_id":"beta","model_id":"abcdef03","changes":{"order":7}
        }),
    )
    .await;
    let after = server.ipc(&cookie, "snapshot", json!({})).await["result"]["snapshot"]["domains"]["providers_models"].clone();
    assert!(after.to_string().contains("Model probe completed"));
    let revision = apply_edit(
        &server,
        &cookie,
        revision,
        "model.patch",
        json!({
            "provider_id":"alpha","model_id":"abcdef01","changes":{"upstream_model":"changed"}
        }),
    )
    .await;
    assert!(route_probe(&server, &cookie, "abcdef01").await.is_null());
    let request = server.http.post(format!("{}/ipc", server.base)).header("cookie", &cookie)
        .json(&json!({"protocol_version":1,"request_id":"changed-probe","method":"probe","params":{
            "domain":"providers_models","provider_id":"alpha","model_id":"abcdef01","kind":"reachability"
        }}));
    let probe =
        tokio::spawn(async move { request.send().await.unwrap().json::<Value>().await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
        .await
        .unwrap();
    apply_edit(
        &server,
        &cookie,
        revision,
        "model.patch",
        json!({
            "provider_id":"alpha","model_id":"abcdef01","changes":{"upstream_model":"changed-again"}
        }),
    )
    .await;
    release.add_permits(1);
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), probe)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["status"], "cancelled", "{result}");
    assert!(route_probe(&server, &cookie, "abcdef01").await.is_null());
    mock.abort();
}

async fn route_probe(server: &Server, cookie: &str, id: &str) -> Value {
    let snapshot = server.ipc(cookie, "snapshot", json!({})).await;
    snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|provider| provider["models"].as_array().unwrap())
        .find(|model| model["id"] == id)
        .unwrap()["probe"]
        .clone()
}

#[tokio::test]
async fn completed_probe_overlay_survives_the_first_route_key_normalization() {
    use axum::{Json, Router, routing::post};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route("/v1/chat/completions", post(|| async {
        Json(json!({"choices":[{"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}))
    }));
    let mock = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = CONFIG.replace("https://alpha.example.test/v1", &format!("{origin}/v1"));
    let server = Server::start(&config);
    let cookie = server.login_cookie().await;
    assert!(
        stored(&server)["model_list"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["model_info"]["route_key"].is_null())
    );
    let result = server.ipc(&cookie, "probe", json!({
        "domain":"providers_models","provider_id":"alpha","model_id":"abcdef01","kind":"reachability"
    })).await;
    assert_eq!(result["result"]["available"], true, "{result}");
    let before = route_probe(&server, &cookie, "abcdef01").await;
    assert_eq!(before["detail"], "Model probe completed");
    apply_edit(
        &server,
        &cookie,
        0,
        "model.patch",
        json!({
            "provider_id":"beta","model_id":"abcdef03","changes":{"remark":"first normalization"}
        }),
    )
    .await;
    assert!(
        stored(&server)["model_list"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["model_info"]["route_key"].is_string())
    );
    assert_eq!(route_probe(&server, &cookie, "abcdef01").await, before);
    mock.abort();
}

const UNRESOLVED: &str = r#"    x-young-router-relay-keys:
      version: 1
      slots:
        - id: unused-linked-slot
          api_key_name: Unused linked key
          source: {kind: relay, station_id: missing-station, account_id: missing-account, resource_id: newapi-999}
"#;

#[tokio::test]
async fn immediate_edits_preserve_unrelated_unresolved_relay_slots() {
    let config = CONFIG.replace("model_list:\n", &format!("{UNRESOLVED}model_list:\n"));
    let server = Server::start(&config);
    let cookie = server.login_cookie().await;
    let unresolved = stored(&server)["providers"]["beta"]["x-young-router-relay-keys"].clone();
    let revision = apply_edit(
        &server,
        &cookie,
        0,
        "public.model_patch",
        json!({"public_model":"Public","changes":{"new_name":"Changed"}}),
    )
    .await;
    let revision = apply_edit(
        &server,
        &cookie,
        revision,
        "provider.patch",
        json!({"provider_id":"beta","changes":{"name":"renamed"}}),
    )
    .await;
    assert_eq!(
        stored(&server)["providers"]["renamed"]["x-young-router-relay-keys"],
        unresolved
    );
    assert_eq!(
        stored(&server)["providers"]["renamed"]["api_keys"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        server.catalog().await["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "Changed")
    );
    let before = fs::read(server.dir.path().join("router.yaml")).unwrap();
    let rejected = server.ipc(&cookie, "dispatch", edit(revision, "model.patch", json!({
        "provider_id":"renamed", "model_id":"abcdef03", "changes":{"provider_key_id":"unused-linked-slot"}
    }))).await;
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(
        fs::read(server.dir.path().join("router.yaml")).unwrap(),
        before
    );
    assert_clean(&server, &cookie, revision).await;
}

#[tokio::test]
async fn immediate_batch_delete_is_atomic_durable_and_revision_guarded() {
    for action in ["model.delete_many", "delete_models"] {
        let server = Server::start(CONFIG);
        let cookie = server.login_cookie().await;
        let raw = fs::read(server.dir.path().join("router.yaml")).unwrap();
        for payload in [
            json!({"provider_id":"alpha","model_ids":["abcdef01",null]}),
            json!({"provider_id":"alpha","model_ids":[]}),
            json!({"provider_id":"alpha","model_ids":["unknown"]}),
        ] {
            let rejected = server
                .ipc(&cookie, "dispatch", edit(0, action, payload))
                .await;
            assert_eq!(rejected["ok"], false, "{rejected}");
            assert_eq!(
                fs::read(server.dir.path().join("router.yaml")).unwrap(),
                raw
            );
            assert_clean(&server, &cookie, 0).await;
        }
        apply_edit(
            &server,
            &cookie,
            0,
            action,
            json!({"provider_id":"alpha","model_ids":["abcdef01","abcdef02"]}),
        )
        .await;
        let rows = stored(&server)["model_list"].as_array().unwrap().clone();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["model_info"]["id"], "abcdef03");
        let catalog = server.catalog().await;
        assert_eq!(catalog["data"].as_array().unwrap().len(), 1);
        assert_eq!(catalog["data"][0]["id"], "Other");
        let after = fs::read(server.dir.path().join("router.yaml")).unwrap();
        let stale = server
            .ipc(
                &cookie,
                "dispatch",
                edit(
                    0,
                    action,
                    json!({"provider_id":"beta","model_ids":["abcdef03"]}),
                ),
            )
            .await;
        assert_eq!(stale["error"]["code"], "revision_conflict", "{stale}");
        assert_eq!(
            fs::read(server.dir.path().join("router.yaml")).unwrap(),
            after
        );
        assert_clean(&server, &cookie, 1).await;
        let restarted = server.restart_with(|_| {});
        assert_eq!(restarted.catalog().await["data"][0]["id"], "Other");
    }
}

#[tokio::test]
async fn immediate_batch_delete_and_legacy_deletions_refuse_existing_provider_drafts() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let mut staged = edit(
        0,
        "public.model_patch",
        json!({"public_model":"Public","changes":{"new_name":"Draft"}}),
    );
    staged.as_object_mut().unwrap().remove("apply");
    assert_eq!(server.ipc(&cookie, "dispatch", staged).await["ok"], true);
    let before = state(&server, &cookie).await;
    let raw = fs::read(server.dir.path().join("router.yaml")).unwrap();
    for action in [
        "model.delete_many",
        "delete_models",
        "provider.delete",
        "delete_provider",
        "service_provider.delete",
        "service_delete_provider",
        "provider.relay_key_delete",
    ] {
        let mut params = edit(
            1,
            action,
            json!({"provider_id":"alpha","model_ids":["abcdef01","abcdef02"]}),
        );
        if !matches!(action, "model.delete_many" | "delete_models") {
            params.as_object_mut().unwrap().remove("apply");
        }
        let rejected = server.ipc(&cookie, "dispatch", params).await;
        assert_eq!(rejected["error"]["code"], "unapplied_changes", "{rejected}");
        assert_eq!(state(&server, &cookie).await, before);
        assert_eq!(
            fs::read(server.dir.path().join("router.yaml")).unwrap(),
            raw
        );
        assert_eq!(server.catalog().await["data"][0]["id"], "Public");
    }
}

#[tokio::test]
async fn immediate_persistence_failure_does_not_leave_a_new_draft() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let metadata = server.dir.path().join(".litellm-runtime/core-state.json");
    if metadata.exists() {
        fs::remove_file(&metadata).unwrap();
    }
    fs::create_dir(&metadata).unwrap();
    let rejected = server
        .ipc(
            &cookie,
            "dispatch",
            edit(
                0,
                "model.patch",
                json!({
                    "provider_id":"alpha","model_id":"abcdef01","changes":{"enabled":false}
                }),
            ),
        )
        .await;
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["error"]["retryable"], false);
    assert_eq!(
        fs::read_to_string(server.dir.path().join("router.yaml")).unwrap(),
        CONFIG
    );
    assert!(
        !server
            .dir
            .path()
            .join("router.disabled-models.yaml")
            .exists()
    );
    assert_clean(&server, &cookie, 0).await;
}
