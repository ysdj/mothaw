use super::*;

#[tokio::test]
async fn native_provider_key_read_uses_the_stable_key_id_target() {
    let raw = "general_settings: {master_key: client}\nproviders:\n  demo:\n    enabled: true\n    api_base: http://127.0.0.1:9/v1\n    api_keys: [{name: primary, value: local-synthetic-key}]\nmodel_list: []\n";
    let server = Server::start(raw);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    assert!(!snapshot.to_string().contains("local-synthetic-key"));
    let key_id =
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["key_states"]
            [0]["id"]
            .as_str()
            .unwrap();
    let target = format!("demo\x1fid\x1f{key_id}");
    let capability = server
        .http
        .post(format!("{}/ipc/host/secret/read-capability", server.base))
        .header("cookie", &cookie)
        .json(&json!({"domain":"providers_models","field":"api_key","target":target}))
        .send()
        .await
        .unwrap();
    assert_eq!(capability.status(), reqwest::StatusCode::OK);
    let capability = capability.json::<Value>().await.unwrap();
    assert_eq!(capability["present"], true, "{capability}");
    let read = server
        .http
        .post(format!("{}/ipc/host/secret/read", server.base))
        .header("cookie", &cookie)
        .json(&json!({"secret_read_token":capability["secret_read_token"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), reqwest::StatusCode::OK);
    assert_eq!(
        read.json::<Value>().await.unwrap()["value"],
        "local-synthetic-key"
    );
}

#[tokio::test]
async fn native_imported_relay_key_is_readable_before_station_resources_load() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  Relay:
    api_base: http://127.0.0.1:9/v1
    api_keys: [{name: Primary, value: local-relay-test-key}]
    x-young-router-provider-source: {kind: relay, station_id: station-a}
    x-young-router-relay-keys:
      version: 1
      slots:
        - id: slot-a
          api_key_name: Primary
          source: {kind: relay, station_id: station-a, account_id: account-a, resource_id: resource-a}
model_list: []
"#;
    let server = Server::start(raw);
    let cookie = server.login_cookie().await;
    let target = "Relay\x1fid\x1fslot-a";
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true);
    assert!(!snapshot.to_string().contains("local-relay-test-key"));
    let capability = server
        .http
        .post(format!("{}/ipc/host/secret/read-capability", server.base))
        .header("cookie", &cookie)
        .json(&json!({
            "domain":"providers_models", "field":"api_key", "target":target
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(capability.status(), reqwest::StatusCode::OK);
    let capability = capability.json::<Value>().await.unwrap();
    assert_eq!(capability["present"], true);
    let read = server
        .http
        .post(format!("{}/ipc/host/secret/read", server.base))
        .header("cookie", &cookie)
        .json(&json!({"secret_read_token":capability["secret_read_token"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), reqwest::StatusCode::OK);
    assert_eq!(
        read.json::<Value>().await.unwrap()["value"],
        "local-relay-test-key"
    );
}

#[tokio::test]
async fn deleting_a_provided_relay_key_stages_remote_delete_and_disables_linked_routes() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let deletes = Arc::new(AtomicUsize::new(0));
    let calls = deletes.clone();
    let remote = Router::new().fallback(move |method: Method, uri: Uri| {
        let calls = calls.clone();
        async move {
            match (method, uri.path()) {
                (Method::GET, "/api/token/") => {
                    let items = if calls.load(Ordering::SeqCst) == 0 {
                        json!([{"id":21,"name":"Alpha","status":1}])
                    } else {
                        json!([])
                    };
                    Json(json!({"data":{"items":items}})).into_response()
                }
                (Method::DELETE, "/api/token/21") => {
                    calls.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT.into_response()
                }
                (method, path) => panic!("unexpected remote request {method} {path}"),
            }
        }
    });
    let remote_task = tokio::spawn(async move { axum::serve(listener, remote).await.unwrap() });
    let raw = r#"
general_settings: {master_key: client}
providers:
  Relay:
    enabled: true
    api_base: http://relay.fixture/v1
    api_keys: []
    x-young-router-provider-source: {kind: relay, station_id: station-a}
    x-young-router-relay-keys:
      version: 1
      slots:
        - id: slot-a
          api_key_name: Alpha
          source: {kind: relay, station_id: station-a, account_id: account-a, resource_id: newapi-21}
model_list:
  - model_name: served
    litellm_params: {model: openai/served}
    model_info: {id: a1b2c3d4, provider: Relay, x-young-router-provider-key-id: slot-a, api_key_name: Alpha}
  - model_name: unrelated
    litellm_params: {model: openai/unrelated}
    model_info: {id: a1b2c3d5, provider: Relay}
"#
    .replace("http://relay.fixture", &origin);
    let server = Server::start(&raw);
    let relay = relay_fixture(server.dir.path());
    fs::write(
        relay,
        serde_json::to_vec(&json!({
            "version":3,
            "stations":[{"id":"station-a","type":"newapi","origin":origin}],
            "accounts":[{"id":"account-a","station_id":"station-a","type":"newapi","label":"Alpha","login_status":"signed_in","session":{"cookie":"synthetic=session"},"groups":[{"id":"g","name":"Group"}],"resources":[{"id":"newapi-21","name":"Alpha","enabled":true}]}]
        }))
        .unwrap(),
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
                    "type":"provider.relay_key_delete",
                    "payload":{
                        "provider_id":"Relay",
                        "source":{"station_id":"station-a","account_id":"account-a","resource_id":"newapi-21"}
                    }
                }
            }),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        result["result"]["action_summary"]["detached_disabled_models"],
        1
    );
    let router: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(router["model_list"][0]["model_info"]["id"], "a1b2c3d5");
    let disabled: Value = serde_yaml::from_str(
        &fs::read_to_string(server.dir.path().join("router.disabled-models.yaml")).unwrap(),
    )
    .unwrap();
    let detached = &disabled["disabled_model_list"][0];
    assert_eq!(detached["model_info"]["id"], "a1b2c3d4");
    assert!(
        detached["model_info"]
            .get("x-young-router-provider-key-id")
            .is_none()
    );
    assert!(detached["model_info"].get("api_key_name").is_none());
    assert!(detached["litellm_params"].get("api_key").is_none());
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let pending =
        &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["pending_operations"];
    assert!(
        pending.as_array().unwrap().iter().any(|op| {
            op["kind"] == "api_key_delete"
                && op["account_id"] == "account-a"
                && op["resource_id"] == "newapi-21"
                && op["dependency_policy"] == "detach_disabled"
        }),
        "{snapshot}"
    );
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"relay_accounts","revision":result["result"]["revision"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_eq!(applied["result"]["pending_operations"], 0, "{applied}");
    assert_eq!(
        deletes.load(Ordering::SeqCst),
        1,
        "Relay resource was not deleted"
    );
    let completed = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        completed["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["resources"],
        json!([]),
        "{completed}"
    );
    assert_eq!(
        completed["result"]["snapshot"]["domains"]["relay_accounts"]["pending_operation_count"], 0,
        "{completed}"
    );
    remote_task.abort();
}

fn revision(reply: &Value) -> u64 {
    reply["result"]["revision"].as_u64().expect("revision")
}

#[tokio::test]
async fn provider_workspace_routes_routes_move_and_service_catalog_actions() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  demo:
    enabled: true
    api_base: https://demo.example/v1
    api_keys: [{name: primary, value: demo-secret}]
  backup:
    enabled: true
    api_base: https://backup.example/v1
    api_keys: [{name: backup-key, value: backup-secret}]
  "WorkBuddy QA":
    enabled: true
    api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_BASE
    api_keys: [{name: WorkBuddy, value: os.environ/YOUNG_ROUTER_WORKBUDDY_KEY}]
    x-young-router-provider-auth: {kind: workbuddy_login, credential_ref: workbuddy}
    auth_accounts: [{ref: workbuddy, label: WorkBuddy, enabled: true}]
model_list:
  - model_name: shared
    litellm_params: {model: openai/first}
    model_info: {id: a1b2c3d4, provider: demo, api_key_name: primary, order: 2}
  - model_name: shared
    litellm_params: {model: openai/second}
    model_info: {id: a1b2c3d5, provider: backup, api_key_name: backup-key, order: 0}
  - model_name: delete-me
    litellm_params: {model: openai/delete-me}
    model_info: {id: a1b2c3d6, provider: demo, api_key_name: primary, order: 0}
"#;
    let server = Server::start(raw);
    let cookie = server.login_cookie().await;

    let reordered = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"routes.reorder_group",
                    "payload":{"public_model":"shared","route_ids":["a1b2c3d4","a1b2c3d5"]}
                }
            }),
        )
        .await;
    assert_eq!(reordered["ok"], true, "{reordered}");
    let mut current = revision(&reordered);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let providers = snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap();
    let routes: Vec<_> = providers
        .iter()
        .flat_map(|provider| provider["models"].as_array().unwrap())
        .collect();
    assert_eq!(
        routes
            .iter()
            .find(|model| model["id"] == "a1b2c3d4")
            .unwrap()["order"],
        0
    );
    assert_eq!(
        routes
            .iter()
            .find(|model| model["id"] == "a1b2c3d5")
            .unwrap()["order"],
        1
    );

    let moved = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":current,
                "action":{
                    "domain":"providers_models",
                    "type":"model.patch",
                    "payload":{
                        "provider_id":"demo",
                        "model_id":"a1b2c3d4",
                        "patch":{
                            "destination_provider_id":"backup",
                            "api_key_name":"backup-key",
                            "order_mode":"relay_multiplier",
                            "manual_order":3
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(moved["ok"], true, "{moved}");
    current = revision(&moved);

    let deleted = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":current,
                "action":{
                    "domain":"providers_models",
                    "type":"model.delete_many",
                    "payload":{"provider_id":"demo","model_ids":["a1b2c3d6"]}
                }
            }),
        )
        .await;
    assert_eq!(deleted["ok"], true, "{deleted}");
    current = revision(&deleted);

    let imported = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":current,
                "action":{
                    "domain":"providers_models",
                    "type":"model.import_service_catalog",
                    "payload":{
                        "provider_id":"backup",
                        "models":[{
                            "name":"wb-chat",
                            "upstream_model":"wb-chat",
                            "enabled":true,
                            "order":0,
                            "api_key_name":"backup-key",
                            "credit_multiplier":0.2,
                            "account_ref":"account-1"
                        }]
                    }
                }
            }),
        )
        .await;
    assert_eq!(imported["ok"], true, "{imported}");
    current = revision(&imported);

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let providers = snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap();
    let demo = providers.iter().find(|row| row["id"] == "demo").unwrap();
    assert!(
        demo["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|model| model["id"] != "a1b2c3d6")
    );
    assert!(
        demo["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|model| model["id"] != "a1b2c3d4")
    );
    let backup = providers.iter().find(|row| row["id"] == "backup").unwrap();
    let moved = backup["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "a1b2c3d4")
        .unwrap();
    assert_eq!(moved["api_key_name"], "backup-key");
    assert_eq!(moved["order_mode"], "relay_multiplier");
    assert_eq!(moved["manual_order"], 3);

    let workbuddy = providers
        .iter()
        .find(|row| row["id"] == "WorkBuddy QA")
        .unwrap();
    assert_eq!(workbuddy["auth_kind"], "workbuddy_login");
    assert_eq!(workbuddy["key_states"][0]["name"], "WorkBuddy");
    assert_eq!(workbuddy["key_states"][0]["configured"], true);
    assert!(workbuddy["models"].as_array().unwrap().is_empty());
    let model = backup["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["model_name"] == "wb-chat")
        .unwrap();
    assert_eq!(model["credit_multiplier"], 0.2);
    assert_eq!(model["account_ref"], "");
    assert_eq!(model["api_key_name"], "backup-key");

    let renamed = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":current,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.patch",
                    "payload":{
                        "provider_id":"WorkBuddy QA",
                        "provider":{"name":"WorkBuddy Renamed"}
                    }
                }
            }),
        )
        .await;
    assert_eq!(renamed["ok"], true, "{renamed}");
    let current = revision(&renamed);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "WorkBuddy Renamed"),
        "{snapshot}"
    );
    // The preceding dispatches intentionally stage one provider document.
    // Deleting a service must not implicitly apply that unrelated draft.
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":current}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    let current = revision(&applied);

    let deleted_service = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":current,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.delete",
                    "payload":{"provider_id":"WorkBuddy Renamed"}
                }
            }),
        )
        .await;
    assert_eq!(deleted_service["ok"], true, "{deleted_service}");
    assert_eq!(deleted_service["result"]["revision"], current + 1);
    assert_eq!(
        deleted_service["result"]["action_summary"]["applied"], true,
        "{deleted_service}"
    );
    let after_delete = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        after_delete["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
        false
    );
    let saved: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert!(saved["providers"].get("WorkBuddy Renamed").is_none());
    assert!(saved["providers"].get("WorkBuddy QA").is_none());
}

