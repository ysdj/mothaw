use super::*;

// Ported from tests/test_core_service_reload.py. Echo the received upstream
// model in the response so the assertions exercise the gateway's live routes.
async fn provider_server() -> Server {
    use axum::{Json, Router, routing::post};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route("/v1/responses", post(|Json(body): Json<Value>| async move {
        Json(json!({"id":"resp_fixture","object":"response","status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":body["model"]}]}]}))
    }));
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    Server::start(&format!(
        r#"
general_settings: {{master_key: client}}
providers:
  primary:
    api_base: http://{addr}/v1
    api_keys: [{{name: default, value: replace-me}}]
model_list:
  - model_name: public-chat
    litellm_params: {{model: openai/old-chat, api_base: http://{addr}/v1, api_key: replace-me}}
    model_info: {{id: deadbeef, provider: primary, upstream_url_surface: openai/responses}}
litellm_settings:
  public_model_groups: [public-chat]
"#
    ))
}

async fn request_model(server: &Server) -> reqwest::Response {
    server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"public-chat","input":"hello"}))
        .send()
        .await
        .unwrap()
}

async fn assert_forwarded_model(server: &Server, expected: &str) {
    let reply = request_model(server).await.json::<Value>().await.unwrap();
    assert_eq!(
        reply["output"][0]["content"][0]["text"], expected,
        "{reply}"
    );
}

async fn apply_model_change(server: &Server, cookie: &str) {
    let snapshot = server.ipc(cookie, "snapshot", json!({})).await;
    let staged = server
        .ipc(
            cookie,
            "dispatch",
            json!({
                "revision": snapshot["result"]["snapshot"]["revision"],
                "action": {
                    "type":"model.patch", "domain":"providers_models",
                    "payload":{"provider_id":"primary","model_id":"deadbeef",
                        "changes":{"upstream_model":"openai/new-chat"}}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let saved_model = || {
        let yaml: Value = serde_yaml::from_str(
            &fs::read_to_string(server.dir.path().join("router.yaml")).unwrap(),
        )
        .unwrap();
        yaml["model_list"][0]["litellm_params"]["model"].clone()
    };
    assert_eq!(saved_model(), "openai/old-chat");
    let applied = server
        .ipc(
            cookie,
            "apply",
            json!({
                "domain":"providers_models", "revision": staged["result"]["revision"]
            }),
        )
        .await;
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_eq!(saved_model(), "openai/new-chat");
}

#[tokio::test]
async fn provider_apply_reloads_service_after_source_config_commit() {
    let server = provider_server().await;
    let cookie = server.login_cookie().await;
    assert_forwarded_model(&server, "old-chat").await;
    apply_model_change(&server, &cookie).await;
    assert_forwarded_model(&server, "new-chat").await;
}

#[tokio::test]
async fn provider_apply_does_not_start_a_stopped_service() {
    let server = provider_server().await;
    let cookie = server.login_cookie().await;
    let stopped = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"type":"service.stop"}}),
        )
        .await;
    assert_eq!(stopped["ok"], true, "{stopped}");
    apply_model_change(&server, &cookie).await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let state = &snapshot["result"]["snapshot"];
    assert_eq!(state["service"]["state"], "stopped");
    let reply = request_model(&server).await;
    assert_eq!(reply.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        reply.json::<Value>().await.unwrap()["error"]["code"],
        "service_stopped"
    );
    let started = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":state["revision"],"action":{"type":"service.start"}}),
        )
        .await;
    assert_eq!(started["ok"], true, "{started}");
    assert_forwarded_model(&server, "new-chat").await;
}

#[tokio::test]
async fn snapshot_exposes_actual_running_service_and_lifecycle_actions_are_defined() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["state"],
        "running"
    );
    assert_eq!(snapshot["result"]["snapshot"]["service"]["running"], true);
    assert!(
        snapshot["result"]["snapshot"]["service"]["port"]
            .as_u64()
            .is_some()
    );
    for operation in ["status", "health", "start", "start_async"] {
        let result = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision":0,"action":{"type":format!("service.{operation}")}}),
            )
            .await;
        assert_eq!(result["ok"], true, "{operation}: {result}");
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(
            snapshot["result"]["snapshot"]["service"]["state"],
            "running"
        );
    }
    let unknown = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"type":"service.nope"}}),
        )
        .await;
    assert_eq!(unknown["ok"], false, "{unknown}");
}

