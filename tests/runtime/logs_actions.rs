use super::*;

#[tokio::test]
async fn log_toolbar_actions_round_trip_through_the_runtime() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    fs::write(
        server.dir.path().join("server.log"),
        "[2026-08-01T04:10:11Z] INFO: service running normally\n",
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["logs"]["service"]["tab"],
        "service"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["logs"]["tabs"]["service"]["tab"],
        "service"
    );

    let filtered = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.set_filter",
                    "payload":{"tab":"service","filter":"running"}
                }
            }),
        )
        .await;
    assert_eq!(filtered["ok"], true, "{filtered}");
    let view = server.ipc(&cookie, "logs", json!({"tab":"service"})).await;
    assert_eq!(view["result"]["log"]["filter"], "running");
    assert!(
        view["result"]["log"]["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record.as_str().is_some_and(|line| line.contains("running")))
    );

    let recovery = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.clear_recovery_and_cooldowns",
                    "payload":{"tab":"recovery"}
                }
            }),
        )
        .await;
    assert_eq!(recovery["ok"], true, "{recovery}");
    let usage = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.refresh_online_usage",
                    "payload":{"tab":"online-usage"}
                }
            }),
        )
        .await;
    assert_eq!(usage["ok"], true, "{usage}");
    let usage_view = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    assert_eq!(usage_view["result"]["log"]["tab"], "online-usage");
    assert!(usage_view["result"]["log"]["sources"].is_array());

    let older = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.load_older",
                    "payload":{"tab":"requests"}
                }
            }),
        )
        .await;
    assert_eq!(older["ok"], true, "{older}");
}