#[tokio::test]
async fn relay_resource_catalog_fetch_reuses_the_selected_slot_and_records_roster() {
    use axum::{Json, Router, http::HeaderMap, response::IntoResponse};

    for kind in ["newapi", "sub2api"] {
        let newapi = kind == "newapi";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let upstream = Router::new().fallback(move |headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer sk-selected-secret");
            if newapi {
                assert_eq!(headers["new-api-user"], "7");
            } else {
                assert!(!headers.contains_key("new-api-user"));
            }
            Json(json!({"data":[{"id":"model-a"},{"id":"Model-B"}]})).into_response()
        });
        let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let raw = json!({
            "general_settings":{"master_key":"client"},
            "providers":{
                "relay-site":{
                    "api_base":format!("{origin}/v1"),
                    "api_keys":[{"name":"Selected","value":"sk-selected-secret"}],
                    "x-young-router-provider-source":{"kind":"relay","station_id":"site"},
                    "x-young-router-relay-keys":{
                        "version":1,
                        "slots":[{
                            "id":"slot-selected",
                            "api_key_name":"Selected",
                            "source":{
                                "kind":"relay",
                                "station_id":"site",
                                "account_id":"account",
                                "resource_id":"resource"
                            }
                        }]
                    }
                }
            },
            "model_list":[]
        });
        let server = Server::start(&raw.to_string());
        let cookie = server.login_cookie().await;
        let relay = json!({
            "version":3,
            "stations":[{"id":"site","type":kind,"origin":origin}],
            "accounts":[{
                "id":"account",
                "station_id":"site",
                "label":"Selected",
                "type":kind,
                "user_id":"7",
                "resource_status":"ready",
                "session":{"cookie":"fixture=session"},
                "resources":[{
                    "id":"resource",
                    "name":"Selected",
                    "enabled":true,
                    "group_id":"7",
                    "models":["Old"]
                }]
            }]
        });
        fs::write(relay_fixture(server.dir.path()), relay.to_string()).unwrap();
        let result = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision":0,
                    "action":{
                        "domain":"providers_models",
                        "type":"provider.fetch_relay_resource_models",
                        "payload":{
                            "provider_id":"relay-site",
                            "station_id":"site",
                            "account_id":"account",
                            "resource_id":"resource"
                        }
                    }
                }),
            )
            .await;
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["result"]["revision"], 1, "{result}");
        let summary = &result["result"]["action_summary"];
        assert_eq!(summary["operation"], "fetch_models");
        assert_eq!(summary["available"], true);
        assert_eq!(summary["models"], json!(["model-a", "Model-B"]));
        assert_eq!(summary["api_key_name"], "Selected");
        assert_eq!(summary["slot_id"], "slot-selected");
        assert_eq!(summary["imported"], false);
        assert_eq!(summary["reused"], true);
        assert!(!result.to_string().contains("sk-selected-secret"));
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(
            snapshot["result"]["snapshot"]["action_summaries"]["providers_models"]["operation_summary"],
            summary.clone()
        );
        let account = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
        let resource = &account["resources"][0];
        assert_eq!(resource["models"], json!(["model-a", "Model-B"]));
        assert!(
            resource["models_observed_at"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(account["resource_error"], "none");
        task.abort();
    }
}

#[tokio::test]
async fn relay_selected_key_catalog_dispatches_by_target_and_preserves_dirty_drafts() {
    use axum::{
        Json, Router,
        extract::Path,
        http::HeaderMap,
        routing::{get, post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let token_calls = Arc::new(AtomicUsize::new(0));
    let catalog_calls = Arc::new(AtomicUsize::new(0));
    let token_counter = token_calls.clone();
    let token_endpoint = post(move |Path(id): Path<String>, headers: HeaderMap| {
        let counter = token_counter.clone();
        async move {
            assert_eq!(headers["cookie"], "session=fixture");
            assert_eq!(headers["new-api-user"], "7");
            counter.fetch_add(1, Ordering::SeqCst);
            let key = match id.as_str() {
                "1" => "abc",
                "2" => "two",
                _ => panic!("unexpected token id: {id}"),
            };
            Json(json!({"success":true,"data":{"key":key}}))
        }
    });
    let catalog_counter = catalog_calls.clone();
    let catalog_endpoint = get(move |headers: HeaderMap| {
        let counter = catalog_counter.clone();
        async move {
            assert_eq!(headers["new-api-user"], "7");
            counter.fetch_add(1, Ordering::SeqCst);
            let models = match headers.get("authorization").and_then(|v| v.to_str().ok()) {
                Some("Bearer sk-abc") => json!([{"id":"model-a"},{"id":"Model-B"}]),
                Some("Bearer sk-two") => json!([{"id":"model-two"}]),
                other => panic!("unexpected authorization: {other:?}"),
            };
            Json(json!({"success":true,"data":models}))
        }
    });
    let app = Router::new()
        .route("/api/token/{id}/key", token_endpoint)
        .route("/v1/models", catalog_endpoint);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version":3,
            "stations":[{"id":"site","type":"newapi","origin":origin}],
            "accounts":[{
                "id":"account",
                "station_id":"site",
                "type":"newapi",
                "label":"Selected",
                "user_id":"7",
                "login_status":"signed_in",
                "resource_status":"ready",
                "session":{"cookie":"session=fixture"},
                "resources":[
                    {"id":"newapi-1","name":"First","enabled":true,"group_id":"7","models":["Old"]},
                    {"id":"newapi-2","name":"Second","enabled":true,"group_id":"7","models":[]},
                    {"id":"newapi-3","name":"Disabled","enabled":false,"group_id":"7","models":["Disabled Model"]}
                ]
            }],
            "pending_credential_cleanups":[],
            "removed_stations":[],
            "removed_accounts":[]
        })
        .to_string(),
    )
    .unwrap();

    let fetched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"relay_accounts",
                    "type":"resource.catalog",
                    "payload":{"target":"account:newapi-1"}
                }
            }),
        )
        .await;
    assert_eq!(fetched["ok"], true, "{fetched}");
    assert_eq!(fetched["result"]["revision"], 1, "{fetched}");
    assert_eq!(
        fetched["result"]["action_summary"]["models"],
        json!(["model-a", "Model-B"]),
        "{fetched}"
    );
    assert!(!fetched.to_string().contains("sk-abc"), "{fetched}");
    assert_eq!(token_calls.load(Ordering::SeqCst), 1);
    assert_eq!(catalog_calls.load(Ordering::SeqCst), 1);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let first =
        &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["resources"][0];
    assert_eq!(first["models"], json!(["model-a", "Model-B"]));
    assert_eq!(first["models_group_id"], "7");
    assert!(
        first["models_observed_at"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );

    let cached = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"relay_accounts",
                    "type":"RESOURCE-CATALOG",
                    "payload":{"target":"account:newapi-1"}
                }
            }),
        )
        .await;
    assert_eq!(cached["ok"], true, "{cached}");
    assert_eq!(cached["result"]["revision"], 2, "{cached}");
    assert_eq!(
        cached["result"]["action_summary"]["models"],
        json!(["model-a", "Model-B"])
    );
    assert_eq!(token_calls.load(Ordering::SeqCst), 1);
    assert_eq!(catalog_calls.load(Ordering::SeqCst), 1);

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":2,
                "action":{
                    "domain":"relay_accounts",
                    "type":"api_key.update",
                    "payload":{"account_id":"account","resource_id":"newapi-2","name":"Staged Key"}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let staged_revision = staged["result"]["revision"].as_u64().unwrap();
    let dirty_fetch = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"relay_accounts",
                    "type":"resource_catalog",
                    "payload":{"target":"account:newapi-2"}
                }
            }),
        )
        .await;
    assert_eq!(dirty_fetch["ok"], true, "{dirty_fetch}");
    assert_eq!(dirty_fetch["result"]["revision"], staged_revision + 1);
    assert_eq!(
        dirty_fetch["result"]["action_summary"]["models"],
        json!(["model-two"])
    );
    assert_eq!(token_calls.load(Ordering::SeqCst), 2);
    assert_eq!(catalog_calls.load(Ordering::SeqCst), 2);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["relay_accounts"]["dirty"],
        true
    );
    let second =
        &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["resources"][1];
    assert_eq!(second["name"], "Staged Key");
    assert_eq!(second["models"], json!(["model-two"]));
    let persisted: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(persisted["accounts"][0]["resources"][1]["name"], "Second");
    assert_eq!(
        persisted["accounts"][0]["resources"][1]["models"],
        json!([])
    );

    let disabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"relay_accounts",
                    "type":"resource/catalog",
                    "payload":{"target":"account:newapi-3"}
                }
            }),
        )
        .await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    assert_eq!(disabled["result"]["action_summary"]["models"], json!([]));
    assert_eq!(token_calls.load(Ordering::SeqCst), 2);
    assert_eq!(catalog_calls.load(Ordering::SeqCst), 2);

    let invalid_payload = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{"domain":"relay_accounts","type":"resource_catalog","payload":[]}
            }),
        )
        .await;
    assert_eq!(
        invalid_payload["error"]["code"], "invalid_request",
        "{invalid_payload}"
    );
    let missing_target = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{"domain":"relay_accounts","type":"resource_catalog","payload":{}}
            }),
        )
        .await;
    assert_eq!(missing_target["ok"], false, "{missing_target}");
    assert_eq!(
        missing_target["error"]["code"], "domain_error",
        "{missing_target}"
    );
    task.abort();
}

