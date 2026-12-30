use super::*;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

fn wizard_target(token: &str, key_name: &str) -> String {
    format!("__wizard_provider__{token}\x1f{key_name}")
}

async fn secret_capability(server: &Server, cookie: &str, endpoint: &str, target: &str) -> Value {
    server
        .http
        .post(format!("{}/ipc/host/secret/{endpoint}", server.base))
        .header("cookie", cookie)
        .json(&json!({
            "domain":"providers_models",
            "field":"api_key",
            "target":target
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn stage_secret(server: &Server, cookie: &str, target: &str, value: &str) -> Value {
    let capability = secret_capability(server, cookie, "capability", target).await;
    let token = capability["secret_token"]
        .as_str()
        .unwrap_or_else(|| panic!("missing secret token: {capability}"));
    let response = server
        .http
        .post(format!("{}/ipc/host/secret/stage", server.base))
        .header("cookie", cookie)
        .json(&json!({"secret_token":token,"value":value}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap()
}

async fn secret_present(server: &Server, cookie: &str, target: &str) -> bool {
    let capability = secret_capability(server, cookie, "capability", target).await;
    capability["present"] == true
}

async fn read_secret(server: &Server, cookie: &str, target: &str) -> String {
    let capability = secret_capability(server, cookie, "read-capability", target).await;
    let token = capability["secret_read_token"]
        .as_str()
        .unwrap_or_else(|| panic!("missing read token: {capability}"));
    let read = server
        .http
        .post(format!("{}/ipc/host/secret/read", server.base))
        .header("cookie", cookie)
        .json(&json!({"secret_read_token":token}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    read["value"].as_str().unwrap_or_default().to_owned()
}

async fn snapshot(server: &Server, cookie: &str) -> Value {
    server.ipc(cookie, "snapshot", json!({})).await
}

async fn current_revision(server: &Server, cookie: &str) -> u64 {
    snapshot(server, cookie).await["result"]["snapshot"]["revision"]
        .as_u64()
        .unwrap()
}

fn providers<'a>(snapshot: &'a Value) -> &'a Vec<Value> {
    snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"]
        .as_array()
        .unwrap()
}

fn key_states(provider: &Value) -> Vec<(String, bool)> {
    provider["key_states"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| {
            (
                key["name"].as_str().unwrap().to_owned(),
                key["configured"] == true,
            )
        })
        .collect()
}

const EMPTY: &str = "general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n";

#[tokio::test]
async fn staged_key_is_readable_adopted_and_never_leaked() {
    let server = Server::start(EMPTY);
    let cookie = server.login_cookie().await;
    let secret = "replace-staged-secret";
    let target = wizard_target("wizard-1", "quartz");
    let staged = stage_secret(&server, &cookie, &target, secret).await;
    assert_eq!(staged["present"], true);
    assert!(secret_present(&server, &cookie, &target).await);
    assert_eq!(read_secret(&server, &cookie, &target).await, secret);

    let before = snapshot(&server, &cookie).await;
    assert_eq!(before["result"]["snapshot"]["revision"], 1);
    assert_eq!(providers(&before).len(), 0);
    assert!(!before.to_string().contains(secret));

    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{
                        "provider":{
                            "name":"New Provider",
                            "api_base":"https://example.test/v1",
                            "auth_kind":"api_key",
                            "enabled":true,
                            "models":[],
                            "create_default_api_key":true,
                            "initial_api_key_name":"quartz"
                        },
                        "pending_api_key":"wizard-1"
                    }
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert!(!created.to_string().contains(secret));
    let after = snapshot(&server, &cookie).await;
    let list = providers(&after);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "New Provider");
    assert_eq!(key_states(&list[0]), vec![("quartz".to_owned(), true)]);
    assert!(!after.to_string().contains(secret));
    assert!(!secret_present(&server, &cookie, &target).await);

    let revision = created["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let disk: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        disk["providers"]["New Provider"]["api_keys"][0]["value"],
        secret
    );
}

#[tokio::test]
async fn wizard_renames_key_and_preserves_staging_across_refusals() {
    let server = Server::start(EMPTY);
    let cookie = server.login_cookie().await;
    let first_target = wizard_target("wizard-2", "quartz");
    stage_secret(&server, &cookie, &first_target, "replace-renamed-secret").await;
    let revision = current_revision(&server, &cookie).await;
    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{
                        "provider":{
                            "name":"Renamed Provider",
                            "api_base":"https://example.test/v1",
                            "auth_kind":"api_key",
                            "create_default_api_key":true,
                            "initial_api_key_name":"renamed",
                            "models":[]
                        },
                        "pending_api_key":"wizard-2"
                    }
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    let state = snapshot(&server, &cookie).await;
    assert_eq!(
        key_states(&providers(&state)[0]),
        vec![("renamed".to_owned(), true)]
    );

    let retry_target = wizard_target("wizard-3", "quartz");
    stage_secret(&server, &cookie, &retry_target, "replace-retry-secret").await;
    let revision = current_revision(&server, &cookie).await;
    let duplicate = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{
                        "provider":{
                            "name":"Renamed Provider",
                            "api_base":"https://example.test/v1",
                            "auth_kind":"api_key",
                            "create_default_api_key":true,
                            "initial_api_key_name":"quartz",
                            "models":[]
                        },
                        "pending_api_key":"wizard-3"
                    }
                }
            }),
        )
        .await;
    assert_eq!(duplicate["ok"], false, "{duplicate}");
    assert_eq!(duplicate["error"]["code"], "provider_name_duplicate");
    assert!(secret_present(&server, &cookie, &retry_target).await);
    let retried = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{
                        "provider":{
                            "name":"Retry Provider",
                            "api_base":"https://example.test/v1",
                            "auth_kind":"api_key",
                            "create_default_api_key":true,
                            "initial_api_key_name":"quartz",
                            "models":[]
                        },
                        "pending_api_key":"wizard-3"
                    }
                }
            }),
        )
        .await;
    assert_eq!(retried["ok"], true, "{retried}");
    assert!(!secret_present(&server, &cookie, &retry_target).await);

    let target = wizard_target("wizard-4", "quartz");
    stage_secret(&server, &cookie, &target, "replace-valid-token").await;
    let revision = current_revision(&server, &cookie).await;
    for token in [target.as_str(), "wizard-missing"] {
        let refused = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision":revision,
                    "action":{
                        "domain":"providers_models",
                        "type":"provider.add",
                        "payload":{
                            "provider":{
                                "name":format!("Refused {token}"),
                                "api_base":"https://example.test/v1",
                                "auth_kind":"api_key",
                                "create_default_api_key":true,
                                "initial_api_key_name":"quartz",
                                "models":[]
                            },
                            "pending_api_key":token
                        }
                    }
                }),
            )
            .await;
        assert_eq!(refused["ok"], false, "{refused}");
        assert!(secret_present(&server, &cookie, &target).await);
    }
    let adopted = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{
                        "provider":{
                            "name":"Adopted Provider",
                            "api_base":"https://example.test/v1",
                            "auth_kind":"api_key",
                            "create_default_api_key":true,
                            "initial_api_key_name":"quartz",
                            "models":[]
                        },
                        "pending_api_key":"wizard-4"
                    }
                }
            }),
        )
        .await;
    assert_eq!(adopted["ok"], true, "{adopted}");
    assert!(!secret_present(&server, &cookie, &target).await);
}