#[tokio::test]
async fn repeated_service_health_checks_do_not_advance_the_config_revision() {
    // Migrated from tests/test_core_operations.py::
    // test_unchanged_service_health_does_not_publish_a_new_revision.
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(initial["ok"], true, "{initial}");
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();
    let mut last_state = initial["result"]["snapshot"]["service"]["state"].clone();

    for _ in 0..2 {
        let checked = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision": revision,
                    "action": {"type":"service.health"}
                }),
            )
            .await;
        assert_eq!(checked["ok"], true, "{checked}");
        let after = server.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(after["ok"], true, "{after}");
        assert_eq!(after["result"]["snapshot"]["revision"], revision);
        assert_eq!(after["result"]["snapshot"]["service"]["state"], last_state);
        last_state = after["result"]["snapshot"]["service"]["state"].clone();
    }
}

#[tokio::test]
async fn stopping_and_restarting_gateway_keeps_core_and_management_ui_alive() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let key = "sk-young-router";

    let listed = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth(key)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), reqwest::StatusCode::OK);
    let healthy = server
        .http
        .get(format!("{}/health", server.base))
        .bearer_auth(key)
        .send()
        .await
        .unwrap();
    assert_eq!(healthy.status(), reqwest::StatusCode::OK);

    let stopped = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"type":"service.stop"}}),
        )
        .await;
    assert_eq!(stopped["ok"], true, "{stopped}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["ok"], true,
        "Core UI session ended after gateway stop"
    );
    assert_eq!(snapshot["result"]["snapshot"]["service"]["running"], false);
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["state"],
        "stopped"
    );

    let unavailable = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth(key)
        .send()
        .await
        .unwrap();
    assert_eq!(
        unavailable.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        unavailable.json::<Value>().await.unwrap()["error"]["code"],
        "service_stopped"
    );
    let stopped_health = server
        .http
        .get(format!("{}/health", server.base))
        .bearer_auth(key)
        .send()
        .await
        .unwrap();
    assert_eq!(
        stopped_health.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        stopped_health.json::<Value>().await.unwrap()["error"]["code"],
        "service_stopped"
    );
    let ui = server
        .http
        .get(format!("{}/ui/", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(ui.status(), reqwest::StatusCode::OK);
    let saved = std::fs::read_to_string(server.dir.path().join("router.yaml")).unwrap();
    std::fs::write(
        server.dir.path().join("router.yaml"),
        saved.replace("default-chat", "debug-chat"),
    )
    .unwrap();
    let restarted_core_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(restarted_core_dir.path().join(".litellm-runtime")).unwrap();
    std::fs::copy(
        server.dir.path().join("router.yaml"),
        restarted_core_dir.path().join("router.yaml"),
    )
    .unwrap();
    std::fs::copy(
        server.dir.path().join(".litellm-runtime/service-stopped"),
        restarted_core_dir
            .path()
            .join(".litellm-runtime/service-stopped"),
    )
    .unwrap();
    let restarted_core = Server::launch(restarted_core_dir);
    let restarted_cookie = restarted_core.login_cookie().await;
    let stopped_after_core_restart = restarted_core
        .ipc(&restarted_cookie, "snapshot", json!({}))
        .await;
    assert_eq!(stopped_after_core_restart["ok"], true);
    let restart_revision = stopped_after_core_restart["result"]["snapshot"]["revision"]
        .as_u64()
        .unwrap();
    assert_eq!(
        stopped_after_core_restart["result"]["snapshot"]["service"]["state"], "stopped",
        "Core restart must retain an explicit service-stop intent"
    );
    assert_eq!(
        stopped_after_core_restart["result"]["snapshot"]["service"]["route_count"],
        1
    );

    let started = restarted_core
        .ipc(
            &restarted_cookie,
            "dispatch",
            json!({"revision":restart_revision,"action":{"type":"service.start"}}),
        )
        .await;
    assert_eq!(started["ok"], true, "{started}");
    let listed_again = restarted_core
        .http
        .get(format!("{}/v1/models", restarted_core.base))
        .bearer_auth(key)
        .send()
        .await
        .unwrap();
    assert_eq!(listed_again.status(), reqwest::StatusCode::OK);
    let listed_again: Value = listed_again.json().await.unwrap();
    assert!(
        listed_again["data"]
            .as_array()
            .is_some_and(|data| data.iter().any(|row| row["id"] == "debug-chat")),
        "service.start must publish the saved configuration"
    );
    let saved = std::fs::read_to_string(server.dir.path().join("router.yaml")).unwrap();
    std::fs::write(
        server.dir.path().join("router.yaml"),
        saved.replace("debug-chat", "restart-chat"),
    )
    .unwrap();
    let current = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(current["ok"], true, "{current}");
    let current_revision = current["result"]["snapshot"]["revision"].as_u64().unwrap();
    let restarted = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":current_revision,"action":{"type":"service.restart"}}),
        )
        .await;
    assert_eq!(restarted["ok"], true, "{restarted}");
    let restarted_models = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth(key)
        .send()
        .await
        .unwrap();
    assert_eq!(restarted_models.status(), reqwest::StatusCode::OK);
    assert!(
        restarted_models.json::<Value>().await.unwrap()["data"]
            .as_array()
            .is_some_and(|data| data.iter().any(|row| row["id"] == "restart-chat")),
        "service.restart must publish the saved configuration"
    );
    let healthy_again = restarted_core
        .http
        .get(format!("{}/health", restarted_core.base))
        .bearer_auth(key)
        .send()
        .await
        .unwrap();
    assert_eq!(healthy_again.status(), reqwest::StatusCode::OK);
    assert!(
        restarted_core
            .ipc(&restarted_cookie, "snapshot", json!({}))
            .await["ok"]
            == true
    );
}