#[tokio::test]
async fn relay_refresh_reuses_working_cookie_and_preserves_staged_key_preview() {
    // Covers working session recovery and the staged-create preview edge from
    // young-router/tests/test_core_domains_relay_accounts_edges.py.
    use axum::{
        Json, Router,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let login_posts = Arc::new(AtomicUsize::new(0));
    let login_counter = login_posts.clone();
    let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let call_log = calls.clone();
    let upstream = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
        let login_counter = login_counter.clone();
        let call_log = call_log.clone();
        async move {
            if method == Method::POST && uri.path() == "/api/v1/auth/login" {
                login_counter.fetch_add(1, SeqCst);
                return (
                    StatusCode::CONFLICT,
                    Json(json!({"code":"AUTH_SESSION_LIMIT"})),
                )
                    .into_response();
            }
            let cookie = headers
                .get("cookie")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            call_log
                .lock()
                .unwrap()
                .push((method.to_string(), uri.path().to_owned()));
            assert_eq!(cookie, "session=still-working");
            match uri.path() {
                "/api/v1/keys" => Json(json!({"data":{"items":[],"total":0}})).into_response(),
                "/api/v1/user/profile" => Json(json!({"data":{"balance":3.5}})).into_response(),
                "/api/v1/groups/available" => Json(json!({"data":[]})).into_response(),
                "/api/v1/groups/rates" => Json(json!({"data":{}})).into_response(),
                path => panic!("unexpected station request {path}"),
            }
        }
    });
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(include_str!("../../config.example.yaml"));
    let file = relay_fixture(server.dir.path());
    let original_session = json!({"cookie":"session=still-working"});
    fs::write(
        &file,
        json!({
            "version":3,
            "stations":[{"id":"site","type":"sub2api","origin":origin}],
            "accounts":[{
                "id":"account",
                "station_id":"site",
                "type":"sub2api",
                "label":"Fixture relay",
                "username":"fixture-user",
                "remember_session":true,
                "remember_password":true,
                "password":"fixture-password",
                "session":original_session,
                "login_status":"expired",
                "login_observed_at":"2000-01-01T00:00:00Z",
                "resources":[],
                "groups":[]
            }]
        })
        .to_string(),
    )
    .unwrap();

    let cookie = server.login_cookie().await;
    let response = server
        .http
        .post(format!("{}/ipc/host/relay/resources", server.base))
        .header("cookie", &cookie)
        .json(&json!({"account_id":"account","revision":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response.json::<Value>().await.unwrap();
    assert_eq!(result["resource_status"], "ready", "{result}");
    assert_eq!(result["resource_count"], 0, "{result}");
    assert_eq!(login_posts.load(SeqCst), 0);
    let saved: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(
        saved["accounts"][0]["session"],
        json!({
            "cookie":"session=still-working",
            "access_token":"",
            "refresh_token":""
        })
    );
    assert_eq!(saved["accounts"][0]["login_status"], "signed_in");
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":result["revision"],"action":{
                "domain":"relay_accounts",
                "type":"api_key_create",
                "payload":{"account_id":"account","name":"Draft"}
            }}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let staged_revision = staged["result"]["revision"].as_u64().unwrap();
    let response = server
        .http
        .post(format!("{}/ipc/host/relay/resources", server.base))
        .header("cookie", &cookie)
        .json(&json!({"account_id":"account","revision":staged_revision}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response.json::<Value>().await.unwrap();
    assert_eq!(result["resource_status"], "ready", "{result}");
    assert_eq!(result["resource_count"], 0, "{result}");
    assert_eq!(login_posts.load(SeqCst), 0);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay_accounts = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"];
    let account = relay_accounts
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["id"] == "account")
        .unwrap();
    assert_eq!(account["login_status"], "signed_in", "{snapshot}");
    assert_eq!(account["resource_error"], "no_api_keys", "{snapshot}");
    assert_eq!(
        account["resources"].as_array().unwrap().len(),
        1,
        "{snapshot}"
    );
    assert_eq!(account["resources"][0]["name"], "Draft", "{snapshot}");
    assert_eq!(account["resources"][0]["enabled"], true, "{snapshot}");
    assert_eq!(account["resources"][0]["models"], json!([]), "{snapshot}");
    assert_eq!(account["pending_operation_count"], 1, "{snapshot}");
    let mut edited_draft =
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0].clone();
    edited_draft["label"] = "Locally edited".into();
    let edited = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":result["revision"],"action":{
                "domain":"relay_accounts","type":"account.update","payload":{
                    "id":"account","label":"Locally edited"
                }
            }}),
        )
        .await;
    assert_eq!(edited["ok"], true, "{edited}");
    let refused_refresh = server
        .http
        .post(format!("{}/ipc/host/relay/resources", server.base))
        .header("cookie", &cookie)
        .json(&json!({"account_id":"account","revision":edited["result"]["revision"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused_refresh.status(), StatusCode::BAD_REQUEST);
    let calls = calls.lock().unwrap();
    assert!(
        calls.iter().any(|(_, path)| path == "/api/v1/keys"),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|(_, path)| path == "/api/v1/user/profile"),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|(_, path)| path == "/api/user/self"),
        "{calls:?}"
    );
    drop(calls);
    upstream_task.abort();
}

#[tokio::test]
async fn provider_station_binding_and_relay_slot_actions_keep_stable_identity() {
    let raw = json!({
        "general_settings":{"master_key":"client"},
        "providers":{
            "Temporary":{
                "api_base":"https://old.example/v1",
                "api_keys":[]
            }
        },
        "model_list":[{
            "model_name":"Route",
            "litellm_params":{"model":"openai/demo"},
            "model_info":{"id":"a1b2c3d4","provider":"Temporary"}
        }]
    });
    let relay = json!({
        "version":3,
        "stations":[{
            "id":"site",
            "name":"Station Name",
            "type":"sub2api",
            "origin":"https://relay.example.test"
        }],
        "accounts":[{
            "id":"account",
            "station_id":"site",
            "label":"Relay",
            "type":"sub2api",
            "login_status":"signed_in",
            "session":{"cookie":"fixture=session"},
            "groups":[{"id":"7","name":"default","multiplier":1}],
            "resource_keys":{"resource":"sk-relay-secret"},
            "resources":[{
                "id":"resource",
                "name":"Primary",
                "api_base":"https://relay.example.test/v1",
                "enabled":true,
                "group_id":"7",
                "models":["demo"],
                "models_observed_at":"2026-12-21T00:00:00Z",
                "models_group_id":"7"
            }]
        }]
    });
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw.to_string()).unwrap();
    fs::write(relay_fixture(dir.path()), relay.to_string()).unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let bound = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.select_relay_station",
                    "payload":{"provider_id":"Temporary","station_id":"site"}
                }
            }),
        )
        .await;
    assert_eq!(bound["ok"], true, "{bound}");
    assert_eq!(
        bound["result"]["action_summary"]["provider_id"], "Station Name",
        "the wizard can continue with the provider identity after station binding"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["id"], "Station Name");
    assert_eq!(provider["endpoint"], "https://relay.example.test");
    assert_eq!(provider["provider_type"], "relay");
    assert_eq!(provider["relay_station_id"], "site");
    assert_eq!(provider["models"][0]["provider"], "Station Name");

    let imported = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.import_relay_key",
                    "payload":{
                        "provider_id":"Station Name",
                        "api_key_name":"Primary",
                        "source":{
                            "kind":"relay",
                            "station_id":"site",
                            "account_id":"account",
                            "resource_id":"resource"
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(imported["ok"], true, "{imported}");
    let summary = &imported["result"]["action_summary"];
    assert_eq!(summary["operation"], "provider_relay_key_import");
    assert_eq!(summary["imported"], true);
    assert_eq!(summary["reused"], false);
    assert_eq!(summary["api_key_name"], "Primary");
    let slot_id = summary["slot_id"].as_str().unwrap().to_owned();

    let model = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":2,
                "action":{
                    "domain":"providers_models",
                    "type":"model.add_many",
                    "payload":{
                        "provider_id":"Station Name",
                        "models":[{"name":"Vendor/TitleCase","upstream_model":"Vendor/TitleCase","enabled":true,"order":0}]
                    }
                }
            }),
        )
        .await;
    assert_eq!(model["ok"], true, "{model}");
    let added_models = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":model["result"]["revision"],
                "action":{
                    "domain":"providers_models",
                    "type":"model.select_relay_resource",
                    "payload":{
                        "provider_id":"Station Name",
                        "model_id":model["result"]["action_summary"]["added_rows"][0]["id"],
                        "station_id":"site",
                        "account_id":"account",
                        "resource_id":"resource"
                    }
                }
            }),
        )
        .await;
    assert_eq!(added_models["ok"], true, "{added_models}");
    let model_state = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider_models =
        &model_state["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"];
    let model_state = provider_models
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["model_name"] == "Vendor/TitleCase")
        .unwrap();
    assert_eq!(model_state["api_key_name"], summary["api_key_name"]);
    assert_eq!(model_state["provider_key_id"], slot_id);

    let selected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":added_models["result"]["revision"],
                "action":{
                    "domain":"providers_models",
                    "type":"model.select_relay_resource",
                    "payload":{
                        "provider_id":"Station Name",
                        "model_id":"a1b2c3d4",
                        "station_id":"site",
                        "account_id":"account",
                        "resource_id":"resource"
                    }
                }
            }),
        )
        .await;
    assert_eq!(selected["ok"], true, "{selected}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["key_states"].as_array().unwrap().len(), 1);
    assert_eq!(provider["key_states"][0]["id"], slot_id);
    assert_eq!(
        provider["key_states"][0]["source"]["resource_id"],
        "resource"
    );
    assert_eq!(provider["models"][0]["provider_key_id"], slot_id);
    assert_eq!(provider["models"][0]["api_key_name"], "Primary");
    let relay_snapshot = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    let account = &relay_snapshot["accounts"][0];
    let resource = &account["resources"][0];
    assert_eq!(resource["api_name"], "Primary");
    assert_eq!(resource["api_base"], "https://relay.example.test/v1");
    assert_eq!(resource["key_hint"], "configured");
    assert_eq!(resource["linked_model_count"], 2);
    assert_eq!(resource["binding_status"], "linked");
    assert_eq!(resource["pending_operation_count"], 0);
    assert_eq!(account["linked_model_count"], 2);
    assert_eq!(account["pending_operation_count"], 0);
    assert_eq!(account["request_retry_after_seconds"], 0);
    assert_eq!(relay_snapshot["pending_cleanups"], json!([]));
    assert_eq!(
        relay_snapshot["station_surfaces"]["newapi"]["sign_in"],
        "login"
    );
    assert!(!snapshot.to_string().contains("sk-relay-secret"));

    let capability = server
        .http
        .post(format!("{}/ipc/host/secret/read-capability", server.base))
        .header("cookie", &cookie)
        .json(&json!({
            "domain":"relay_accounts",
            "field":"api_key",
            "target":"account:resource"
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(capability["present"], true, "{capability}");
    let secret = server
        .http
        .post(format!("{}/ipc/host/secret/read", server.base))
        .header("cookie", &cookie)
        .json(&json!({"secret_read_token":capability["secret_read_token"]}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(secret["value"], "sk-relay-secret", "{secret}");

    let duplicate = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":selected["result"]["revision"],
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{"provider":{
                        "name":"Station Name",
                        "api_base":"https://duplicate.example/v1"
                    }}
                }
            }),
        )
        .await;
    assert_eq!(duplicate["ok"], false, "{duplicate}");
    assert_eq!(
        duplicate["error"]["code"], "provider_name_duplicate",
        "{duplicate}"
    );
    let unchanged = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        unchanged["result"]["snapshot"]["revision"],
        selected["result"]["revision"]
    );
}

