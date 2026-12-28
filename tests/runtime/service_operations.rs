use super::*;

#[tokio::test]
async fn managed_service_reads_use_provider_dispatch_summary_without_staging() {
    let server = Server::start_with_env(
        include_str!("../../config.example.yaml"),
        &[
            ("OUR_FREE_MODEL_BASE".into(), "http://127.0.0.1:1".into()),
            (
                "OUR_FREE_MODEL_KILO_BASE".into(),
                "http://127.0.0.1:2/api/v1".into(),
            ),
        ],
    );
    let cookie = server.login_cookie().await;
    for operation in [
        "workbuddy_status",
        "workbuddy_models",
        "our_free_model_status",
        "our_free_model_models",
    ] {
        let response = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision":0,
                    "action":{
                        "domain":"providers_models",
                        "type":operation,
                        "payload":{}
                    }
                }),
            )
            .await;
        assert_eq!(response["ok"], true, "{operation}: {response}");
        assert_eq!(response["result"]["revision"], 0, "{operation}");
        assert_eq!(
            response["result"]["action_summary"]["operation"], operation,
            "{operation}: {response}"
        );
        if operation == "our_free_model_status" {
            let versions: Value =
                serde_json::from_str(include_str!("../../src/upstream/versions.json")).unwrap();
            let providers = response["result"]["action_summary"]["providers"]
                .as_object()
                .unwrap();
            assert_eq!(providers.len(), 2);
            for status in providers.values() {
                assert_eq!(status["version"], versions["dsh-our-free-model"]);
            }
        }
        if operation == "our_free_model_models" {
            assert_eq!(response["result"]["action_summary"]["available"], false);
            assert_eq!(
                response["result"]["action_summary"]["detail"],
                "upstream_unavailable"
            );
        }
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(snapshot["result"]["snapshot"]["revision"], 0);
    }
    let stale = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"workbuddy_status",
                    "payload":{}
                }
            }),
        )
        .await;
    assert_eq!(stale["ok"], true, "{stale}");
    assert_eq!(stale["result"]["revision"], 0, "{stale}");
}

#[tokio::test]
async fn service_provider_auth_actions_use_the_original_public_names() {
    let config = r#"providers:
  codex:
    enabled: true
    api_base: https://chatgpt.com/backend-api/codex
    x-young-router-provider-auth:
      kind: openai_login
      credential_ref: acct-1
    auth_accounts:
      - ref: acct-1
        label: primary
        enabled: true
model_list: []
general_settings:
  master_key: sk-router-test
"#;
    let server = Server::start(config);
    let cookie = server.login_cookie().await;
    for (action, expected_operation, expected_status) in [
        (
            "service_provider.auth_status",
            "service_provider_auth_status",
            "signed_out",
        ),
        (
            "service_provider.auth_cancel",
            "service_provider_auth_cancel",
            "signed_out",
        ),
        (
            "service_provider.auth_logout",
            "service_provider_auth_logout",
            "signed_out",
        ),
    ] {
        let response = server
            .ipc(
                &cookie,
                "dispatch",
                json!({
                    "revision":0,
                    "action":{
                        "domain":"providers_models",
                        "type":action,
                        "payload":{"provider_id":"codex","account_ref":"acct-1"}
                    }
                }),
            )
            .await;
        assert_eq!(response["ok"], true, "{action}: {response}");
        let summary = &response["result"]["action_summary"];
        assert_eq!(
            summary["operation"], expected_operation,
            "{action}: {response}"
        );
        assert_eq!(summary["provider_id"], "codex", "{action}: {response}");
        assert_eq!(summary["auth_kind"], "openai_login", "{action}: {response}");
        assert_eq!(
            summary["auth_status"], expected_status,
            "{action}: {response}"
        );
        assert_eq!(summary["configured"], false, "{action}: {response}");
        assert_eq!(summary["account_ref"], "acct-1", "{action}: {response}");
    }

    let unavailable = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.auth_start",
                    "payload":{"provider_id":"missing"}
                }
            }),
        )
        .await;
    assert_eq!(unavailable["ok"], false, "{unavailable}");
    assert_eq!(unavailable["error"]["code"], "provider_auth_failed");
}

#[tokio::test]
async fn snapshot_exposes_the_original_core_v1_top_level_shape() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let response = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(response["ok"], true, "{response}");
    let snapshot = &response["result"]["snapshot"];
    assert_eq!(
        snapshot
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        [
            "protocol_version",
            "revision",
            "projected_revision",
            "core_instance_id",
            "service",
            "providers_models",
            "drafts",
            "disk",
            "webdav",
            "logs",
            "language",
            "action_summaries",
            "domains",
        ]
    );
    assert!(snapshot["language"].is_string(), "{snapshot}");
    assert_eq!(
        snapshot["providers_models"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        ["providers", "revision"]
    );
    assert_eq!(
        snapshot["webdav"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        ["enabled", "configured", "last_probe", "password"]
    );
    assert_eq!(
        snapshot["webdav"]["password"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        ["present"]
    );
    let domains = snapshot["domains"].as_object().unwrap();
    for domain in [
        "providers_models",
        "codex",
        "claude",
        "antigravity",
        "clients",
        "runtime",
        "webdav",
        "logs",
        "language",
        "relay_accounts",
    ] {
        assert!(domains.get(domain).is_some(), "missing domain {domain}");
    }
    assert!(snapshot["domains"]["runtime"]["values"].is_object());
    assert!(snapshot["domains"]["relay_accounts"]["accounts"].is_array());
    assert!(snapshot["domains"]["relay_accounts"]["stations"].is_array());
}

#[tokio::test]
async fn snapshot_never_returns_the_configured_gateway_master_key() {
    // Migrated from young-router/tests/test_core_general_api_key.py::
    // test_no_snapshot_carries_the_key.
    let config = "general_settings: {master_key: sk-snapshot-redaction-fixture}\nmodel_list: []\n";
    let server = Server::start(config);
    let cookie = server.login_cookie().await;

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    let rendered = snapshot.to_string();
    assert!(
        !rendered.contains("sk-snapshot-redaction-fixture"),
        "{rendered}"
    );
    assert!(!snapshot["result"]["snapshot"]["general_settings"].is_object());
    assert!(
        !snapshot["result"]["snapshot"]["domains"]["runtime"]["values"]
            .to_string()
            .contains("master_key")
    );
}