#[tokio::test]
async fn service_preferences_reload_and_reclaim_port_match_the_running_instance() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["auto_start_state"],
        "disabled"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["launch_background_state"],
        "disabled"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["auto_update_enabled"],
        true
    );

    let dispatch = |revision, operation: &str| json!({"revision":revision,"action":{"type":format!("service.{operation}")}});
    let start = server
        .ipc(&cookie, "dispatch", dispatch(0, "autostart_enable"))
        .await;
    assert_eq!(start["ok"], true, "{start}");
    assert_eq!(start["result"]["revision"], 1);
    assert!(
        server
            .dir
            .path()
            .join(".litellm-runtime/autostart.enabled")
            .is_file()
    );
    let background = server
        .ipc(&cookie, "dispatch", dispatch(1, "launch_background_enable"))
        .await;
    assert_eq!(background["ok"], true, "{background}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["launch_background_state"],
        "enabled"
    );
    let no_updates = server
        .ipc(&cookie, "dispatch", dispatch(2, "auto_update_disable"))
        .await;
    assert_eq!(no_updates["ok"], true, "{no_updates}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["auto_update_enabled"],
        false
    );
    assert!(
        server
            .dir
            .path()
            .join(".litellm-runtime/auto-update.disabled")
            .is_file()
    );
    let updates = server
        .ipc(&cookie, "dispatch", dispatch(3, "auto_update_enable"))
        .await;
    assert_eq!(updates["ok"], true, "{updates}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["auto_update_enabled"],
        true
    );
    assert!(
        !server
            .dir
            .path()
            .join(".litellm-runtime/auto-update.disabled")
            .exists()
    );
    let no_start = server
        .ipc(&cookie, "dispatch", dispatch(4, "autostart_disable"))
        .await;
    assert_eq!(no_start["ok"], true, "{no_start}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["auto_start_state"],
        "disabled"
    );
    assert!(
        !server
            .dir
            .path()
            .join(".litellm-runtime/autostart.enabled")
            .exists()
    );
    let no_background = server
        .ipc(
            &cookie,
            "dispatch",
            dispatch(5, "launch_background_disable"),
        )
        .await;
    assert_eq!(no_background["ok"], true, "{no_background}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["launch_background_state"],
        "disabled"
    );
    assert!(
        !server
            .dir
            .path()
            .join(".litellm-runtime/launch-background.enabled")
            .exists()
    );
    let reclaimed = server
        .ipc(&cookie, "dispatch", dispatch(6, "reclaim_port"))
        .await;
    assert_eq!(reclaimed["ok"], true, "{reclaimed}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["state"],
        "running"
    );
    let reloaded = server.ipc(&cookie, "dispatch", dispatch(6, "reload")).await;
    assert_eq!(reloaded["ok"], true, "{reloaded}");
    assert_eq!(reloaded["result"]["revision"], 7);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["service"]["route_count"], 1);
}