async fn provider_relay_materialization_fixture() -> (
    Server,
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let key_reads = Arc::new(AtomicUsize::new(0));
    let reads = key_reads.clone();
    let station = Router::new().fallback(move |method: Method, uri: Uri| {
        let reads = reads.clone();
        async move {
            match (method, uri.path()) {
                (Method::GET, "/api/token/") => Json(json!({
                    "code":0,
                    "success":true,
                    "data":{
                        "items":[{"id":21,"name":"Primary","status":1,"group":"g"}],
                        "total":1
                    }
                }))
                .into_response(),
                (Method::POST, "/api/token/21/key") => {
                    reads.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "code":0,
                        "success":true,
                        "data":{"key":"sk-relay-materialized-key"}
                    }))
                    .into_response()
                }
                (Method::GET, "/v1/models") => {
                    Json(json!({"data":[{"id":"Model-A"}]})).into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let mock = tokio::spawn(async move { axum::serve(listener, station).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        json!({
            "general_settings":{"master_key":"client"},
            "providers":{"Relay":{
                "enabled":true,
                "api_base":format!("{origin}/v1"),
                "api_keys":[]
            }},
            "model_list":[]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        relay_fixture(dir.path()),
        json!({
            "version":3,
            "stations":[{"id":"station-a","name":"Station","type":"newapi","origin":origin}],
            "accounts":[{
                "id":"account-a",
                "station_id":"station-a",
                "type":"newapi",
                "label":"Alpha",
                "user_id":7,
                "login_status":"signed_in",
                "session":{"cookie":"synthetic=session"},
                "groups":[{"id":"g","name":"Group"}],
                "resources":[{"id":"newapi-21","name":"Primary","enabled":true,"group_id":"g","api_base":format!("{origin}/v1")}]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    (server, cookie, key_reads, mock)
}

#[tokio::test]
async fn provider_relay_key_import_materializes_and_survives_restart() {
    use std::sync::atomic::Ordering;

    let (mut server, cookie, key_reads, mock) = provider_relay_materialization_fixture().await;

    let imported = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.import_relay_key",
                    "payload":{
                        "provider_id":"Relay",
                        "api_key_name":"Primary",
                        "source":{
                            "kind":"relay",
                            "station_id":"station-a",
                            "account_id":"account-a",
                            "resource_id":"newapi-21"
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(imported["ok"], true, "{imported}");
    let revision = imported["result"]["revision"].as_u64().unwrap();
    let before = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        before["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["api_key_configured"],
        false,
        "{before}"
    );

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"providers_models"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_eq!(key_reads.load(Ordering::SeqCst), 1);
    assert!(!applied.to_string().contains("sk-relay-materialized-key"));

    let config_path = server.dir.path().join("router.yaml");
    let stored: Value = serde_yaml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    let provider = &stored["providers"]["Relay"];
    assert_eq!(
        provider["api_keys"][0]["value"], "sk-relay-materialized-key",
        "{stored}"
    );
    assert_eq!(provider["api_keys"][0]["name"], "Primary", "{stored}");
    assert_eq!(provider["api_key"], "sk-relay-materialized-key", "{stored}");

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_configured"], true, "{snapshot}");
    assert_eq!(provider["api_key_configured"], true, "{snapshot}");
    assert_eq!(provider["key_states"][0]["configured"], true, "{snapshot}");
    assert_eq!(provider["key_states"][0]["source"]["kind"], "relay");
    assert!(!snapshot.to_string().contains("sk-relay-materialized-key"));

    mock.abort();
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let restarted = Server::launch(dir);
    let cookie = restarted.login_cookie().await;
    let snapshot = restarted.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_configured"], true, "{snapshot}");
    assert_eq!(provider["api_key_configured"], true, "{snapshot}");
    assert_eq!(provider["key_states"][0]["configured"], true, "{snapshot}");
    assert!(!snapshot.to_string().contains("sk-relay-materialized-key"));
}

#[tokio::test]
async fn unbound_relay_catalog_selection_imports_the_key_and_saves_the_selected_model() {
    use std::sync::atomic::Ordering;

    let (server, cookie, key_reads, mock) = provider_relay_materialization_fixture().await;
    let catalog = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,"action":{"domain":"relay_accounts","type":"resource.catalog",
                    "payload":{"target":"account-a:newapi-21"}}
            }),
        )
        .await;
    assert_eq!(catalog["ok"], true, "{catalog}");
    assert_eq!(
        catalog["result"]["action_summary"]["models"],
        json!(["Model-A"])
    );
    let preview = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &preview["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["key_states"], json!([]));
    assert_eq!(
        preview["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
        false
    );

    let imported = server.ipc(&cookie, "dispatch", json!({
        "revision":catalog["result"]["revision"],
        "action":{"domain":"providers_models","type":"provider.import_relay_key",
            "payload":{"provider_id":"Relay","source":{"kind":"relay",
                "station_id":"station-a","account_id":"account-a","resource_id":"newapi-21"}}}
    })).await;
    assert_eq!(imported["ok"], true, "{imported}");
    let binding = &imported["result"]["action_summary"];
    let materialized = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "revision":imported["result"]["revision"],"domain":"providers_models"
            }),
        )
        .await;
    assert_eq!(materialized["ok"], true, "{materialized}");
    let added = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":materialized["result"]["revision"],
                "action":{"domain":"providers_models","type":"model.add_many",
                    "payload":{"provider_id":"Relay","models":[{
                        "name":"Model-A","upstream_model":"Model-A","imported":true,
                        "imported_name_case":"original","enabled":true,"order":0,
                        "provider_key_id":binding["slot_id"],"api_key_name":binding["api_key_name"]
                    }]}}
            }),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "revision":added["result"]["revision"],"domain":"providers_models"
            }),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_eq!(
        key_reads.load(Ordering::SeqCst),
        1,
        "reuse the catalog credential"
    );
    let stored: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(stored["model_list"].as_array().unwrap().len(), 1);
    assert_eq!(stored["model_list"][0]["model_name"], "Model-A");
    assert_eq!(
        stored["model_list"][0]["model_info"]["x-young-router-provider-key-id"],
        binding["slot_id"]
    );
    assert_eq!(
        stored["providers"]["Relay"]["api_keys"][0]["value"],
        "sk-relay-materialized-key"
    );
    mock.abort();
}

#[tokio::test]
async fn relay_only_apply_materializes_imported_provider_relay_key() {
    use std::sync::atomic::Ordering;

    let (server, cookie, key_reads, mock) = provider_relay_materialization_fixture().await;
    let imported = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.import_relay_key",
                    "payload":{
                        "provider_id":"Relay",
                        "api_key_name":"Primary",
                        "source":{
                            "kind":"relay",
                            "station_id":"station-a",
                            "account_id":"account-a",
                            "resource_id":"newapi-21"
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(imported["ok"], true, "{imported}");
    let revision = imported["result"]["revision"].as_u64().unwrap();

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"relay_accounts"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_eq!(key_reads.load(Ordering::SeqCst), 1);
    assert!(!applied.to_string().contains("sk-relay-materialized-key"));

    let stored: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        stored["providers"]["Relay"]["api_keys"][0]["value"], "sk-relay-materialized-key",
        "{stored}"
    );
    assert_eq!(
        stored["providers"]["Relay"]["api_key"], "sk-relay-materialized-key",
        "{stored}"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["api_key_configured"], true, "{snapshot}");
    assert_eq!(provider["key_states"][0]["configured"], true, "{snapshot}");
    assert!(!snapshot.to_string().contains("sk-relay-materialized-key"));
    mock.abort();
}

#[tokio::test]
async fn provider_relay_key_import_fails_locally_when_the_station_is_unreachable() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unavailable = format!("http://{}", probe.local_addr().unwrap());
    drop(probe);
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        json!({
            "general_settings":{"master_key":"client"},
            "providers":{"Relay":{
                "enabled":true,
                "api_base":format!("{unavailable}/v1"),
                "api_keys":[]
            }},
            "model_list":[]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        relay_fixture(dir.path()),
        json!({
            "version":3,
            "stations":[{"id":"station-a","name":"Station","type":"newapi","origin":unavailable}],
            "accounts":[{
                "id":"account-a",
                "station_id":"station-a",
                "type":"newapi",
                "label":"Alpha",
                "login_status":"signed_in",
                "session":{"cookie":"synthetic=session"},
                "groups":[{"id":"g","name":"Group"}],
                "resources":[{"id":"newapi-21","name":"Primary","enabled":true,"api_base":format!("{unavailable}/v1")}]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let imported = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.import_relay_key",
                    "payload":{
                        "provider_id":"Relay",
                        "api_key_name":"Primary",
                        "source":{
                            "kind":"relay",
                            "station_id":"station-a",
                            "account_id":"account-a",
                            "resource_id":"newapi-21"
                        }
                    }
                }
            }),
        )
        .await;
    assert_eq!(imported["ok"], true, "{imported}");
    let revision = imported["result"]["revision"].as_u64().unwrap();
    let config_path = server.dir.path().join("router.yaml");
    let before = fs::read(&config_path).unwrap();

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":revision,"domain":"providers_models"}),
        )
        .await;
    assert_eq!(applied["ok"], false, "{applied}");
    assert_eq!(
        applied["error"]["code"], "relay_binding_failed",
        "{applied}"
    );
    assert_eq!(fs::read(&config_path).unwrap(), before);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["revision"], revision,
        "{snapshot}"
    );
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["api_key_configured"], false, "{snapshot}");
    assert_eq!(provider["key_states"][0]["configured"], false, "{snapshot}");
}

#[tokio::test]
async fn provider_relay_key_apply_reuses_a_persisted_key_while_the_station_is_unreachable() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unavailable = format!("http://{}", probe.local_addr().unwrap());
    drop(probe);
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        json!({
            "general_settings":{"master_key":"client"},
            "providers":{"Relay":{
                "enabled":true,
                "api_base":format!("{unavailable}/v1"),
                "api_keys":[{"name":"Primary","value":"sk-persisted-relay-key"}],
                "x-young-router-relay-keys":{
                    "version":1,
                    "slots":[{
                        "id":"slot-a",
                        "api_key_name":"Primary",
                        "source":{
                            "kind":"relay",
                            "station_id":"station-a",
                            "account_id":"account-a",
                            "resource_id":"newapi-21"
                        }
                    }]
                }
            }},
            "model_list":[]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        relay_fixture(dir.path()),
        json!({
            "version":3,
            "stations":[{"id":"station-a","name":"Station","type":"newapi","origin":unavailable}],
            "accounts":[{
                "id":"account-a",
                "station_id":"station-a",
                "type":"newapi",
                "label":"Alpha",
                "login_status":"signed_in",
                "session":{"cookie":"synthetic=session"},
                "groups":[{"id":"g","name":"Group"}],
                "resources":[{"id":"newapi-21","name":"Primary","enabled":true}]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":0,"domain":"providers_models"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    let stored: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        stored["providers"]["Relay"]["api_keys"][0]["value"], "sk-persisted-relay-key",
        "{stored}"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_configured"], true, "{snapshot}");
    assert_eq!(provider["api_key_configured"], true, "{snapshot}");
    assert_eq!(provider["key_states"][0]["configured"], true, "{snapshot}");
    assert!(!snapshot.to_string().contains("sk-persisted-relay-key"));
}

#[tokio::test]
async fn save_relay_provider_without_key_or_models_creates_only_the_station_binding() {
    let server =
        Server::start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
    let cookie = server.login_cookie().await;
    fs::write(
        relay_fixture(server.dir.path()),
        json!({
            "version":3,
            "stations":[{"id":"station-only","name":"Station Only","type":"newapi","origin":"https://relay-only.example.test"}],
            "accounts":[{"id":"account-only","station_id":"station-only","type":"newapi","label":"Station Only","login_status":"signed_in","session":{"cookie":"fixture=session"},"resources":[]}]
        }).to_string(),
    )
    .unwrap();

    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{
                "domain":"providers_models","type":"provider.add","payload":{
                    "provider":{"name":"Wizard Relay","api_base":"https://relay-only.example.test","enabled":true,"create_default_api_key":false}
                }
            }}),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(
        created["result"]["action_summary"]["provider_id"],
        "Wizard Relay"
    );
    let bound = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":created["result"]["revision"],"action":{
                "domain":"providers_models","type":"provider.select_relay_station","payload":{
                    "provider_id":"Wizard Relay","station_id":"station-only"
                }
            }}),
        )
        .await;
    assert_eq!(bound["ok"], true, "{bound}");
    assert_eq!(
        bound["result"]["action_summary"]["provider_id"],
        "Station Only"
    );
    let revision = bound["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");

    let saved: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert!(saved["providers"].get("Wizard Relay").is_none());
    let provider = &saved["providers"]["Station Only"];
    assert_eq!(provider["api_base"], "https://relay-only.example.test");
    assert_eq!(provider["x-young-router-provider-source"]["kind"], "relay");
    assert_eq!(
        provider["x-young-router-provider-source"]["station_id"],
        "station-only"
    );
    assert!(provider["api_keys"].as_sequence().unwrap().is_empty());
    assert!(
        provider["x-young-router-relay-keys"]["slots"]
            .as_sequence()
            .unwrap()
            .is_empty()
    );
    assert!(saved["model_list"].as_sequence().unwrap().is_empty());
    let listing = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(listing.status(), reqwest::StatusCode::OK);
    assert_eq!(listing.json::<Value>().await.unwrap()["data"], json!([]));
}

#[tokio::test]
async fn first_wizard_service_provider_applies_native_models_from_empty_config() {
    let fixture = super::managed_accounts::WorkBuddyFixture::new(
        "signed-in",
        json!([{"id":"wb-chat","name":"WorkBuddy Chat","contextWindow":128000,"creditMultiplier":0.75}]),
    );
    let server =
        fixture.start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
    let cookie = server.login_cookie().await;

    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.add",
                    "payload":{"kind":"workbuddy_login","name":"Wizard WorkBuddy"}
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(
        created["result"]["action_summary"]["operation"], "service_provider_add",
        "{created}"
    );
    assert_eq!(
        created["result"]["action_summary"]["provider_id"], "Wizard WorkBuddy",
        "{created}"
    );
    assert_eq!(
        created["result"]["action_summary"]["auth_status"], "signed_in",
        "{created}"
    );
    let created_snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        created_snapshot["result"]["snapshot"]["action_summaries"]["providers_models"]["operation_summary"]
            ["operation"],
        "service_provider_add"
    );
    let providers = &created_snapshot["result"]["snapshot"]["domains"]["providers_models"];
    assert_eq!(providers["service_account_recheck_seconds"], 60.0);
    let provider = &providers["providers"][0];
    assert_eq!(provider["auth_status"], "signed_in", "{provider}");
    assert_eq!(provider["auth_configured"], true, "{provider}");
    assert_eq!(provider["auth_observed"]["nickname"], "Example User");
    assert_eq!(provider["auth_observed"]["state"], "signed-in");
    assert_eq!(provider["auth_observed"]["credits"]["total"], 42.0);
    assert!(provider["auth_observed_seconds_ago"].is_number());
    assert_eq!(
        provider["models"].as_array().unwrap().len(),
        1,
        "{provider}"
    );
    assert_eq!(provider["models"][0]["model_name"], "wb-chat");
    assert_eq!(provider["models"][0]["upstream_url_surface"], "openai/chat");
    assert_eq!(provider["models"][0]["upstream_protocol_mode"], "fixed");
    assert_eq!(provider["models"][0]["upstream_context_window"], 128000);
    assert_eq!(provider["models"][0]["api_key_name"], "workbuddy-local");
    let calls_after_create = fixture.calls().len();
    assert_eq!(calls_after_create, 2);
    let repeated_snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        repeated_snapshot["result"]["snapshot"]["providers_models"]["providers"][0]["auth_status"],
        "signed_in"
    );
    assert_eq!(
        fixture.calls().len(),
        calls_after_create,
        "a snapshot must never request the live catalog"
    );
    let current = revision(&created);
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":current}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");

    let saved: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        saved["providers"]["Wizard WorkBuddy"]["api_base"].as_str(),
        Some("os.environ/YOUNG_ROUTER_WORKBUDDY_BASE")
    );
    assert_eq!(
        saved["providers"]["Wizard WorkBuddy"]["api_keys"][0]["value"].as_str(),
        Some("os.environ/YOUNG_ROUTER_WORKBUDDY_KEY")
    );
    assert_eq!(
        saved["model_list"][0]["model_name"].as_str(),
        Some("wb-chat")
    );
    assert_eq!(
        saved["model_list"][0]["litellm_params"]["model"].as_str(),
        Some("openai/wb-chat")
    );

    let listing: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        listing["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "wb-chat"),
        "{listing}"
    );
}

