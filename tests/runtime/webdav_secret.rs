use super::*;

#[tokio::test]
async fn webdav_password_is_session_bound_staged_and_applied() {
    let server = Server::start(
        "general_settings: {master_key: client}
model_list: []
",
    );
    let cookie = server.login_cookie().await;
    let other = server.login_cookie().await;
    let endpoint = format!("{}/ipc/host/secret", server.base);
    let capability = server
        .http
        .post(format!("{endpoint}/capability"))
        .header("cookie", &cookie)
        .json(&json!({"domain":"webdav","field":"password"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(capability["present"], false);
    let token = capability["secret_token"].as_str().unwrap();
    let rejected = server
        .http
        .post(format!("{endpoint}/stage"))
        .header("cookie", &other)
        .json(&json!({"secret_token":token,"value":"fixture secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
    let reply = server
        .http
        .post(format!("{endpoint}/stage"))
        .header("cookie", &cookie)
        .json(&json!({"secret_token":token,"value":"  fixture secret  "}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(reply["present"], true, "{reply}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["webdav"]["password_configured"],
        true
    );
    assert!(snapshot.to_string().find("fixture secret").is_none());
    let revision = snapshot["result"]["snapshot"]["revision"].clone();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"webdav","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let settings: Value = serde_json::from_str(
        &fs::read_to_string(server.dir.path().join("webdav-sync.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings["password"], "  fixture secret  ");
    let reused = server
        .http
        .post(format!("{endpoint}/stage"))
        .header("cookie", &cookie)
        .json(&json!({"secret_token":token,"value":"other"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reused.status(), reqwest::StatusCode::BAD_REQUEST);
}