#[tokio::test]
async fn launch_background_state_file_location_is_overridable() {
    let override_dir = tempfile::tempdir().unwrap();
    let state_dir = override_dir.path().join("private");
    let override_path = state_dir.join("custom-background.enabled");
    let server = Server::start_with_env(
        include_str!("../../config.example.yaml"),
        &[(
            "YOUNG_ROUTER_LAUNCH_BACKGROUND_STATE_FILE".into(),
            override_path.to_string_lossy().into_owned(),
        )],
    );
    let cookie = server.login_cookie().await;
    let default_path = server
        .dir
        .path()
        .join(".litellm-runtime/launch-background.enabled");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["launch_background_state"],
        "disabled"
    );
    assert!(!override_path.exists());
    assert!(!default_path.exists());

    fs::create_dir(&state_dir).unwrap();
    fs::write(&override_path, "1\n").unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["launch_background_state"],
        "enabled"
    );

    let disabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{"type":"service.launch_background_disable"}}),
        )
        .await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    assert!(!override_path.exists());
    assert!(!default_path.exists());
    fs::remove_dir(&state_dir).unwrap();

    let enabled = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":1,"action":{"type":"service.launch_background_enable"}}),
        )
        .await;
    assert_eq!(enabled["ok"], true, "{enabled}");
    assert_eq!(fs::read_to_string(&override_path).unwrap(), "1\n");
    assert!(!default_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&override_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["launch_background_state"],
        "enabled"
    );
}

fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