#[tokio::test]
async fn relay_resource_dispatch_aliases_return_the_dispatch_contract() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let origin = format!("http://{address}");
    let upstream = Router::new().fallback(move |method: Method, uri: Uri| {
        let origin = origin.clone();
        async move {
            match (method, uri.path()) {
                (Method::GET, "/api/token/") => Json(json!({
                    "data":{"items":[{
                        "id":7,
                        "name":"Primary",
                        "status":1,
                        "group":"default"
                    }]}
                }))
                .into_response(),
                (Method::POST, "/api/token/7/key") => {
                    Json(json!({"data":{"key":"relay-secret"}})).into_response()
                }
                (Method::GET, "/v1/models") => {
                    Json(json!({"data":[{"id":"model-a"}]})).into_response()
                }
                (Method::GET, "/api/user/self/groups") => {
                    Json(json!({"data":{"default":{"ratio":1}}})).into_response()
                }
                _ => (StatusCode::NOT_FOUND, origin).into_response(),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    fs::write(
        relay_fixture(server.dir.path()),
        json!({
            "version":3,
            "stations":[{"id":"site","name":"Site","type":"newapi","origin":format!("http://{address}")}],
            "accounts":[{
                "id":"account",
                "station_id":"site",
                "type":"newapi",
                "label":"Relay",
                "username":"person",
                "login_status":"signed_in",
                "session":{"cookie":"fixture=session","access_token":"fixture-token"},
                "groups":[{"id":"default","name":"default","multiplier":1}],
                "resources":[],
                "resource_status":"idle",
                "resource_error":"none"
            }]
        })
        .to_string(),
    )
    .unwrap();

    let refreshed = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"relay_accounts",
                    "type":"resources.refresh",
                    "payload":{"account_id":"account","force":true}
                }
            }),
        )
        .await;
    assert_eq!(refreshed["ok"], true, "{refreshed}");
    assert_eq!(
        refreshed["result"]["action_summary"],
        json!({
            "account_id":"account",
            "resource_status":"ready",
            "resource_count":1
        }),
        "{refreshed}"
    );
    assert_eq!(refreshed["result"].as_object().unwrap().len(), 2);
    let revision = refreshed["result"]["revision"].as_u64().unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let resource =
        &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["resources"][0];
    assert_eq!(resource["id"], "newapi-7");
    assert_eq!(resource["models"], json!(["model-a"]));
    assert_eq!(resource["key_hint"], "configured");

    let imported = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"relay_accounts",
                    "type":"relay_resources_import",
                    "payload":{
                        "account_id":"account",
                        "resource_ids":["newapi-7"],
                        "mode":"linked"
                    }
                }
            }),
        )
        .await;
    assert_eq!(imported["ok"], true, "{imported}");
    assert_eq!(
        imported["result"]["action_summary"],
        json!({
            "imported":true,
            "import_mode":"linked",
            "resource_count":1,
            "model_count":1
        }),
        "{imported}"
    );
    assert_eq!(imported["result"].as_object().unwrap().len(), 2);
    assert_eq!(
        imported["result"]["revision"].as_u64().unwrap(),
        revision + 1
    );

    let stale = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"relay_accounts",
                    "type":"resources.refresh",
                    "payload":{"account_id":"account"}
                }
            }),
        )
        .await;
    assert_eq!(stale["ok"], false, "{stale}");
    assert_eq!(stale["error"]["code"], "revision_conflict", "{stale}");
    task.abort();
}

#[tokio::test]
async fn relay_type_detection_matches_public_probe_signatures_without_mutating_snapshot() {
    use axum::{
        Json, Router,
        extract::RawQuery,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };

    async fn detect(origin: &str) -> (Value, Value) {
        let server = Server::start(include_str!("../../config.example.yaml"));
        let cookie = server.login_cookie().await;
        let result = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision":0,
                    "action":{
                        "domain":"relay_accounts",
                        "type":"account.detect_type",
                        "payload":{"origin":origin}
                    }
                }),
            )
            .await;
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        (result, snapshot)
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Router::new().fallback(|uri: Uri, RawQuery(query): RawQuery| async move {
        match (uri.path(), query.as_deref()) {
            ("/api/status", _) => Json(json!({
                "success": true,
                "data": {"cookie": "must-not-leak"}
            }))
            .into_response(),
            _ => (StatusCode::NOT_FOUND, "not found").into_response(),
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let (result, snapshot) = detect(&origin).await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        result["result"]["action_summary"],
        json!({"detected_type":"newapi","confidence":"high"}),
        "{result}"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["action_summaries"]["relay_accounts"],
        json!({"detected_type":"newapi","confidence":"high"})
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["relay_accounts"]["dirty"],
        false
    );
    assert!(!result.to_string().contains("must-not-leak"));
    assert!(!snapshot.to_string().contains(&origin));
    task.abort();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Router::new().fallback(|uri: Uri, RawQuery(query): RawQuery| async move {
        match (uri.path(), query.as_deref()) {
            ("/api/v1/keys", Some("page=1&page_size=1")) => (
                StatusCode::UNAUTHORIZED,
                Json(json!({"code":"UNAUTHORIZED","message":"sign in"})),
            )
                .into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let (result, snapshot) = detect(&origin).await;
    assert_eq!(
        result["result"]["action_summary"],
        json!({"detected_type":"sub2api","confidence":"high"}),
        "{result}"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["action_summaries"]["relay_accounts"],
        json!({"detected_type":"sub2api","confidence":"high"})
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["relay_accounts"]["dirty"],
        false
    );
    task.abort();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Router::new().fallback(|| async { StatusCode::NOT_FOUND });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let (result, _) = detect(&origin).await;
    assert_eq!(
        result["result"]["action_summary"],
        json!({"detected_type":null,"confidence":"unknown"}),
        "{result}"
    );
    task.abort();

    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    for payload in [
        json!({"origin":"https://relay.example.test?token=private"}),
        json!({"origin":"https://relay.example.test","cookie":"private"}),
        json!({"origin":"https://relay.example.test","label":"extra"}),
    ] {
        let result = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision":0,
                    "action":{
                        "domain":"relay_accounts",
                        "type":"account.detect_type",
                        "payload":payload
                    }
                }),
            )
            .await;
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(result["error"]["code"], "invalid_action", "{result}");
    }
}

#[tokio::test]
async fn relay_orphan_cleanup_preserves_reached_and_signed_in_stations() {
    let raw = json!({
        "general_settings":{"master_key":"client"},
        "providers":{
            "By Address":{
                "api_base":"https://www.address.example/v1",
                "api_keys":[]
            },
            "By Source":{
                "api_base":"https://elsewhere.example/v1",
                "api_keys":[],
                "x-young-router-provider-source":{"kind":"relay","station_id":"source"}
            }
        },
        "model_list":[]
    });
    let server = Server::start(&raw.to_string());
    let cookie = server.login_cookie().await;
    let stations = json!([
        {"id":"orphan","type":"sub2api","origin":"https://orphan.example"},
        {"id":"logged","type":"sub2api","origin":"https://logged.example"},
        {"id":"address","type":"sub2api","origin":"https://address.example"},
        {"id":"source","type":"sub2api","origin":"https://source.example"},
        {"id":"narrow","type":"sub2api","origin":"https://narrow.example"}
    ]);
    let accounts = json!([
        {"id":"orphan-account","station_id":"orphan","type":"sub2api","label":"Orphan"},
        {"id":"logged-account","station_id":"logged","type":"sub2api","label":"Logged","login_observed_at":"2026-01-01T00:00:00Z"},
        {"id":"address-account","station_id":"address","type":"sub2api","label":"Address"},
        {"id":"source-account","station_id":"source","type":"sub2api","label":"Source"},
        {"id":"narrow-account","station_id":"narrow","type":"sub2api","label":"Narrow","login_observed_at":"2026-01-01T00:00:00Z"}
    ]);
    fs::write(
        relay_fixture(server.dir.path()),
        json!({"version":3,"stations":stations,"accounts":accounts}).to_string(),
    )
    .unwrap();

    let result = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"relay_accounts",
                    "type":"prune_orphans",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    let revision = result["result"]["revision"].as_u64().unwrap();
    assert_eq!(revision, 2, "{result}");

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(
        relay["stations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["logged", "address", "source", "narrow"]
    );
    assert_eq!(
        relay["pending_cleanups"],
        json!([{"account_id":"orphan-account","label":"Orphan","kind":"credentials"}])
    );
    let stored: Value =
        serde_json::from_slice(&fs::read(relay_fixture(server.dir.path())).unwrap()).unwrap();
    assert_eq!(stored["removed_stations"][0]["id"], "orphan");
    assert_eq!(stored["removed_accounts"][0]["id"], "orphan-account");

    let narrowed = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"relay_accounts",
                    "type":"prune_orphan_stations",
                    "payload":{"station_ids":["narrow","address"]}
                }
            }),
        )
        .await;
    assert_eq!(narrowed["ok"], true, "{narrowed}");
    assert_eq!(
        narrowed["result"]["revision"].as_u64().unwrap(),
        revision + 2
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["stations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != "narrow")
    );
}