#[tokio::test]
async fn finishing_a_wizard_reuses_only_the_same_normalized_provider_endpoint() {
    let server = Server::start(EMPTY);
    let cookie = server.login_cookie().await;
    let existing = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{"provider":{
                        "name":"Gateway",
                        "api_base":"https://gateway.example/v1",
                        "create_default_api_key":true,
                        "initial_api_key_name":"older"
                    }}
                }
            }),
        )
        .await;
    assert_eq!(existing["ok"], true, "{existing}");
    stage_secret(
        &server,
        &cookie,
        &format!("Gateway{}older", '\u{1f}'),
        "fixture-original-key",
    )
    .await;
    let target = wizard_target("wizard-reuse", "initial");
    stage_secret(&server, &cookie, &target, "fixture-wizard-key").await;
    let revision = current_revision(&server, &cookie).await;
    let conflict = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{
                        "provider":{
                            "name":"Gateway",
                            "api_base":"https://other.example/v1",
                            "auth_kind":"api_key",
                            "create_default_api_key":true,
                            "initial_api_key_name":"new-key",
                            "models":[]
                        },
                        "pending_api_key":"wizard-reuse",
                        "reuse_same_provider":true
                    }
                }
            }),
        )
        .await;
    assert_eq!(conflict["ok"], false, "{conflict}");
    assert_eq!(conflict["error"]["code"], "provider_name_duplicate");
    assert!(secret_present(&server, &cookie, &target).await);

    let reused = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{
                        "provider":{
                            "name":"Gateway",
                            "api_base":"https://gateway.example",
                            "auth_kind":"api_key",
                            "create_default_api_key":true,
                            "initial_api_key_name":"new-key",
                            "models":[]
                        },
                        "pending_api_key":"wizard-reuse",
                        "reuse_same_provider":true
                    }
                }
            }),
        )
        .await;
    assert_eq!(reused["ok"], true, "{reused}");
    let state = snapshot(&server, &cookie).await;
    assert_eq!(providers(&state).len(), 1);
    assert_eq!(
        key_states(&providers(&state)[0]),
        vec![("older".to_owned(), true), ("new-key".to_owned(), true)]
    );
    assert!(!secret_present(&server, &cookie, &target).await);
    assert!(!reused.to_string().contains("fixture-wizard-key"));

    let revision = reused["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let disk = fs::read_to_string(server.dir.path().join("router.yaml")).unwrap();
    assert!(disk.contains("fixture-original-key"));
    assert!(disk.contains("fixture-wizard-key"));
}

