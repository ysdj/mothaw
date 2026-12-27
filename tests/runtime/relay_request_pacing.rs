use super::*;
use axum::{
    Json, Router,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
};

#[tokio::test]
async fn relay_rate_limit_blocks_queued_requests_and_survives_restart() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let upstream = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(move |uri: Uri| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, SeqCst);
                    assert_eq!(uri.path(), "/api/v1/keys");
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "30")],
                        Json(json!({"success":false,"message":"rate limit exceeded"})),
                    )
                        .into_response() as Response
                }
            }),
        )
        .await
        .unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let account = |id: &str| {
        json!({
            "id":id,
            "station_id":"s",
            "label":"Fixture",
            "type":"sub2api",
            "session":{"cookie":"fixture=session"},
            "login_status":"signed_in",
            "resources":[]
        })
    };
    fs::write(
        relay_fixture(dir.path()),
        json!({
            "version":3,
            "stations":[{"id":"s","origin":origin,"type":"sub2api"}],
            "accounts":[account("a"),account("b")]
        })
        .to_string(),
    )
    .unwrap();

    let mut server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let request = |id: &'static str| {
        server
            .http
            .post(format!("{}/ipc/host/relay/resources", server.base))
            .header("cookie", &cookie)
            .json(&json!({"account_id":id,"revision":0}))
            .send()
    };
    let (left, right) = tokio::join!(request("a"), request("b"));
    let left = left.unwrap();
    let right = right.unwrap();
    assert_eq!(left.status(), 400);
    assert_eq!(right.status(), 400);
    assert_eq!(
        left.json::<Value>().await.unwrap()["error"]["code"],
        "relay_rate_limited"
    );
    assert_eq!(
        right.json::<Value>().await.unwrap()["error"]["code"],
        "relay_rate_limited"
    );
    assert_eq!(calls.load(SeqCst), 1, "queued request must stay blocked");

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    for account in snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"]
        .as_array()
        .unwrap()
    {
        assert!(
            account["request_retry_after_seconds"].as_u64().unwrap() >= 29,
            "{account}"
        );
    }
    let journal: Value = serde_json::from_slice(
        &fs::read(server.dir.path().join("relay-apply-operations.json")).unwrap(),
    )
    .unwrap();
    assert!(
        journal["request_cooldowns"][origin.as_str()]
            .as_f64()
            .unwrap()
            > chrono::Utc::now().timestamp() as f64
    );

    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]
            ["request_retry_after_seconds"]
            .as_u64()
            .unwrap()
            >= 28
    );
    let retry = server
        .http
        .post(format!("{}/ipc/host/relay/resources", server.base))
        .header("cookie", &cookie)
        .json(&json!({"account_id":"a","revision":0}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(retry["error"]["code"], "relay_rate_limited");
    assert_eq!(calls.load(SeqCst), 1, "restart must restore the cooldown");
    let detected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":snapshot["result"]["snapshot"]["revision"],
                "action":{
                    "domain":"relay_accounts",
                    "type":"account.detect_type",
                    "payload":{"origin":origin}
                }
            }),
        )
        .await;
    assert_eq!(
        detected["error"]["code"], "relay_rate_limited",
        "{detected}"
    );
    assert_eq!(
        calls.load(SeqCst),
        1,
        "probe must not open a socket during the cooldown"
    );
    upstream.abort();
}

#[tokio::test]
async fn relay_password_login_uses_and_persists_the_origin_cooldown() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let upstream = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(move |method: Method, uri: Uri| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, SeqCst);
                    assert_eq!(method, Method::POST);
                    assert_eq!(uri.path(), "/api/v1/auth/login");
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "30")],
                        Json(json!({"success":false,"message":"rate limit exceeded"})),
                    )
                        .into_response() as Response
                }
            }),
        )
        .await
        .unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    fs::write(
        relay_fixture(dir.path()),
        json!({
            "version":3,
            "stations":[{"id":"s","origin":origin,"type":"sub2api"}],
            "accounts":[{
                "id":"account",
                "station_id":"s",
                "type":"sub2api",
                "label":"Fixture",
                "username":"fixture@example.test",
                "login_status":"signed_out",
                "session":{},
                "resources":[],
                "groups":[]
            }]
        })
        .to_string(),
    )
    .unwrap();

    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let login = || {
        server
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
                "remember_password":false
            }))
            .send()
    };
    for _ in 0..2 {
        let response = login().await.unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "relay_rate_limited"
        );
    }
    assert_eq!(
        calls.load(SeqCst),
        1,
        "password login must use the shared origin cooldown"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]
            ["request_retry_after_seconds"]
            .as_u64()
            .unwrap()
            >= 29
    );
    let journal: Value = serde_json::from_slice(
        &fs::read(server.dir.path().join("relay-apply-operations.json")).unwrap(),
    )
    .unwrap();
    assert!(
        journal["request_cooldowns"][origin.as_str()]
            .as_f64()
            .unwrap()
            > chrono::Utc::now().timestamp() as f64
    );
    upstream.abort();
}