#[tokio::test]
async fn deleting_provider_releases_its_unshared_relay_station() {
    let raw = json!({
        "general_settings":{"master_key":"client"},
        "providers":{"wawapii":{"enabled":true,"api_base":"https://wawapii.com/v1","api_keys":[]}},
        "model_list":[]
    });
    let server = Server::start(&raw.to_string());
    let cookie = server.login_cookie().await;
    fs::write(relay_fixture(server.dir.path()), json!({
        "version":3,
        "stations":[
            {"id":"station-1","name":"wawapii","type":"sub2api","origin":"https://wawapii.com"},
            {"id":"unrelated","name":"unrelated","type":"sub2api","origin":"https://unrelated.example"}
        ],
        "accounts":[{"id":"account-1","station_id":"station-1","type":"sub2api","label":"wawapii","login_status":"signed_in","session":{"cookie":"session=wawapii"},"login_observed_at":"2026-12-21T22:00:00Z"}],
        "pending_credential_cleanups":[],"removed_stations":[],"removed_accounts":[]
    }).to_string()).unwrap();
    let deleted = server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{
        "domain":"providers_models","type":"provider.delete","payload":{"provider_id":"wawapii"}
    }})).await;
    assert_eq!(deleted["ok"], true, "{deleted}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision(&deleted)}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(
        relay["stations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["unrelated"],
        "{relay}"
    );
    assert_eq!(relay["accounts"], json!([]), "{relay}");
    assert_eq!(
        relay["pending_cleanups"],
        json!([{"account_id":"account-1","label":"wawapii","kind":"credentials"}]),
        "{relay}"
    );
    let saved: Value =
        serde_json::from_slice(&fs::read(relay_fixture(server.dir.path())).unwrap()).unwrap();
    assert_eq!(saved["removed_stations"][0]["id"], "station-1");
    assert_eq!(saved["removed_accounts"][0]["id"], "account-1");
}

#[tokio::test]
async fn deleting_provider_preserves_an_unrelated_relay_backlog() {
    let raw = json!({
        "general_settings":{"master_key":"client"},
        "providers":{"wawapii":{"enabled":true,"api_base":"https://wawapii.com/v1","api_keys":[]}},
        "model_list":[]
    });
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw.to_string()).unwrap();
    fs::write(relay_fixture(dir.path()), json!({
        "version":3,
        "stations":[
            {"id":"station-1","name":"wawapii","type":"sub2api","origin":"https://wawapii.com"},
            {"id":"station-other","name":"other","type":"sub2api","origin":"https://other.example.invalid"}
        ],
        "accounts":[
            {"id":"account-1","station_id":"station-1","type":"sub2api","label":"wawapii","login_status":"signed_out"},
            {"id":"account-other","station_id":"station-other","type":"sub2api","label":"other","login_status":"signed_in","session":{"cookie":"session=other"}}
        ],
        "pending_credential_cleanups":[],"removed_stations":[],"removed_accounts":[]
    }).to_string()).unwrap();
    let journal = dir.path().join("relay-apply-operations.json");
    fs::write(&journal, json!({"version":1,"operations":[{
        "id":"unrelated-create","account_id":"account-other","station_id":"station-other",
        "kind":"api_key_create","state":"staged","changes":{"name":"unrelated-key","group_id":0},
        "resource_id":"","known_resource_ids":[]
    }]}).to_string()).unwrap();
    let journal_before = fs::read(&journal).unwrap();
    let journal_mtime_before = fs::metadata(&journal).unwrap().modified().unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let deleted = server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{
        "domain":"providers_models","type":"provider.delete","payload":{"provider_id":"wawapii"}
    }})).await;
    assert_eq!(deleted["ok"], true, "{deleted}");
    assert_eq!(
        deleted["result"]["action_summary"]["applied"], true,
        "{deleted}"
    );
    let after_journal = fs::read(&journal).unwrap();
    assert_eq!(after_journal, journal_before);
    assert_eq!(
        fs::metadata(&journal).unwrap().modified().unwrap(),
        journal_mtime_before
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 1, "{relay}");
    assert_eq!(relay["pending_operations"][0]["id"], "unrelated-create");
    assert_eq!(relay["stations"].as_array().unwrap().len(), 1, "{relay}");
    assert_eq!(
        relay["stations"][0]["origin"],
        "https://other.example.invalid"
    );
    assert_eq!(relay["accounts"].as_array().unwrap().len(), 1, "{relay}");
    assert_eq!(relay["accounts"][0]["id"], "account-other");
    let saved: Value =
        serde_json::from_slice(&fs::read(relay_fixture(server.dir.path())).unwrap()).unwrap();
    assert_eq!(saved["removed_stations"][0]["id"], "station-1");
}

#[tokio::test]
async fn relay_cleanup_failure_rolls_back_provider_deletion() {
    let raw = json!({
        "general_settings":{"master_key":"client"},
        "providers":{"wawapii":{"enabled":true,"api_base":"https://wawapii.com/v1","api_keys":[]}},
        "model_list":[]
    });
    let server = Server::start(&raw.to_string());
    let cookie = server.login_cookie().await;
    fs::write(relay_fixture(server.dir.path()), "invalid relay json").unwrap();
    let deleted = server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{
        "domain":"providers_models","type":"provider.delete","payload":{"provider_id":"wawapii"}
    }})).await;
    assert_eq!(deleted["ok"], false, "{deleted}");
    let saved: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert!(saved["providers"].get("wawapii").is_some());
}

#[tokio::test]
async fn deleting_one_provider_keeps_relay_station_reached_by_another() {
    let raw = json!({
        "general_settings":{"master_key":"client"},
        "providers":{
            "first":{"enabled":true,"api_base":"https://wawapii.com/v1","api_keys":[]},
            "second":{"enabled":true,"api_base":"https://wawapii.com/v1","api_keys":[]}
        },
        "model_list":[]
    });
    let server = Server::start(&raw.to_string());
    let cookie = server.login_cookie().await;
    fs::write(relay_fixture(server.dir.path()), json!({
        "version":3,
        "stations":[{"id":"station-1","name":"wawapii","type":"sub2api","origin":"https://wawapii.com"}],
        "accounts":[{"id":"account-1","station_id":"station-1","type":"sub2api","label":"wawapii","login_status":"signed_out"}],
        "pending_credential_cleanups":[],"removed_stations":[],"removed_accounts":[]
    }).to_string()).unwrap();
    let deleted=server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{
        "domain":"providers_models","type":"provider.delete","payload":{"provider_id":"first"}
    }})).await;
    assert_eq!(deleted["ok"], true, "{deleted}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision(&deleted)}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let relay: Value =
        serde_json::from_slice(&fs::read(relay_fixture(server.dir.path())).unwrap()).unwrap();
    assert_eq!(relay["stations"].as_array().unwrap().len(), 1);
    assert_eq!(relay["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(relay["pending_credential_cleanups"], json!([]));
}

#[tokio::test]
async fn browser_host_routes_keep_the_ipc_error_and_unknown_session_contract() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let post = |operation: &str, body: Value, authenticated: bool| {
        let mut request = server
            .http
            .post(format!(
                "{}/ipc/host/relay/browser/{operation}",
                server.base
            ))
            .json(&body);
        if authenticated {
            request = request.header("cookie", &cookie);
        }
        request.send()
    };

    let unauthorized = post("focus", json!({"login_id":"missing"}), false)
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);
    assert_eq!(
        unauthorized.json::<Value>().await.unwrap()["error"]["code"],
        "unauthorized"
    );

    let invalid = post(
        "start",
        json!({
            "account_id":"pending",
            "type":"sub2api",
            "label":"Relay",
            "origin":"https://relay.example.test",
            "password":"must-not-be-accepted"
        }),
        true,
    )
    .await
    .unwrap();
    assert_eq!(invalid.status(), 400);
    assert_eq!(
        invalid.json::<Value>().await.unwrap()["error"]["code"],
        "relay_login_failed"
    );

    let unknown = post("poll", json!({"login_id":"missing"}), true)
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(unknown, json!({"protocol_version":1,"status":"unknown"}));
    let focus = post("focus", json!({"login_id":"missing"}), true)
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(focus, json!({"protocol_version":1,"focused":false}));
    let cancel = post("cancel", json!({"login_id":"missing"}), true)
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(cancel, json!({"protocol_version":1,"cancelled":false}));
    let frames = post("frames", json!({"login_id":"missing","since":0}), true)
        .await
        .unwrap();
    assert_eq!(frames.status(), 400);
    let frames = frames.json::<Value>().await.unwrap();
    assert_eq!(frames["error"]["code"], "relay_login_failed");
    assert_eq!(frames["error"]["message"], "Relay sign-in window is closed");
}