#[tokio::test]
async fn discard_cancel_and_pending_eviction_follow_the_wizard_token() {
    let server = Server::start(EMPTY);
    let cookie = server.login_cookie().await;
    let target = wizard_target("wizard-8", "quartz");
    stage_secret(&server, &cookie, &target, "replace-discarded-secret").await;
    let revision = current_revision(&server, &cookie).await;
    let full = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.discard_pending_key",
                    "payload":{"pending_api_key":target}
                }
            }),
        )
        .await;
    assert_eq!(full["ok"], true, "{full}");
    assert!(secret_present(&server, &cookie, &target).await);
    let revision = full["result"]["revision"].as_u64().unwrap();
    let discarded = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.discard_pending_key",
                    "payload":{"pending_api_key":"wizard-8"}
                }
            }),
        )
        .await;
    assert_eq!(discarded["ok"], true, "{discarded}");
    assert!(!secret_present(&server, &cookie, &target).await);

    let cancelled_target = wizard_target("wizard-cancel", "quartz");
    stage_secret(
        &server,
        &cookie,
        &cancelled_target,
        "replace-cancelled-secret",
    )
    .await;
    let revision = current_revision(&server, &cookie).await;
    let cancelled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"cancel",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(cancelled["ok"], true, "{cancelled}");
    assert!(!secret_present(&server, &cookie, &cancelled_target).await);

    for index in 1..=5 {
        let target = wizard_target(&format!("wizard-evict-{index}"), "quartz");
        stage_secret(
            &server,
            &cookie,
            &target,
            &format!("replace-evict-secret-{index}"),
        )
        .await;
    }
    assert!(!secret_present(&server, &cookie, &wizard_target("wizard-evict-1", "quartz")).await);
    for index in 2..=5 {
        assert!(
            secret_present(
                &server,
                &cookie,
                &wizard_target(&format!("wizard-evict-{index}"), "quartz")
            )
            .await
        );
    }
}