#[tokio::test]
async fn stopping_the_gateway_releases_its_port_while_core_stays_available() {
    let port = free_loopback_port();
    let server = Server::start_on_port(include_str!("../../config.example.yaml"), port);
    let cookie = server.login_cookie().await;
    let running = server
        .http
        .get(format!("{}/v1/models", server.proxy_base))
        .bearer_auth("sk-young-router")
        .send()
        .await
        .unwrap();
    assert_eq!(running.status(), reqwest::StatusCode::OK);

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
    let after = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(after["ok"], true, "{after}");
    assert_eq!(after["result"]["snapshot"]["service"]["state"], "stopped");
    assert_eq!(
        after["result"]["snapshot"]["service"]["port_conflict"],
        Value::Null
    );

    let released = std::net::TcpListener::bind(("127.0.0.1", port))
        .expect("service.stop must release the configured gateway port");
    drop(released);

    let gated = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth("sk-young-router")
        .send()
        .await
        .unwrap();
    assert_eq!(gated.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        gated.json::<Value>().await.unwrap()["error"]["code"],
        "service_stopped"
    );

    let revision = after["result"]["snapshot"]["revision"].as_u64().unwrap();
    let started = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"type":"service.start"}}),
        )
        .await;
    assert_eq!(started["ok"], true, "{started}");
    let running_again = server
        .http
        .get(format!("{}/v1/models", server.proxy_base))
        .bearer_auth("sk-young-router")
        .send()
        .await
        .unwrap();
    assert_eq!(running_again.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn an_occupied_port_keeps_core_available_and_reclaim_restarts_the_gateway() {
    let port = free_loopback_port();
    let holder = Server::start_on_port(include_str!("../../config.example.yaml"), port);
    let holder_models = holder
        .http
        .get(format!("{}/v1/models", holder.proxy_base))
        .bearer_auth("sk-young-router")
        .send()
        .await
        .unwrap();
    assert_eq!(holder_models.status(), reqwest::StatusCode::OK);

    let conflicted = Server::start_on_port(include_str!("../../config.example.yaml"), port);
    let cookie = conflicted.login_cookie().await;
    let snapshot = conflicted.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["state"],
        "stopped"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["port_conflict"],
        json!({"port": port})
    );
    assert_eq!(snapshot["result"]["snapshot"]["service"]["running"], false);

    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let refused = conflicted
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"type":"service.start"}}),
        )
        .await;
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "port_occupied", "{refused}");
    let snapshot = conflicted.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["state"],
        "stopped"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["port_conflict"],
        json!({"port": port})
    );
    assert!(
        snapshot["result"]["snapshot"]["service"]
            .get("detail")
            .is_none()
    );
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let reclaimed = conflicted
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"type":"service.reclaim_port"}}),
        )
        .await;
    assert_eq!(reclaimed["ok"], true, "{reclaimed}");
    let after = conflicted.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(after["ok"], true, "{after}");
    assert_eq!(after["result"]["snapshot"]["service"]["state"], "running");
    assert_eq!(
        after["result"]["snapshot"]["service"]["port_conflict"],
        Value::Null
    );
    let models = conflicted
        .http
        .get(format!("{}/v1/models", conflicted.proxy_base))
        .bearer_auth("sk-young-router")
        .send()
        .await
        .unwrap();
    assert_eq!(models.status(), reqwest::StatusCode::OK);
    drop(holder);
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_drains_messages_before_and_after_first_output() {
    exercise_messages_shutdown(false).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn desktop_update_interrupts_messages_before_and_after_first_output() {
    exercise_messages_shutdown(true).await;
}

#[cfg(unix)]
async fn exercise_messages_shutdown(update: bool) {
    use axum::{Router, body::Body, response::IntoResponse};
    use std::time::Duration;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (started, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().fallback(move || {
        let started = started.clone();
        async move {
            let events = async_stream::stream! {
                let (release, wait) = tokio::sync::oneshot::channel();
                let (finish, ending) = tokio::sync::oneshot::channel();
                started.send((release, finish)).unwrap();
                wait.await.unwrap();
                for event in [
                    json!({"type":"message_start", "message":{"type":"message","role":"assistant","id":"msg_test","content":[]}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"first"}}),
                ] {
                    yield Ok::<_, std::convert::Infallible>(format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()));
                }
                ending.await.unwrap();
                for event in [
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                    json!({"type":"message_stop"}),
                ] {
                    yield Ok(format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()));
                }
            };
            ([("content-type", "text/event-stream")], Body::from_stream(events)).into_response()
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut server = Server::start(&format!(
        r#"general_settings: {{master_key: client}}
model_list:
  - model_name: claude-opus-5-6
    litellm_params: {{model: anthropic/claude-opus-5-6, api_key: k, api_base: http://{addr}}}
    model_info: {{id: a1b2c3d4, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}
"#
    ));
    let request = || {
        let send = server
            .http
            .post(format!("{}/v1/messages", server.proxy_base))
            .bearer_auth("client")
            .json(
                &json!({"model":"claude-opus-5-6","stream":true,"max_tokens":64,
                "messages":[{"role":"user","content":"hi"}]}),
            )
            .send();
        tokio::spawn(send)
    };
    let first = request();
    let (release_first, finish_first) = arrivals.recv().await.unwrap();
    release_first.send(()).unwrap();
    let mut streaming = first.await.unwrap().unwrap();
    let mut first_body = Vec::new();
    while !String::from_utf8_lossy(&first_body).contains("text_delta") {
        first_body.extend_from_slice(&streaming.chunk().await.unwrap().unwrap());
    }
    let second = request();
    let (release, finish_second) = arrivals.recv().await.unwrap();
    let channel = update.then(|| {
        let path = server
            .dir
            .path()
            .join(".litellm-runtime")
            .join(format!("dev-loop-{}.sock", server.child.id()));
        tokio::net::UnixListener::bind(path).unwrap()
    });
    // SAFETY: only this test's own gateway child receives the signal.
    assert_eq!(
        unsafe { libc::kill(server.child.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    if let Some(channel) = channel {
        use tokio::io::AsyncReadExt;
        let (mut sender, _) = tokio::time::timeout(Duration::from_secs(3), channel.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sender.read_u8().await.unwrap(), b'L');
        drop(sender);
        // Both upstream responses remain blocked until the old gateway exits.
        tokio::time::timeout(Duration::from_secs(3), async {
            while server.child.try_wait().unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(streaming.bytes().await.is_err());
            assert!(second.await.unwrap().is_err());
        })
        .await
        .expect("desktop update waited for active streams");
        upstream.abort();
        return;
    } else {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    release.send(()).unwrap();
    finish_second.send(()).unwrap();
    finish_first.send(()).unwrap();
    first_body.extend_from_slice(&streaming.bytes().await.unwrap());
    let second_body = second.await.unwrap().unwrap().bytes().await.unwrap();
    for bytes in [first_body.as_slice(), second_body.as_ref()] {
        let text = std::str::from_utf8(bytes).unwrap();
        assert_eq!(text.matches("event: message_start").count(), 1);
        assert_eq!(text.matches("event: content_block_delta").count(), 1);
        assert_eq!(text.matches("event: message_stop").count(), 1);
        assert!(!text.contains("event: error"));
    }
    assert!(arrivals.try_recv().is_err());
    tokio::time::timeout(Duration::from_secs(3), async {
        while server.child.try_wait().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("gateway did not exit after draining both streams");
    upstream.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_exits_promptly_with_a_long_lived_ipc_event_stream() {
    let mut server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let subscribed = server.ipc(&cookie, "subscribe", json!({})).await;
    assert_eq!(subscribed["ok"], true, "{subscribed}");
    let subscription_id = subscribed["result"]["subscription_id"].as_str().unwrap();
    let events = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={subscription_id}&timeout=25",
            server.base
        ))
        .header("cookie", &cookie)
        .send();
    let event_task = tokio::spawn(events);
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // SAFETY: the test only signals its own child process.
    unsafe {
        libc::kill(server.child.id() as libc::pid_t, libc::SIGTERM);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = server.child.kill();
            panic!("SIGTERM did not stop the runtime within 3 seconds");
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    assert!(status.success() || status.code().is_none(), "{status}");
    event_task.abort();
}

#[tokio::test]
async fn runtime_secrets_use_session_bound_one_time_native_leases() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let other = server.login_cookie().await;
    let endpoint = format!("{}/ipc/host/secret", server.base);
    let read_capability = server
        .http
        .post(format!("{endpoint}/read-capability"))
        .header("cookie", &cookie)
        .json(&json!({
            "domain": "runtime",
            "field": "setting",
            "target": "YOUNG_ROUTER_MASTER_KEY"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(read_capability.status(), reqwest::StatusCode::OK);
    let read_capability = read_capability.json::<Value>().await.unwrap();
    assert_eq!(
        read_capability
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        [
            "present",
            "protocol_version",
            "revision",
            "secret_read_token"
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    );
    assert_eq!(read_capability["present"], true);
    assert_ne!(read_capability["secret_read_token"], "sk-young-router");
    let read_token = read_capability["secret_read_token"].as_str().unwrap();
    let wrong_reader = server
        .http
        .post(format!("{endpoint}/read"))
        .header("cookie", &other)
        .json(&json!({"secret_read_token": read_token}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_reader.status(), reqwest::StatusCode::BAD_REQUEST);
    let read = server
        .http
        .post(format!("{endpoint}/read"))
        .header("cookie", &cookie)
        .json(&json!({"secret_read_token": read_token}))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), reqwest::StatusCode::OK);
    assert_eq!(
        read.json::<Value>().await.unwrap(),
        json!({"protocol_version": 1, "value": "sk-young-router"})
    );
    let replay = server
        .http
        .post(format!("{endpoint}/read"))
        .header("cookie", &cookie)
        .json(&json!({"secret_read_token": read_token}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), reqwest::StatusCode::BAD_REQUEST);

    let capability = server
        .http
        .post(format!("{endpoint}/capability"))
        .header("cookie", &cookie)
        .json(&json!({
            "domain": "runtime",
            "field": "setting",
            "target": "YOUNG_ROUTER_MASTER_KEY",
            "purpose": "settings"
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(capability["present"], true);
    let token = capability["secret_token"].as_str().unwrap();
    let wrong_writer = server
        .http
        .post(format!("{endpoint}/stage"))
        .header("cookie", &other)
        .json(&json!({"secret_token": token, "value": "fixture-key"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_writer.status(), reqwest::StatusCode::BAD_REQUEST);
    let staged = server
        .http
        .post(format!("{endpoint}/stage"))
        .header("cookie", &cookie)
        .json(&json!({"secret_token": token, "value": "fixture-key"}))
        .send()
        .await
        .unwrap();
    assert_eq!(staged.status(), reqwest::StatusCode::OK);
    let staged = staged.json::<Value>().await.unwrap();
    assert_eq!(staged["revision"], 1);
    assert_eq!(staged["present"], true);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["runtime"]["dirty"],
        true
    );
    assert!(
        snapshot["result"]["snapshot"]["domains"]["runtime"]["values"]
            .get("YOUNG_ROUTER_MASTER_KEY")
            .is_none()
    );
    let config = server.dir.path().join("router.yaml");
    assert!(
        fs::read_to_string(&config)
            .unwrap()
            .contains("sk-young-router")
    );
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": 1, "domain": "runtime"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert!(fs::read_to_string(&config).unwrap().contains("fixture-key"));
    assert!(
        !fs::read_to_string(&config)
            .unwrap()
            .contains("sk-young-router")
    );
    let replay = server
        .http
        .post(format!("{endpoint}/stage"))
        .header("cookie", &cookie)
        .json(&json!({"secret_token": token, "value": "second-key"}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn runtime_web_password_and_multiline_vision_secret_round_trip() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let endpoint = format!("{}/ipc/host/secret", server.base);
    for (target, expected) in [
        ("YOUNG_ROUTER_WEB_PASSWORD", "browser-fixture"),
        (
            "YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON",
            r#"{"enabled":true,"backend":"local"}"#,
        ),
    ] {
        let capability = server
            .http
            .post(format!("{endpoint}/capability"))
            .header("cookie", &cookie)
            .json(&json!({
                "domain": "runtime",
                "field": "setting",
                "target": target
            }))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let staged = server
            .http
            .post(format!("{endpoint}/stage"))
            .header("cookie", &cookie)
            .json(&json!({
                "secret_token": capability["secret_token"],
                "value": expected
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(staged.status(), reqwest::StatusCode::OK);
        let read = server
            .http
            .post(format!("{endpoint}/read-capability"))
            .header("cookie", &cookie)
            .json(&json!({
                "domain": "runtime",
                "field": "setting",
                "target": target
            }))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let response = server
            .http
            .post(format!("{endpoint}/read"))
            .header("cookie", &cookie)
            .json(&json!({"secret_read_token": read["secret_read_token"]}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(response["value"], expected);
    }
}

async fn wait_for_proxy_supervision(server: &Server, cookie: &str) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let reply = server
                .ipc(cookie, "logs", json!({"tab":"scheduled-tasks"}))
                .await;
            if let Some(run) = reply["result"]["log"]["records"]
                .as_array()
                .and_then(|records| records.iter().find(|row| row["id"] == "proxy-supervision"))
                .and_then(|row| row["history"].as_array())
                .and_then(|rows| rows.first())
                .cloned()
            {
                return run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("proxy supervision pass did not finish")
}

#[tokio::test]
async fn service_supervisor_recovers_a_stopped_gateway_after_port_conflict_clears() {
    let port = free_loopback_port();
    let holder = Server::start_on_port(include_str!("../../config.example.yaml"), port);
    let blocked = Server::start_on_port(include_str!("../../config.example.yaml"), port);
    let cookie = blocked.login_cookie().await;
    let before = blocked.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(before["result"]["snapshot"]["service"]["state"], "stopped");
    assert_eq!(
        before["result"]["snapshot"]["service"]["port_conflict"],
        json!({"port": port})
    );
    let runtime = blocked.dir.path().join(".litellm-runtime");
    let now = chrono::Utc::now().timestamp();
    fs::write(
        runtime.join("route-recovery-state.json"),
        json!({"recoveries":{"live":{"heartbeat_at":now}}}).to_string(),
    )
    .unwrap();
    fs::write(
        runtime.join("deployment-cooldowns.json"),
        json!({"cooldowns":{"live":{"cooldown_until":now + 60}}}).to_string(),
    )
    .unwrap();
    let with_state = blocked.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        with_state["result"]["snapshot"]["service"]["route_recovery"],
        json!({"summary":"1 recovering / 1 cooldown","recovering":1,"cooldown":1})
    );

    drop(holder);
    let run = wait_for_proxy_supervision(&blocked, &cookie).await;
    assert_eq!(run["outcome"], "succeeded", "{run}");
    assert_eq!(run["detail"]["phase"], "start", "{run}");
    assert_eq!(run["detail"]["previous_state"], "stopped", "{run}");
    assert_eq!(run["detail"]["state"], "running", "{run}");

    let after = blocked.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(after["result"]["snapshot"]["service"]["state"], "running");
    assert_eq!(after["result"]["snapshot"]["service"]["running"], true);
    assert_eq!(
        after["result"]["snapshot"]["service"]["port_conflict"],
        Value::Null
    );
    assert_eq!(
        after["result"]["snapshot"]["service"]["route_recovery"],
        json!({"summary":"0 recovering / 0 cooldown","recovering":0,"cooldown":0})
    );
    assert!(!runtime.join("route-recovery-state.json").exists());
    assert!(!runtime.join("deployment-cooldowns.json").exists());
    let listed = blocked
        .http
        .get(format!("{}/v1/models", blocked.proxy_base))
        .bearer_auth("sk-young-router")
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn service_supervisor_does_not_undo_an_explicit_stop() {
    let server = Server::start(include_str!("../../config.example.yaml"));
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
    assert!(
        server
            .dir
            .path()
            .join(".litellm-runtime/service-stopped")
            .is_file()
    );

    let run = wait_for_proxy_supervision(&server, &cookie).await;
    assert_eq!(run["outcome"], "skipped", "{run}");
    let after = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(after["result"]["snapshot"]["service"]["state"], "stopped");
    assert_eq!(after["result"]["snapshot"]["service"]["running"], false);
}

#[tokio::test]
async fn service_restart_disconnects_an_in_flight_stream_without_a_synthetic_terminal() {
    use axum::body::Body;
    use axum::response::IntoResponse;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(|| async move {
        let stream = futures_util::stream::unfold(0u8, |state| async move {
            match state {
                0 => Some((
                    Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                        b"data: {\"choices\":[{\"delta\":{\"content\":\"one\"}}]}\n\n",
                    )),
                    1u8,
                )),
                _ => {
                    std::future::pending::<()>().await;
                    None
                }
            }
        });
        (
            [("content-type", "text/event-stream")],
            Body::from_stream(stream),
        )
            .into_response()
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        r#"general_settings: {{master_key: client}}
model_list:
  - model_name: Probe
    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1, order: 0}}
    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
"#
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let mut response = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","stream":true,"messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), response.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("one"));

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let restarted = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision": revision, "action": {"type": "service.restart"}}),
        )
        .await;
    assert_eq!(restarted["ok"], true, "{restarted}");

    // The replaced listener aborts its live connection: the client sees the
    // body cut instead of a synthesized terminal ("router_restarting" or a
    // response.failed event).
    let cut = tokio::time::timeout(std::time::Duration::from_secs(3), response.chunk())
        .await
        .expect("service.restart must disconnect the in-flight stream");
    match cut {
        Ok(Some(bytes)) => panic!(
            "the replaced listener must not keep streaming: {}",
            String::from_utf8_lossy(&bytes)
        ),
        Ok(None) | Err(_) => {}
    }

    // The replacement listener accepts and serves a fresh request.
    let mut again = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({"model":"Probe","stream":true,"messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 200);
    let again_first = tokio::time::timeout(std::time::Duration::from_secs(5), again.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&again_first).contains("one"));
    upstream.abort();
}