#[tokio::test]
async fn relay_remember_answer_keeps_the_login_and_consumes_the_password_choice() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    let document = json!({
        "version":3,
        "stations":[{"id":"site","type":"sub2api","origin":"https://relay.example.test"}],
        "accounts":[{
            "id":"account",
            "station_id":"site",
            "type":"sub2api",
            "label":"Relay",
            "username":"person@example.test",
            "login_status":"signed_in",
            "remember_session":true,
            "remember_password":false,
            "password":"",
            "session":{"cookie":"session=kept","access_token":"token-kept"},
            "resources":[],
            "groups":[]
        }]
    });
    fs::write(&file, document.to_string()).unwrap();

    for (remember, expected_saved) in [(true, false), (false, false)] {
        let response = server
            .http
            .post(format!("{}/ipc/host/relay/remember", server.base))
            .header("cookie", &cookie)
            .json(&json!({"account_id":"account","remember":remember}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(response["protocol_version"], 1, "{response}");
        assert_eq!(response["account_id"], "account", "{response}");
        assert_eq!(response["remember_password"], remember, "{response}");
        assert_eq!(response["password_saved"], expected_saved, "{response}");
        assert!(!response.to_string().contains("\"password\":"));
    }
    let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(stored["accounts"][0]["session"]["cookie"], "session=kept");
    assert_eq!(
        stored["accounts"][0]["session"]["access_token"],
        "token-kept"
    );
    assert_eq!(stored["accounts"][0]["password"], "");
    assert_eq!(
        stored["accounts"][0]["auto_grouping"]
            .as_bool()
            .unwrap_or(false),
        false
    );
}

#[tokio::test]
async fn relay_auto_login_retries_a_slow_session_read_and_preserves_ready_resources() {
    use axum::{Json, Router, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let router = Router::new().route(
        "/api/v1/auth/me",
        get(move || {
            let first = count.fetch_add(1, SeqCst) == 0;
            async move {
                if first {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                }
                Json(json!({"code":0,"data":{"id":77}}))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version":3,
            "stations":[{"id":"site","name":"Test","type":"sub2api","origin":origin}],
            "accounts":[{
                "id":"account","station_id":"site","type":"sub2api","label":"Test",
                "username":"fixture@example.test","remember_session":true,
                "remember_password":true,"password":"fixture-pass","login_status":"signed_in",
                "session":{"access_token":"fixture-session"},"resource_status":"ready",
                "resource_error":"no_api_keys"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let result = server
        .http
        .post(format!("{}/ipc/host/relay/auto-login", server.base))
        .header("cookie", &cookie)
        .json(&json!({"account_id":"account"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    task.abort();
    assert_eq!(result["login_status"], "signed_in");
    assert_eq!(reads.load(SeqCst), 2);
    let saved: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(saved["accounts"][0]["resource_status"], "ready");
    assert_eq!(saved["accounts"][0]["resource_error"], "no_api_keys");
    assert_eq!(saved["accounts"][0]["auto_login_unconfirmed"], false);
}

#[tokio::test]
async fn relay_auto_login_reports_a_failed_profile_read_without_blaming_the_password() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    let original = json!({
        "version":3,
        "stations":[{"id":"site","name":"Test","type":"sub2api","origin":origin}],
        "accounts":[{
            "id":"account","station_id":"site","type":"sub2api","label":"Test",
            "username":"fixture@example.test","remember_session":true,
            "remember_password":true,"password":"fixture-pass","login_status":"signed_in",
            "session":{"access_token":"fixture-session"},"resource_status":"ready"
        }]
    })
    .to_string();
    fs::write(&file, &original).unwrap();
    let result = server
        .http
        .post(format!("{}/ipc/host/relay/auto-login", server.base))
        .header("cookie", &cookie)
        .json(&json!({"account_id":"account"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(result["error"]["code"], "relay_unreachable");
    assert_eq!(fs::read_to_string(file).unwrap(), original);
}

#[tokio::test]
async fn relay_retry_limit_spends_one_password_attempt_and_clears_the_cap() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let login_calls = Arc::new(AtomicUsize::new(0));
    let calls = login_calls.clone();
    let router = Router::new().fallback(move |uri: Uri, h: HeaderMap, body: String| {
        let calls = calls.clone();
        async move {
            if uri.path() == "/api/v1/auth/login" {
                calls.fetch_add(1, SeqCst);
                let value: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(value["email"], "fixture@example.test");
                assert_eq!(value["password"], "fixture-pass");
                return (
                    [("set-cookie", "station=fresh; HttpOnly")],
                    Json(json!({
                        "success":true,
                        "data":{
                            "user":{"id":77,"email":"fixture@example.test"},
                            "access_token":"fresh-access",
                            "refresh_token":"fresh-refresh"
                        }
                    })),
                )
                    .into_response();
            }
            assert_eq!(uri.path(), "/api/v1/auth/me");
            if h.get("cookie").and_then(|v| v.to_str().ok()) == Some("station=expired") {
                return (StatusCode::UNAUTHORIZED, "").into_response();
            }
            assert_eq!(
                h.get("cookie").and_then(|v| v.to_str().ok()),
                Some("station=fresh")
            );
            Json(json!({"data":{"id":77}})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    let first = server
        .http
        .post(format!("{}/ipc/host/relay/login", server.base))
        .header("cookie", &cookie)
        .json(&json!({
            "account_id":"account",
            "type":"sub2api",
            "origin":origin,
            "label":"Fixture",
            "username":"fixture@example.test",
            "password":"fixture-pass",
            "pending_account":true
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(first["login_status"], "signed_in", "{first}");
    login_calls.store(0, SeqCst);
    let desc: Value =
        serde_json::from_slice(&fs::read(server.dir.path().join("endpoint.json")).unwrap())
            .unwrap();
    let native = server
        .http
        .post(format!("{}/ipc/hello", server.base))
        .bearer_auth(desc["bootstrap_token"].as_str().unwrap())
        .send()
        .await
        .unwrap()
        .headers()["x-litellm-core-session"]
        .to_str()
        .unwrap()
        .to_owned();
    let limit_at = chrono::Utc::now().to_rfc3339();
    let restore_origin = origin.clone();
    let mut document: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let account = &mut document["accounts"][0];
    account["login_status"] = "expired".into();
    account["login_observed_at"] = limit_at.clone().into();
    account["remember_session"] = true.into();
    account["remember_password"] = true.into();
    account["password"] = "fixture-pass".into();
    account["session_limit_at"] = limit_at.clone().into();
    account["session"] = json!({"cookie":"station=expired","access_token":"expired"});
    account["resources"] = json!([{
        "id":"kept","name":"Kept","api_name":"Kept","api_base":"",
        "key_hint":"","enabled":true,"models":[],"models_observed_at":"",
        "models_group_id":"","group_id":"","group_name":""
    }]);
    account["groups"] = json!([{"id":"g","name":"Main"}]);
    account["resource_status"] = "unavailable".into();
    fs::write(&file, document.to_string()).unwrap();
    let restore = |retry: Value| {
        json!({
            "account_id":"account",
            "type":"sub2api",
            "origin":restore_origin,
            "label":"Fixture",
            "login_status":"unknown",
            "retry_limit_at":retry
        })
    };
    let post = |retry: Value| {
        server
            .http
            .post(format!("{}/ipc/host/relay/restore", server.base))
            .bearer_auth(&native)
            .json(&restore(retry))
    };
    let stale = post(json!("2020-01-01T00:00:00Z"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(stale["login_status"], "expired", "{stale}");
    assert_eq!(stale["revision"], first["revision"]);
    assert_eq!(login_calls.load(SeqCst), 0);
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(&file).unwrap()).unwrap(),
        document
    );

    let invalid = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{"domain":"relay_accounts","type":"session.retry","payload":{}}
            }),
        )
        .await;
    assert_eq!(invalid["error"]["code"], "invalid_action", "{invalid}");

    let retried = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"relay_accounts",
                    "type":"session.retry",
                    "payload":{
                        "id":"account",
                        "type":"sub2api",
                        "label":"Fixture",
                        "origin":origin,
                        "refused_at":limit_at
                    }
                }
            }),
        )
        .await;
    assert_eq!(retried["ok"], true, "{retried}");
    assert_eq!(
        retried["result"]["action_summary"]["login_status"], "signed_in",
        "{retried}"
    );
    assert_eq!(
        retried["result"]["action_summary"]["username"], "fixture@example.test",
        "{retried}"
    );
    assert_eq!(login_calls.load(SeqCst), 1);
    let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved["accounts"][0]["login_status"], "signed_in");
    assert_eq!(saved["accounts"][0]["session"]["cookie"], "station=fresh");
    assert_eq!(
        saved["accounts"][0]["session"]["access_token"],
        "fresh-access"
    );
    assert_eq!(saved["accounts"][0]["session_limit_at"], "");
    assert_eq!(saved["accounts"][0]["auto_login_unconfirmed"], true);
    assert_eq!(
        saved["accounts"][0]["resources"],
        document["accounts"][0]["resources"]
    );

    let revision = retried["result"]["revision"].clone();
    assert!(revision.is_u64());
    let replay = post(json!(limit_at))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(replay["login_status"], "signed_in", "{replay}");
    assert_eq!(replay["revision"], revision, "{replay}");
    assert_eq!(login_calls.load(SeqCst), 1);
    let unchanged: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(unchanged, saved);
    task.abort();
}

#[tokio::test]
async fn browser_login_captures_page_password_and_bearer_then_merges_the_pending_account() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        response::{Html, IntoResponse},
        routing::get,
    };
    use base64::Engine as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let station = Router::new()
        .route(
            "/login",
            get(|| async {
                Html(
                    r#"<!doctype html><meta charset="utf-8">
<input type="email" name="email"><input type="password" name="password">
<script>
const submit = () => {
  if (!window.__youngRouterCapture || !window.__youngRouterAuthCapture) {
    return setTimeout(submit, 50);
  }
  const password = document.querySelector('input[type=password]');
  password.value = 'typed-secret';
  password.dispatchEvent(new Event('input', {bubbles:true}));
  fetch('/api/v1/auth/me', {headers:{Authorization:'Bearer browser-token'}});
};
setTimeout(submit, 100);
</script>"#,
                )
            }),
        )
        .route(
            "/api/v1/auth/me",
            get(|headers: HeaderMap| async move {
                if headers.get("authorization").and_then(|v| v.to_str().ok())
                    != Some("Bearer browser-token")
                {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"code":"UNAUTHORIZED","message":"sign in"})),
                    )
                        .into_response();
                }
                Json(json!({
                    "user":{
                        "id":77,
                        "email":"browser@example.test",
                        "username":"browser-user"
                    }
                }))
                .into_response()
            }),
        );
    let task = tokio::spawn(async move { axum::serve(listener, station).await.unwrap() });

    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version":3,
            "stations":[{"id":"site","name":"Site","type":"sub2api","origin":origin}],
            "accounts":[{
                "id":"actual-account",
                "station_id":"site",
                "type":"sub2api",
                "label":"Existing",
                "username":"browser-user",
                "login_status":"signed_out",
                "remember_session":true,
                "remember_password":false,
                "password":"",
                "session":{},
                "resources":[],
                "groups":[]
            }]
        })
        .to_string(),
    )
    .unwrap();

    let start: Value = server
        .http
        .post(format!("{}/ipc/host/relay/browser/start", server.base))
        .header("cookie", &cookie)
        .header("x-young-router-page-host", "published.example.test")
        .json(&json!({
            "account_id":"pending-browser-account",
            "type":"sub2api",
            "label":"Browser",
            "origin":origin,
            "username":"",
            "pending_account":true,
            "station_id":"site",
            "station_name":"Site",
            "station_type":"sub2api",
            "station_origin":origin
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    if start["status"] == "unsupported" {
        task.abort();
        return;
    }
    assert_eq!(start["status"], "waiting", "{start}");
    assert_eq!(start["protocol_version"], 1, "{start}");
    assert!(
        start["browser"]
            .as_str()
            .is_some_and(|name| !name.is_empty())
    );
    assert_eq!(start["mirror"], json!({"width":560,"height":820}));
    let login_id = start["login_id"].as_str().unwrap().to_owned();

    let mut frame = None;
    for _ in 0..50 {
        let answer = server
            .http
            .post(format!("{}/ipc/host/relay/browser/frames", server.base))
            .header("cookie", &cookie)
            .json(&json!({"login_id":login_id,"since":0}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        if answer["status"] == "frame" {
            frame = Some(answer);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let frame = frame.expect("browser did not paint a frame");
    assert_eq!(frame["width"], 560, "{frame}");
    assert_eq!(frame["height"], 820, "{frame}");
    assert!(frame["seq"].as_u64().unwrap() >= 1);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(frame["frame"].as_str().unwrap())
        .unwrap();
    assert!(bytes.starts_with(&[0xff, 0xd8]), "frame is not a JPEG");

    let focused: Value = server
        .http
        .post(format!("{}/ipc/host/relay/browser/focus", server.base))
        .header("cookie", &cookie)
        .json(&json!({"login_id":login_id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(focused, json!({"protocol_version":1,"focused":true}));
    for event in [
        json!({"type":"click","x":10,"y":10}),
        json!({"type":"text","text":"abc"}),
        json!({"type":"key","key":"Tab"}),
        json!({"type":"wheel","deltaY":120}),
    ] {
        let dispatched: Value = server
            .http
            .post(format!("{}/ipc/host/relay/browser/input", server.base))
            .header("cookie", &cookie)
            .json(&json!({"login_id":login_id,"event":event}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            dispatched,
            json!({"protocol_version":1,"dispatched":true}),
            "{event}"
        );
    }
    let refused: Value = server
        .http
        .post(format!("{}/ipc/host/relay/browser/input", server.base))
        .header("cookie", &cookie)
        .json(&json!({
            "login_id":login_id,
            "event":{"type":"click","x":560,"y":10}
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refused, json!({"protocol_version":1,"dispatched":false}));

    let mut signed_in = None;
    for _ in 0..80 {
        let polled = server
            .http
            .post(format!("{}/ipc/host/relay/browser/poll", server.base))
            .header("cookie", &cookie)
            .json(&json!({"login_id":login_id}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        if polled["status"] == "signed_in" {
            signed_in = Some(polled);
            break;
        }
        assert!(
            matches!(polled["status"].as_str(), Some("waiting")),
            "{polled}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let signed_in = match signed_in {
        Some(value) => value,
        None => {
            let _ = server
                .http
                .post(format!("{}/ipc/host/relay/browser/cancel", server.base))
                .header("cookie", &cookie)
                .json(&json!({"login_id":login_id}))
                .send()
                .await;
            task.abort();
            panic!("browser login did not complete");
        }
    };
    assert_eq!(signed_in["account_id"], "actual-account", "{signed_in}");
    assert_eq!(signed_in["revision"], 1, "{signed_in}");
    assert_eq!(signed_in["login_status"], "signed_in", "{signed_in}");
    assert_eq!(signed_in["username"], "browser-user", "{signed_in}");
    assert_eq!(signed_in["remember_password"], false, "{signed_in}");
    assert_eq!(signed_in["can_remember_password"], true, "{signed_in}");
    assert!(!signed_in.to_string().contains("typed-secret"));
    assert!(!signed_in.to_string().contains("browser-token"));

    let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(stored["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(stored["accounts"][0]["id"], "actual-account");
    assert_eq!(stored["accounts"][0]["login_status"], "signed_in");
    assert_eq!(stored["accounts"][0]["remember_session"], true);
    assert_eq!(
        stored["accounts"][0]["session"]["access_token"],
        "browser-token"
    );

    let remembered: Value = server
        .http
        .post(format!("{}/ipc/host/relay/remember", server.base))
        .header("cookie", &cookie)
        .json(&json!({
            "account_id":"actual-account",
            "remember":true,
            "auto_grouping":true
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(remembered["remember_password"], true, "{remembered}");
    assert_eq!(remembered["password_saved"], true, "{remembered}");
    assert!(!remembered.to_string().contains("typed-secret"));
    let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(stored["accounts"][0]["password"], "typed-secret");
    assert_eq!(stored["accounts"][0]["auto_grouping"], true);
    assert_eq!(
        stored["accounts"][0]["session"]["access_token"],
        "browser-token"
    );
    task.abort();
}

#[tokio::test]
async fn ipc_http_errors_keep_original_route_auth_order_and_envelopes() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cases = [
        (
            "POST",
            "/ipc/hello",
            json!({}),
            401,
            "unauthorized",
            "Core IPC authentication failed",
        ),
        (
            "GET",
            "/ipc/events",
            Value::Null,
            401,
            "unauthorized",
            "Core IPC authentication failed",
        ),
        (
            "POST",
            "/ipc/does-not-exist",
            json!({}),
            404,
            "not_found",
            "Core IPC route is unavailable",
        ),
        (
            "POST",
            "/ipc/host/desktop/whatever",
            json!({}),
            404,
            "not_found",
            "Core IPC route is unavailable",
        ),
        (
            "POST",
            "/ipc/host/relay/remember",
            json!({}),
            401,
            "unauthorized",
            "Core IPC authentication failed",
        ),
        (
            "POST",
            "/ipc/host/relay/unknown",
            json!({}),
            404,
            "not_found",
            "Core IPC route is unavailable",
        ),
        (
            "POST",
            "/ipc/host/relay/browser/unknown",
            json!({}),
            404,
            "not_found",
            "Core IPC route is unavailable",
        ),
    ];
    for (method, path, body, status, code, message) in cases {
        let request = if method == "GET" {
            server.http.get(format!("{}{path}", server.base))
        } else {
            server
                .http
                .post(format!("{}{path}", server.base))
                .json(&body)
        };
        let response = request.send().await.unwrap();
        assert_eq!(response.status().as_u16(), status, "{method} {path}");
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some("application/json; charset=utf-8"),
            "{method} {path}"
        );
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({
                "protocol_version":1,
                "request_id":"invalid",
                "ok":false,
                "error":{"code":code,"message":message,"retryable":false}
            }),
            "{method} {path}"
        );
    }
    for path in [
        "/ipc/host/file-upload",
        "/ipc/host/relay/resources",
        "/ipc/host/relay/import",
        "/ipc/host/relay/remember",
        "/ipc/host/relay/browser/start",
        "/ipc/host/secret/capability",
    ] {
        let response = server
            .http
            .post(format!("{}{path}", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 401, "{path}");
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some("application/json; charset=utf-8"),
            "{path}"
        );
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "unauthorized"
        );
    }
}

#[tokio::test]
async fn provider_placeholder_can_be_applied_without_a_connection() {
    let server =
        Server::start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
    let cookie = server.login_cookie().await;
    let add = |provider: Value, revision: u64| {
        json!({"revision":revision,"action":{
            "domain":"providers_models","type":"provider.add","payload":{"provider":provider}
        }})
    };
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            add(json!({"name":"新供应商","enabled":true,"models":[]}), 0),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision(&result)}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let state = &snapshot["result"]["snapshot"];
    let row = &state["domains"]["providers_models"]["providers"][0];
    assert_eq!(row["id"], "新供应商");
    assert_eq!(row["enabled"], true);
    assert_eq!(row["models"], json!([]));
    assert_eq!(row["key_states"], json!([]));
    let saved: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(saved["providers"]["新供应商"]["enabled"], true);
    assert!(saved["providers"]["新供应商"].get("api_base").is_none());
    assert_eq!(saved["model_list"], json!([]));
    for provider in [
        json!({"name":"新供应商"}),
        json!({"name":"invalid","api_base":"bad url"}),
    ] {
        let rejected = server
            .ipc(
                &cookie,
                "dispatch",
                add(provider, state["revision"].as_u64().unwrap()),
            )
            .await;
        assert_eq!(rejected["ok"], false);
    }
    let model = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":state["revision"],"action":{
                "domain":"providers_models","type":"model.add","payload":{
                    "provider_id":"新供应商","model":{"name":"新模型","upstream_model":"新模型","enabled":true,"order":0}
                }
            }}),
        )
        .await;
    assert_eq!(model["ok"], true, "{model}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision(&model)}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(saved["model_list"][0]["model_name"], "新模型");
    assert_eq!(
        saved["model_list"][0]["litellm_params"]["model"],
        "openai/新模型"
    );
    assert!(
        saved["model_list"][0]["litellm_params"]
            .get("api_base")
            .is_none()
    );
    let listing = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(listing.status(), 200);
    let models: Value = listing.json().await.unwrap();
    assert_eq!(models["data"][0]["id"], "新模型");
}

#[tokio::test]
async fn model_prefix_defaults_apply_in_live_runtime_without_serializing_endpoint_overrides() {
    let server =
        Server::start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
    let cookie = server.login_cookie().await;
    let cases = [
        ("openai", "openai/example"),
        ("anthropic", "anthropic/claude"),
        ("gemini", "gemini/gemini-2.5-flash"),
        ("xai", "xai/grok-4"),
        ("deepseek", "deepseek/deepseek-chat"),
        ("mistral", "mistral/mistral-large"),
        ("groq", "groq/llama-3.3-70b-versatile"),
        ("openrouter", "openrouter/meta-llama/llama-3.3"),
        ("perplexity", "perplexity/sonar"),
        ("together", "together_ai/meta-llama/Llama-3"),
        ("unknown", "custom/provider-model"),
    ];
    let mut current = 0;
    for (index, (provider_id, upstream)) in cases.into_iter().enumerate() {
        let provider = format!("P{provider_id}");
        let added = server.ipc(&cookie, "dispatch", json!({"revision":current,"action":{
            "domain":"providers_models","type":"provider.add","payload":{"provider":{"name":provider,"enabled":true,"models":[]}}
        }})).await;
        assert_eq!(added["ok"], true, "{added}");
        current = revision(&added);
        let public = format!("route-{index}");
        let routed = server.ipc(&cookie, "dispatch", json!({"revision":current,"action":{
            "domain":"providers_models","type":"model.add","payload":{"provider_id":provider,"model":{"name":public,"upstream_model":upstream,"enabled":true,"order":index}}
        }})).await;
        assert_eq!(routed["ok"], true, "{routed}");
        current = revision(&routed);
    }
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":current}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let doc: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(doc["providers"].as_object().unwrap().len(), cases.len());
    for row in doc["model_list"].as_array().unwrap() {
        assert!(row["litellm_params"].get("api_base").is_none(), "{row}");
    }
    let listing = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(listing.status(), 200);
    let listing: Value = listing.json().await.unwrap();
    assert_eq!(listing["data"].as_array().unwrap().len(), cases.len());
}

#[tokio::test]
async fn relay_login_distinguishes_email_validation_from_a_credential_refusal() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let received = Arc::new(Mutex::new(Vec::new()));
    let count = calls.clone();
    let bodies = received.clone();
    let router = Router::new().fallback(move |uri: Uri, body: String| {
        let count = count.clone();
        let bodies = bodies.clone();
        async move {
            assert_eq!(uri.path(), "/api/v1/auth/login");
            count.fetch_add(1, SeqCst);
            let body: Value = serde_json::from_str(&body).unwrap();
            bodies.lock().unwrap().push(body.clone());
            if body["password"] == "bare-account-password" {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "code": 400,
                        "message": "Invalid request: Key: 'LoginRequest.Email' Error:Field validation for 'Email' failed on the 'email' tag"
                    })),
                )
                    .into_response();
            }
            assert_eq!(body["password"], "wrong-password");
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "code": "AUTH_INVALID_CREDENTIALS",
                    "message": "invalid"
                })),
            )
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    let payload = |password: &str| {
        json!({
            "account_id":"account",
            "type":"sub2api",
            "origin":origin,
            "label":"Fixture",
            "username":"bare-account",
            "password":password,
            "pending_account":true
        })
    };

    let invalid = server
        .http
        .post(format!("{}/ipc/host/relay/login", server.base))
        .header("cookie", &cookie)
        .json(&payload("bare-account-password"))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), reqwest::StatusCode::BAD_REQUEST);
    let invalid: Value = invalid.json().await.unwrap();
    assert_eq!(invalid["error"]["code"], "relay_login_email_required");
    assert_eq!(
        invalid["error"]["message"],
        "Relay login requires the account's email address"
    );
    assert!(!file.exists());
    {
        let bodies = received.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(
            bodies[0],
            json!({"email":"bare-account","password":"bare-account-password"})
        );
    }

    let rejected = server
        .http
        .post(format!("{}/ipc/host/relay/login", server.base))
        .header("cookie", &cookie)
        .json(&payload("wrong-password"))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
    let rejected: Value = rejected.json().await.unwrap();
    assert_eq!(rejected["error"]["code"], "relay_login_rejected");
    assert_eq!(rejected["error"]["message"], "Relay login was rejected");
    assert!(!file.exists());
    assert_eq!(calls.load(SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn relay_login_drops_a_set_cookie_header_the_original_parser_rejects() {
    use axum::{
        Json, Router,
        http::{HeaderValue, Uri, header::SET_COOKIE},
        response::IntoResponse,
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().fallback(move |uri: Uri| async move {
        assert_eq!(uri.path(), "/api/user/login");
        let mut response = Json(json!({
            "data":{"user":{"email":"person@example.test"}}
        }))
        .into_response();
        response
            .headers_mut()
            .append(SET_COOKIE, HeaderValue::from_static("session=keep; Path=/"));
        response
            .headers_mut()
            .append(SET_COOKIE, HeaderValue::from_static("legacy=1; $Bogus=2"));
        response
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    let response = server
        .http
        .post(format!("{}/ipc/host/relay/login", server.base))
        .header("cookie", &cookie)
        .json(&json!({
            "account_id":"account",
            "type":"newapi",
            "origin":origin,
            "label":"Fixture",
            "username":"person@example.test",
            "password":"password",
            "pending_account":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let response: Value = response.json().await.unwrap();
    assert_eq!(response["login_status"], "signed_in", "{response}");
    assert_eq!(response["username"], "person@example.test");
    let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved["accounts"][0]["session"]["cookie"], "session=keep");
    assert!(!saved.to_string().contains("legacy"));
    task.abort();
}

#[tokio::test]
async fn retired_provider_auth_metadata_is_read_and_saved_under_current_names() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  ofm:
    enabled: false
    api_base: https://ofm.example.test/v1
    api_keys: [{name: our-free-model-local, value: fixture-ofm-key}]
    x-young-router-provider-auth: {kind: opencode2dsh_login, credential_ref: provider-auth-a}
  wbi:
    enabled: false
    api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_AI_BASE
    api_keys: [{name: workbuddy-local, value: os.environ/YOUNG_ROUTER_WORKBUDDY_AI_KEY}]
    x-young-router-provider-auth: {kind: workbuddy_ai_login, credential_ref: provider-auth-b}
model_list:
  - model_name: workbuddy-model
    litellm_params:
      model: openai/workbuddy-local
      api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_AI_BASE
      api_key: os.environ/YOUNG_ROUTER_WORKBUDDY_AI_KEY
    model_info: {id: a1b2c3d4, provider: wbi}
"#;
    let server = Server::start(raw);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    let providers = snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap();
    let ofm = providers.iter().find(|row| row["id"] == "ofm").unwrap();
    assert_eq!(ofm["auth_kind"], "our_free_model_login", "{ofm}");
    let workbuddy = providers.iter().find(|row| row["id"] == "wbi").unwrap();
    assert_eq!(
        workbuddy["auth_kind"], "workbuddy_global_login",
        "{workbuddy}"
    );
    assert_eq!(
        workbuddy["api_base"], "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE",
        "{workbuddy}"
    );
    assert_eq!(workbuddy["models"][0]["api_key_configured"], true);

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "revision":snapshot["result"]["snapshot"]["revision"],
                "domain":"providers_models"
            }),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        saved["providers"]["ofm"]["x-young-router-provider-auth"],
        json!({
            "kind":"our_free_model_login",
            "credential_ref":"provider-auth-a"
        })
    );
    assert_eq!(
        saved["providers"]["wbi"]["x-young-router-provider-auth"],
        json!({
            "kind":"workbuddy_global_login",
            "credential_ref":"provider-auth-b"
        })
    );
    assert_eq!(
        saved["providers"]["wbi"]["api_base"],
        "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE"
    );
    assert_eq!(
        saved["providers"]["wbi"]["api_keys"][0]["value"],
        "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY"
    );
    assert_eq!(
        saved["model_list"][0]["litellm_params"]["api_base"],
        "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE"
    );
    assert_eq!(
        saved["model_list"][0]["litellm_params"]["api_key"],
        "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY"
    );
}