#[tokio::test]
async fn pending_listing_uses_the_staged_key_without_creating_a_provider() {
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push((
                    "/v1/models".into(),
                    headers["authorization"].to_str().unwrap().into(),
                ));
                Json(json!({"object":"list","data":[{"id":"model-a"}]}))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let server = Server::start(EMPTY);
    let cookie = server.login_cookie().await;
    let target = wizard_target("wizard-5", "quartz");
    stage_secret(&server, &cookie, &target, "replace-staged-secret").await;
    let revision = current_revision(&server, &cookie).await;
    let fetched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"pending_provider":{
                        "pending_api_key":"wizard-5",
                        "name":"New Provider",
                        "api_base":format!("{origin}/v1"),
                        "api_key_name":"quartz"
                    }}
                }
            }),
        )
        .await;
    assert_eq!(fetched["ok"], true, "{fetched}");
    let summary = &fetched["result"]["action_summary"];
    assert_eq!(summary["operation"], "fetch_models");
    assert_eq!(summary["provider_id"], "wizard-5");
    assert_eq!(summary["available"], true);
    assert_eq!(summary["attempts"], 1);
    assert_eq!(summary["api_key_name"], "quartz");
    assert_eq!(summary["models"], json!(["model-a"]));
    assert!(!fetched.to_string().contains("replace-staged-secret"));
    assert_eq!(
        *seen.lock().unwrap(),
        vec![("/v1/models".into(), "Bearer replace-staged-secret".into())]
    );
    let state = snapshot(&server, &cookie).await;
    assert_eq!(providers(&state).len(), 0);
    assert!(secret_present(&server, &cookie, &target).await);
    task.abort();
}

#[tokio::test]
async fn pending_listing_failures_are_single_request_verdicts() {
    let server = Server::start(EMPTY);
    let cookie = server.login_cookie().await;

    let unauthorized_count = Arc::new(AtomicUsize::new(0));
    let count = unauthorized_count.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v1/models",
        get(move || {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"error":{"message":"refused"}})),
                )
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let target = wizard_target("wizard-10", "quartz");
    stage_secret(&server, &cookie, &target, "replace-refused-secret").await;
    let revision = current_revision(&server, &cookie).await;
    let refused = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"pending_provider":{
                        "pending_api_key":"wizard-10",
                        "name":"Refusing",
                        "api_base":format!("{origin}/v1"),
                        "api_key_name":"quartz"
                    }}
                }
            }),
        )
        .await;
    let summary = &refused["result"]["action_summary"];
    assert_eq!(summary["available"], false, "{refused}");
    assert_eq!(summary["attempts"], 1);
    assert_eq!(
        summary["detail"],
        "The provider model endpoint rejected the request"
    );
    assert_eq!(unauthorized_count.load(Ordering::SeqCst), 1);
    assert!(secret_present(&server, &cookie, &target).await);
    task.abort();

    let invalid_count = Arc::new(AtomicUsize::new(0));
    let count = invalid_count.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v1/models",
        get(move || {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Json(json!({"data":"not-a-list"}))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let target = wizard_target("wizard-invalid", "quartz");
    stage_secret(&server, &cookie, &target, "replace-invalid-secret").await;
    let revision = current_revision(&server, &cookie).await;
    let invalid = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"pending_provider":{
                        "pending_api_key":"wizard-invalid",
                        "name":"Invalid",
                        "api_base":format!("{origin}/v1"),
                        "api_key_name":"quartz"
                    }}
                }
            }),
        )
        .await;
    let summary = &invalid["result"]["action_summary"];
    assert_eq!(summary["available"], false, "{invalid}");
    assert_eq!(summary["attempts"], 1);
    assert_eq!(
        summary["detail"],
        "The provider model endpoint returned an invalid model list"
    );
    assert_eq!(invalid_count.load(Ordering::SeqCst), 1);
    task.abort();

    let drop_count = Arc::new(AtomicUsize::new(0));
    let count = drop_count.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            count.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    let target = wizard_target("wizard-drop", "quartz");
    stage_secret(&server, &cookie, &target, "replace-dropped-secret").await;
    let revision = current_revision(&server, &cookie).await;
    let dropped = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"pending_provider":{
                        "pending_api_key":"wizard-drop",
                        "name":"Flaky Edge",
                        "api_base":format!("{origin}/v1"),
                        "api_key_name":"quartz"
                    }}
                }
            }),
        )
        .await;
    let summary = &dropped["result"]["action_summary"];
    assert_eq!(summary["available"], false, "{dropped}");
    assert_eq!(summary["attempts"], 1);
    assert_eq!(
        summary["detail"],
        "The provider model endpoint is unavailable"
    );
    assert_eq!(drop_count.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn anthropic_root_lists_with_its_headers_and_keeps_its_path() {
    let seen = Arc::new(Mutex::new(Vec::<(String, String, String, String)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/anthropic/v1/models",
        get(move |headers: HeaderMap| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push((
                    "/anthropic/v1/models".into(),
                    headers
                        .get("x-api-key")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .into(),
                    headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .into(),
                    headers
                        .get("anthropic-version")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .into(),
                ));
                Json(json!({
                    "data":[
                        {"id":"MiniMax-M4","type":"model"},
                        {"id":"MiniMax-M3.1-Flash","type":"model"}
                    ],
                    "has_more":false
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let server = Server::start(EMPTY);
    let cookie = server.login_cookie().await;
    let target = wizard_target("wizard-anthropic", "quartz");
    stage_secret(&server, &cookie, &target, "replace-anthropic-secret").await;
    let revision = current_revision(&server, &cookie).await;
    let base = format!("{origin}/anthropic");
    let fetched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"pending_provider":{
                        "pending_api_key":"wizard-anthropic",
                        "name":"minimax",
                        "api_base":base,
                        "api_key_name":"quartz"
                    }}
                }
            }),
        )
        .await;
    let summary = &fetched["result"]["action_summary"];
    assert_eq!(summary["available"], true, "{fetched}");
    assert_eq!(
        summary["models"],
        json!(["MiniMax-M4", "MiniMax-M3.1-Flash"])
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(
            "/anthropic/v1/models".into(),
            "replace-anthropic-secret".into(),
            "".into(),
            "2023-06-01".into()
        )]
    );

    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{
                        "provider":{
                            "name":"minimax",
                            "api_base":base,
                            "auth_kind":"api_key",
                            "enabled":true,
                            "models":[],
                            "create_default_api_key":true,
                            "initial_api_key_name":"quartz"
                        },
                        "pending_api_key":"wizard-anthropic"
                    }
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    let revision = created["result"]["revision"].as_u64().unwrap();
    let added = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"providers_models",
                    "type":"model.add_many",
                    "payload":{
                        "provider_id":"minimax",
                        "models":[{
                            "name":"minimax-m4",
                            "upstream_model":"MiniMax-M4",
                            "imported":true,
                            "imported_name_case":"lower",
                            "api_key_name":"quartz",
                            "enabled":true,
                            "order":0
                        }]
                    }
                }
            }),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
    let state = snapshot(&server, &cookie).await;
    let model = &providers(&state)[0]["models"][0];
    assert_eq!(model["upstream_url_surface"], "anthropic");
    assert_eq!(model["upstream_protocol_mode"], "fixed");
    assert_eq!(model["litellm_model"], "anthropic/MiniMax-M4");
    assert_eq!(model["model_name"], "minimax-m4");
    let revision = added["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let disk: Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(disk["providers"]["minimax"]["api_base"], base);
    assert_eq!(
        disk["model_list"][0]["litellm_params"]["model"],
        "anthropic/MiniMax-M4"
    );
    task.abort();
}

#[tokio::test]
async fn listing_windows_are_remembered_for_routes_and_absent_values_stay_null() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v1/models",
        get(|| async {
            Json(json!({
                "object":"list",
                "data":[
                    {"id":"wide-model","context_length":1_048_576},
                    {"id":"narrow-model","limit":{"context":200_000}},
                    {"id":"silent-model"}
                ]
            }))
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  demo:\n    api_base: {origin}/v1\n    api_keys:\n      - {{name: default, value: replace-listing-secret}}\nmodel_list: []\n"
    );
    let server = Server::start(&raw);
    let cookie = server.login_cookie().await;
    let fetched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":"demo","api_key_name":"default"}
                }
            }),
        )
        .await;
    let summary = &fetched["result"]["action_summary"];
    assert_eq!(summary["available"], true, "{fetched}");
    assert_eq!(
        summary["model_windows"],
        json!({"wide-model":1_048_576u64,"narrow-model":200_000u64})
    );

    let added = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"model.add_many",
                    "payload":{
                        "provider_id":"demo",
                        "models":[
                            {"name":"wide-model","upstream_model":"wide-model"},
                            {"name":"narrow-model","upstream_model":"narrow-model"},
                            {"name":"silent-model","upstream_model":"silent-model"}
                        ]
                    }
                }
            }),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
    let state = snapshot(&server, &cookie).await;
    let models = providers(&state)[0]["models"].as_array().unwrap();
    let window = |name: &str| {
        models
            .iter()
            .find(|model| model["upstream_model"] == name)
            .unwrap()["upstream_context_window"]
            .clone()
    };
    assert_eq!(window("wide-model"), json!(1_048_576u64));
    assert_eq!(window("narrow-model"), json!(200_000u64));
    assert!(window("silent-model").is_null());
    task.abort();
}

async fn pending_create(server: &Server, cookie: &str, token: &str) -> Value {
    let revision = current_revision(server, cookie).await;
    server
        .ipc(
            cookie,
            "dispatch",
            json!({"revision":revision,"action":{
                "domain":"providers_models","type":"provider.add","payload":{
                    "provider":{"name":"Pending Fixture","api_base":"http://127.0.0.1:9/v1",
                        "create_default_api_key":true,"initial_api_key_name":"Main"},
                    "pending_api_key":token
                }
            }}),
        )
        .await
}

async fn pending_catalog(server: &Server, cookie: &str, token: &str, origin: &str) -> Value {
    let revision = current_revision(server, cookie).await;
    server
        .ipc(
            cookie,
            "dispatch",
            json!({"revision":revision,"action":{
                "domain":"providers_models","type":"providers.fetch_models","payload":{
                    "pending_provider":{"pending_api_key":token,"api_base":format!("{origin}/v1"),
                        "api_key_name":"Main"}
                }
            }}),
        )
        .await
}

#[tokio::test]
async fn pending_wizard_tokens_reject_other_session_read_write_create_catalog_and_discard() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v1/models",
        get(move || {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Json(json!({"data":[{"id":"fixture-model"}]}))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut allowed = Vec::new();
    for operation in [
        "capability",
        "read-capability",
        "leased-read",
        "write",
        "create",
        "catalog",
        "discard",
    ] {
        let server = Server::start(EMPTY);
        let owner = server.login_cookie().await;
        let other = server.login_cookie().await;
        assert_ne!(owner, other);
        let target = wizard_target("owned-token", "Main");
        // A read lease issued while a token is unclaimed must not follow a
        // different session that subsequently stages credentials under it.
        let before = secret_capability(&server, &other, "read-capability", &target).await;
        stage_secret(&server, &owner, &target, "fixture-owner-credential").await;
        let reply = match operation {
            "capability" | "read-capability" => {
                secret_capability(&server, &other, operation, &target).await
            }
            "leased-read" => server
                .http
                .post(format!("{}/ipc/host/secret/read", server.base))
                .header("cookie", &other)
                .json(&json!({"secret_read_token":before["secret_read_token"]}))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap(),
            "write" => {
                let capability = secret_capability(&server, &other, "capability", &target).await;
                if capability["secret_token"].is_string() {
                    server.http.post(format!("{}/ipc/host/secret/stage", server.base))
                        .header("cookie", &other)
                        .json(&json!({"secret_token":capability["secret_token"],"value":"fixture-other-credential"}))
                        .send().await.unwrap().json::<Value>().await.unwrap()
                } else {
                    capability
                }
            }
            "create" => pending_create(&server, &other, "owned-token").await,
            "catalog" => pending_catalog(&server, &other, "owned-token", &origin).await,
            "discard" => {
                let revision = current_revision(&server, &other).await;
                server
                    .ipc(
                        &other,
                        "dispatch",
                        json!({"revision":revision,"action":{
                            "domain":"providers_models","type":"provider.discard_pending_key",
                            "payload":{"pending_api_key":"owned-token"}
                        }}),
                    )
                    .await
            }
            _ => unreachable!(),
        };
        if reply["ok"] != false {
            allowed.push(operation);
        } else {
            assert_eq!(reply["error"]["code"], "invalid_secret", "{operation}");
            assert!(!reply.to_string().contains("fixture-owner-credential"));
            assert_eq!(
                read_secret(&server, &owner, &target).await,
                "fixture-owner-credential"
            );
            assert!(providers(&snapshot(&server, &owner).await).is_empty());
        }
        if operation == "discard" && reply["ok"] == false {
            let revision = current_revision(&server, &owner).await;
            let discarded = server
                .ipc(
                    &owner,
                    "dispatch",
                    json!({"revision":revision,"action":{
                        "domain":"providers_models","type":"provider.discard_pending_key",
                        "payload":{"pending_api_key":"owned-token"}
                    }}),
                )
                .await;
            assert_eq!(discarded["ok"], true, "{discarded}");
            assert!(!secret_present(&server, &owner, &target).await);
        }
    }
    task.abort();
    assert!(
        allowed.is_empty(),
        "other-owner operations were allowed: {allowed:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn pending_wizard_logout_retires_only_its_owner_and_preserves_own_session_use() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| {
            let count = count.clone();
            async move {
                assert_eq!(
                    headers["authorization"],
                    "Bearer fixture-survivor-credential"
                );
                count.fetch_add(1, Ordering::SeqCst);
                Json(json!({"data":[{"id":"fixture-model"}]}))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(EMPTY);
    let owner = server.login_cookie().await;
    let survivor = server.login_cookie().await;
    let retired_target = wizard_target("retired-token", "Main");
    let surviving_target = wizard_target("surviving-token", "Main");
    stage_secret(
        &server,
        &owner,
        &retired_target,
        "fixture-retired-credential",
    )
    .await;
    stage_secret(
        &server,
        &survivor,
        &surviving_target,
        "fixture-survivor-credential",
    )
    .await;
    let lease = secret_capability(&server, &owner, "read-capability", &retired_target).await;
    let logout = server
        .http
        .post(format!("{}/ipc/web/logout", server.base))
        .header("cookie", &owner)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::OK);
    let logged_out_read = server
        .http
        .post(format!("{}/ipc/host/secret/read", server.base))
        .header("cookie", &owner)
        .json(&json!({"secret_read_token":lease["secret_read_token"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(logged_out_read.status(), StatusCode::UNAUTHORIZED);
    assert!(!secret_present(&server, &survivor, &retired_target).await);
    let unavailable = pending_create(&server, &survivor, "retired-token").await;
    assert_eq!(unavailable["ok"], false, "{unavailable}");
    assert_eq!(unavailable["error"]["code"], "domain_error");
    let unavailable = pending_catalog(&server, &survivor, "retired-token", &origin).await;
    assert_eq!(unavailable["ok"], false, "{unavailable}");
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    let state = snapshot(&server, &survivor).await;
    assert!(providers(&state).is_empty());
    assert_eq!(
        state["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
        false
    );
    assert_eq!(
        read_secret(&server, &survivor, &surviving_target).await,
        "fixture-survivor-credential"
    );
    let listed = pending_catalog(&server, &survivor, "surviving-token", &origin).await;
    assert_eq!(listed["ok"], true, "{listed}");
    assert_eq!(
        listed["result"]["action_summary"]["models"],
        json!(["fixture-model"])
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(!listed.to_string().contains("fixture-survivor-credential"));
    let created = pending_create(&server, &survivor, "surviving-token").await;
    assert_eq!(created["ok"], true, "{created}");
    assert!(!secret_present(&server, &survivor, &surviving_target).await);
    assert_eq!(
        key_states(&providers(&snapshot(&server, &survivor).await)[0]),
        vec![("Main".into(), true)]
    );
    task.abort();
}

#[tokio::test]
async fn pending_wizard_cancel_reload_and_capacity_do_not_retire_another_owner() {
    let server = Server::start(EMPTY);
    let owner = server.login_cookie().await;
    let survivor = server.login_cookie().await;
    let surviving_target = wizard_target("surviving-token", "Main");
    stage_secret(
        &server,
        &survivor,
        &surviving_target,
        "fixture-survivor-credential",
    )
    .await;
    for operation in [
        "cancel",
        "reset",
        "reload",
        "restore_defaults",
        "reload-method",
    ] {
        let target = wizard_target("owner-token", "Main");
        stage_secret(&server, &owner, &target, "fixture-owner-credential").await;
        let revision = current_revision(&server, &owner).await;
        let result = if operation == "reload-method" {
            server
                .ipc(
                    &owner,
                    "reload",
                    json!({"domain":"providers_models","revision":revision}),
                )
                .await
        } else {
            server
                .ipc(
                    &owner,
                    "dispatch",
                    json!({"revision":revision,"action":{
                        "domain":"providers_models","type":operation,"payload":{}
                    }}),
                )
                .await
        };
        assert_eq!(result["ok"], true, "{result}");
        assert!(!secret_present(&server, &owner, &target).await);
        assert_eq!(
            read_secret(&server, &survivor, &surviving_target).await,
            "fixture-survivor-credential",
            "{operation}"
        );
    }
    for index in 0..5 {
        stage_secret(
            &server,
            &owner,
            &wizard_target(&format!("capacity-{index}"), "Main"),
            "fixture-capacity",
        )
        .await;
    }
    assert!(!secret_present(&server, &owner, &wizard_target("capacity-0", "Main")).await);
    assert_eq!(
        read_secret(&server, &survivor, &surviving_target).await,
        "fixture-survivor-credential"
    );
    let created = pending_create(&server, &survivor, "surviving-token").await;
    assert_eq!(created["ok"], true, "{created}");
}

#[tokio::test]
async fn pending_wizard_inputs_survive_an_unrelated_external_provider_refresh() {
    let server = Server::start(EMPTY);
    let owner = server.login_cookie().await;
    let other = server.login_cookie().await;
    let target = wizard_target("owner-token", "Main");
    let other_target = wizard_target("other-token", "Main");
    stage_secret(&server, &owner, &target, "fixture-owner-credential").await;
    stage_secret(&server, &other, &other_target, "fixture-other-credential").await;
    fs::write(
        server.dir.path().join("router.yaml"),
        format!("{EMPTY}# unrelated external refresh\n"),
    )
    .unwrap();
    let state = snapshot(&server, &owner).await;
    assert_eq!(state["ok"], true, "{state}");
    assert_eq!(
        state["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
        false
    );
    assert_eq!(
        read_secret(&server, &owner, &target).await,
        "fixture-owner-credential"
    );
    assert_eq!(
        read_secret(&server, &other, &other_target).await,
        "fixture-other-credential"
    );
    let created = pending_create(&server, &owner, "owner-token").await;
    assert_eq!(created["ok"], true, "{created}");
    assert!(!secret_present(&server, &owner, &target).await);
    assert_eq!(
        read_secret(&server, &other, &other_target).await,
        "fixture-other-credential"
    );
}

#[tokio::test]
async fn explicit_unavailable_wizard_tokens_never_create_an_empty_credential_provider() {
    let server = Server::start(EMPTY);
    let cookie = server.login_cookie().await;
    for token in [
        json!("missing-token"),
        json!(""),
        json!("   "),
        Value::Null,
        json!(42),
    ] {
        let result = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision":0,"action":{
                    "domain":"providers_models","type":"provider.add","payload":{
                        "provider":{"name":"Unavailable Fixture","api_base":"http://127.0.0.1:9/v1",
                            "create_default_api_key":true,"initial_api_key_name":"Main"},
                        "pending_api_key":token
                    }
                }}),
            )
            .await;
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(result["error"]["code"], "domain_error");
        let state = snapshot(&server, &cookie).await;
        assert!(providers(&state).is_empty());
        assert_eq!(state["result"]["snapshot"]["revision"], 0);
        assert_eq!(
            state["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
            false
        );
    }
}

#[tokio::test]
async fn create_default_key_can_wait_for_a_later_secret_edit() {
    let server = Server::start(EMPTY);
    let cookie = server.login_cookie().await;
    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"provider.add",
                    "payload":{"provider":{
                        "name":"Empty Slot",
                        "api_base":"https://example.test/v1",
                        "auth_kind":"api_key",
                        "create_default_api_key":true,
                        "initial_api_key_name":"placeholder",
                        "models":[]
                    }}
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    let state = snapshot(&server, &cookie).await;
    assert_eq!(
        key_states(&providers(&state)[0]),
        vec![("placeholder".to_owned(), false)]
    );
}
