use super::*;
use axum::{
    Json, Router,
    extract::Query,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Notify;

async fn serve_usage_fixture(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, task)
}

fn usage_account(id: &str, station_id: &str) -> Value {
    json!({
        "id":id,
        "station_id":station_id,
        "type":"newapi",
        "label":id,
        "user_id":"7",
        "session":{"cookie":"usage=session","access_token":"usage-token"}
    })
}

fn usage_reply(model: &'static str) -> Json<Value> {
    Json(json!({
        "success":true,
        "data":{"items":[{"created_at":1_750_000_000,"model_name":model,"status":"success"}],"total":1}
    }))
}

async fn select_usage_source(server: &Server, cookie: &str, source: &str) -> Value {
    server
        .ipc(
            cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.refresh_online_usage",
                    "payload":{"tab":"online-usage","source_id":source}
                }
            }),
        )
        .await
}

#[tokio::test]
async fn online_usage_reads_pages_filters_ranges_and_keeps_the_log_snapshot_shape() {
    let upstream = Router::new().fallback(move |uri: Uri, Query(query): Query<HashMap<String, String>>, headers: HeaderMap| async move {
        match uri.path() {
            "/api/log/self" => {
                assert_eq!(headers["cookie"], "usage=session");
                assert_eq!(headers["authorization"], "Bearer usage-token");
                assert_eq!(headers["new-api-user"], "7");
                let page: usize = query.get("p").and_then(|value| value.parse().ok()).unwrap_or(0);
                let page_size: usize = query
                    .get("page_size")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
                assert!(matches!(page, 1 | 2));
                assert!(page_size > 0);
                let rows = match page {
                    1 => json!([
                        {
                            "created_at": 1_750_000_000,
                            "model_name": "Alpha",
                            "status": "success",
                            "prompt_tokens": 10,
                            "completion_tokens": 5,
                            "quota": 1000
                        },
                        {
                            "created_at": 1_750_001_000,
                            "model_name": "Beta",
                            "status": "success",
                            "prompt_tokens": 20,
                            "completion_tokens": 10,
                            "quota": 2000
                        }
                    ]),
                    2 => json!([{
                        "created_at": 1_750_002_000,
                        "model_name": "Gamma",
                        "status": "success",
                        "prompt_tokens": 30,
                        "completion_tokens": 15,
                        "quota": 3000
                    }]),
                    _ => json!([]),
                };
                Json(json!({
                    "success": true,
                    "data": {"items": rows, "total": 3, "page_size": page_size.min(2)}
                }))
                .into_response()
            }
            "/api/status" => Json(json!({"data":{"quota_per_unit":1000}})).into_response(),
            _ => (StatusCode::NOT_FOUND, "missing").into_response(),
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(include_str!("../../config.example.yaml"));
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version":3,
            "stations":[{"id":"site","name":"Relay Alpha","type":"newapi","origin":format!("http://{address}")}],
            "accounts":[{
                "id":"account-one",
                "station_id":"site",
                "type":"newapi",
                "label":"tester",
                "username":"person@example.test",
                "user_id":"7",
                "session":{"cookie":"usage=session","access_token":"usage-token"}
            }]
        })
        .to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;

    let initial = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    assert_eq!(initial["ok"], true, "{initial}");
    let log = &initial["result"]["log"];
    assert_eq!(log["available"], false);
    assert_eq!(log["sources"].as_array().unwrap().len(), 1);
    assert_eq!(log["sources"][0]["label"], format!("{address} · person"));
    let source = log["sources"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(source.len(), 16);
    assert!(!initial.to_string().contains("usage=session"));
    assert!(!initial.to_string().contains("usage-token"));

    let refreshed = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"logs",
                    "type":"logs.refresh_online_usage",
                    "payload":{"tab":"online-usage","source_id":source}
                }
            }),
        )
        .await;
    assert_eq!(refreshed["ok"], true, "{refreshed}");
    let first = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    let log = &first["result"]["log"];
    assert_eq!(log["available"], true, "{first}");
    assert_eq!(log["source_id"], source);
    assert_eq!(log["records"].as_array().unwrap().len(), 2);
    assert_eq!(log["total"], 3);
    assert_eq!(log["page"], 1);
    assert_eq!(log["page_count"], 2);
    assert_eq!(log["page_rows"], 2);
    assert_eq!(log["remaining"], 1);
    assert_eq!(log["records"][0]["model"], "Alpha");
    assert_eq!(log["records"][1]["model"], "Beta");
    assert_eq!(log["records"][0]["cost"], "1");
    assert!(!first.to_string().contains("usage-token"));

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["logs"]["tabs"]["online-usage"]["available"],
        true
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["logs"]["online-usage"]["available"],
        true
    );

    let filtered = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.set_filter",
                    "payload":{"tab":"online-usage","filter":"beta"}
                }
            }),
        )
        .await;
    assert_eq!(filtered["ok"], true, "{filtered}");
    let narrowed = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    assert_eq!(
        narrowed["result"]["log"]["records"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(narrowed["result"]["log"]["records"][0]["model"], "Beta");
    assert_eq!(narrowed["result"]["log"]["total"], 1);
    assert_eq!(narrowed["result"]["log"]["page_count"], 1);

    let cleared_filter = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.set_filter",
                    "payload":{"tab":"online-usage","filter":""}
                }
            }),
        )
        .await;
    assert_eq!(cleared_filter["ok"], true);

    let ranged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.set_time_range",
                    "payload":{
                        "tab":"online-usage",
                        "since":1_750_000_000_000_i64,
                        "until":1_750_000_500_000_i64
                    }
                }
            }),
        )
        .await;
    assert_eq!(ranged["ok"], true, "{ranged}");
    let time_limited = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    let records = time_limited["result"]["log"]["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["model"], "Alpha");
    assert_eq!(time_limited["result"]["log"]["total"], 1);

    let reset_range = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.set_time_range",
                    "payload":{"tab":"online-usage"}
                }
            }),
        )
        .await;
    assert_eq!(reset_range["ok"], true, "{reset_range}");
    let second_page = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "action":{
                    "domain":"logs",
                    "type":"logs.goto_page",
                    "payload":{"tab":"online-usage","page":2}
                }
            }),
        )
        .await;
    assert_eq!(second_page["ok"], true, "{second_page}");
    let page_two = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    let log = &page_two["result"]["log"];
    assert_eq!(log["page"], 2);
    assert_eq!(log["records"].as_array().unwrap().len(), 1);
    assert_eq!(log["records"][0]["model"], "Gamma");
    assert_eq!(log["remaining"], 0);

    for (action, code) in [
        (
            json!({
                "domain":"logs",
                "type":"logs.set_time_range",
                "payload":{"tab":"online-usage","since":20,"until":10}
            }),
            "invalid_time_range",
        ),
        (
            json!({
                "domain":"logs",
                "type":"logs.goto_page",
                "payload":{"tab":"online-usage","page":0}
            }),
            "invalid_page",
        ),
        (
            json!({
                "domain":"logs",
                "type":"logs.set_page_rows",
                "payload":{"tab":"online-usage","rows_per_page":5}
            }),
            "invalid_page_size",
        ),
    ] {
        let reply = server
            .ipc(&cookie, "dispatch", json!({"action":action}))
            .await;
        assert_eq!(reply["error"]["code"], code, "{reply}");
    }
    task.abort();
}

#[tokio::test]
async fn online_usage_latest_source_wins_over_an_older_inflight_read() {
    let slow_started = Arc::new(Notify::new());
    let slow_release = Arc::new(Notify::new());
    let started = slow_started.clone();
    let release = slow_release.clone();
    let slow_router = Router::new()
        .route(
            "/api/log/self",
            axum::routing::get(move || {
                let started = started.clone();
                let release = release.clone();
                async move {
                    started.notify_one();
                    release.notified().await;
                    usage_reply("slow-model")
                }
            }),
        )
        .route(
            "/api/status",
            axum::routing::get(|| async { Json(json!({"data":{"quota_per_unit":1}})) }),
        );
    let fast_router = Router::new()
        .route(
            "/api/log/self",
            axum::routing::get(|| async { usage_reply("fast-model") }),
        )
        .route(
            "/api/status",
            axum::routing::get(|| async { Json(json!({"data":{"quota_per_unit":1}})) }),
        );
    let (slow_origin, slow_task) = serve_usage_fixture(slow_router).await;
    let (fast_origin, fast_task) = serve_usage_fixture(fast_router).await;
    let server = Server::start(include_str!("../../config.example.yaml"));
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version":3,
            "stations":[
                {"id":"slow-site","name":"slow","type":"newapi","origin":slow_origin},
                {"id":"fast-site","name":"fast","type":"newapi","origin":fast_origin}
            ],
            "accounts":[usage_account("slow-account","slow-site"),usage_account("fast-account","fast-site")]
        }).to_string(),
    ).unwrap();
    let cookie = server.login_cookie().await;
    let sources = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    let sources = sources["result"]["log"]["sources"].as_array().unwrap();
    let slow_label = format!(
        "{} · slow-account",
        slow_origin.trim_start_matches("http://")
    );
    let fast_label = format!(
        "{} · fast-account",
        fast_origin.trim_start_matches("http://")
    );
    let slow_id = sources
        .iter()
        .find(|row| row["label"] == slow_label)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let fast_id = sources
        .iter()
        .find(|row| row["label"] == fast_label)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let slow_read = select_usage_source(&server, &cookie, &slow_id);
    tokio::pin!(slow_read);
    tokio::select! {
        _ = slow_started.notified() => {},
        result = &mut slow_read => panic!("slow request completed before the fixture was released: {result}"),
    }
    let fast = select_usage_source(&server, &cookie, &fast_id).await;
    assert_eq!(fast["ok"], true, "{fast}");
    slow_release.notify_one();
    assert_eq!(slow_read.await["ok"], true);
    let log = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    assert_eq!(log["result"]["log"]["source_id"], fast_id);
    assert_eq!(log["result"]["log"]["records"][0]["model"], "fast-model");

    let stale_read = select_usage_source(&server, &cookie, &slow_id);
    tokio::pin!(stale_read);
    tokio::select! {
        _ = slow_started.notified() => {},
        result = &mut stale_read => panic!("second slow request completed before release: {result}"),
    }
    let cleared = select_usage_source(&server, &cookie, "").await;
    assert_eq!(cleared["ok"], true, "{cleared}");
    slow_release.notify_one();
    assert_eq!(stale_read.await["ok"], true);
    let log = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    assert_eq!(log["result"]["log"]["source_id"], "");
    assert_eq!(log["result"]["log"]["records"], json!([]));
    slow_task.abort();
    fast_task.abort();
}

#[tokio::test]
async fn online_usage_keeps_the_last_page_when_refresh_becomes_unavailable() {
    let available = Arc::new(AtomicBool::new(true));
    let route_available = available.clone();
    let router = Router::new()
        .route(
            "/api/log/self",
            axum::routing::get(move || {
                let available = route_available.clone();
                async move {
                    if available.load(Ordering::SeqCst) {
                        usage_reply("retained-model")
                    } else {
                        Json(json!({"success":false,"message":"offline"}))
                    }
                }
            }),
        )
        .route(
            "/api/status",
            axum::routing::get(|| async { Json(json!({"data":{"quota_per_unit":1}})) }),
        );
    let (origin, task) = serve_usage_fixture(router).await;
    let server = Server::start(include_str!("../../config.example.yaml"));
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version":3,
            "stations":[{"id":"retained-site","name":"retained","type":"newapi","origin":origin}],
            "accounts":[usage_account("retained-account","retained-site")]
        })
        .to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let source = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    let source_id = source["result"]["log"]["sources"][0]["id"]
        .as_str()
        .unwrap();
    assert_eq!(
        select_usage_source(&server, &cookie, source_id).await["ok"],
        true
    );
    let before = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    assert_eq!(
        before["result"]["log"]["records"][0]["model"],
        "retained-model"
    );
    available.store(false, Ordering::SeqCst);
    assert_eq!(
        select_usage_source(&server, &cookie, source_id).await["ok"],
        true
    );
    let after = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    assert_eq!(
        after["result"]["log"]["records"],
        before["result"]["log"]["records"]
    );
    assert_eq!(after["result"]["log"]["reason"], "unavailable");
    task.abort();
}

#[tokio::test]
async fn switching_to_an_unavailable_relay_drops_the_previous_page() {
    let available_router = Router::new()
        .route(
            "/api/log/self",
            axum::routing::get(|| async { usage_reply("first-relay-model") }),
        )
        .route(
            "/api/status",
            axum::routing::get(|| async { Json(json!({"data":{"quota_per_unit":1}})) }),
        );
    let unavailable_router = Router::new().fallback(|| async {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"success":false,"message":"relay is unavailable"})),
        )
    });
    let (available_origin, available_task) = serve_usage_fixture(available_router).await;
    let (unavailable_origin, unavailable_task) = serve_usage_fixture(unavailable_router).await;
    let server = Server::start(include_str!("../../config.example.yaml"));
    fs::write(
        relay_fixture(server.dir.path()),
        json!({
            "version":3,
            "stations":[
                {"id":"available-site","name":"first","type":"newapi","origin":available_origin},
                {"id":"unavailable-site","name":"second","type":"newapi","origin":unavailable_origin}
            ],
            "accounts":[
                usage_account("available-account","available-site"),
                usage_account("unavailable-account","unavailable-site")
            ]
        })
        .to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let sources = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await["result"]["log"]["sources"]
        .as_array()
        .unwrap()
        .clone();
    let source_for = |label: &str| {
        sources
            .iter()
            .find(|source| source["label"] == label)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let available_id = source_for(&format!(
        "{} · available-account",
        available_origin.trim_start_matches("http://")
    ));
    let unavailable_id = source_for(&format!(
        "{} · unavailable-account",
        unavailable_origin.trim_start_matches("http://")
    ));

    let available = select_usage_source(&server, &cookie, &available_id).await;
    assert_eq!(available["ok"], true, "{available}");
    let previous = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    assert_eq!(
        previous["result"]["log"]["records"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        previous["result"]["log"]["records"][0]["model"],
        "first-relay-model"
    );

    let switched = select_usage_source(&server, &cookie, &unavailable_id).await;
    assert_eq!(switched["ok"], true, "{switched}");
    let current = server
        .ipc(&cookie, "logs", json!({"tab":"online-usage"}))
        .await;
    let log = &current["result"]["log"];
    assert_eq!(log["source_id"], unavailable_id);
    assert_eq!(log["records"], json!([]));
    assert_eq!(log["line_count"], 0);
    assert_eq!(log["total"], 0);
    assert_eq!(log["reason"], "unavailable");
    available_task.abort();
    unavailable_task.abort();
}

#[tokio::test]
async fn online_usage_restores_an_expired_sub2api_session_and_retries_once() {
    let usage_calls = Arc::new(AtomicUsize::new(0));
    let profile_calls = Arc::new(AtomicUsize::new(0));
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let usage_counter = usage_calls.clone();
    let profile_counter = profile_calls.clone();
    let refresh_counter = refresh_calls.clone();
    let upstream = Router::new().fallback(
        move |method: axum::http::Method, uri: Uri, headers: HeaderMap, body: String| {
            let usage_counter = usage_counter.clone();
            let profile_counter = profile_counter.clone();
            let refresh_counter = refresh_counter.clone();
            async move {
                match (method.as_str(), uri.path()) {
                    ("GET", "/api/v1/usage") => {
                        usage_counter.fetch_add(1, Ordering::SeqCst);
                        if headers["authorization"] == "Bearer expired-token" {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({"success": false, "message": "session expired"})),
                            )
                                .into_response();
                        }
                        assert_eq!(headers["authorization"], "Bearer fresh-token");
                        Json(json!({
                            "code": 0,
                            "data": {
                                "items": [{
                                    "created_at": "2025-06-15T15:06:40Z",
                                    "model": "fresh-model",
                                    "status": "completed"
                                }],
                                "total": 1,
                                "page_size": 20
                            }
                        }))
                        .into_response()
                    }
                    ("GET", "/api/v1/auth/me") => {
                        profile_counter.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"success": false, "message": "session expired"})),
                        )
                            .into_response()
                    }
                    ("POST", "/api/v1/auth/refresh") => {
                        refresh_counter.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(headers["x-user-ui-request"], "1");
                        let request: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(request["refresh_token"], "refresh-old");
                        Json(json!({
                            "code": 0,
                            "data": {
                                "access_token": "fresh-token",
                                "refresh_token": "refresh-new",
                                "expires_in": 3600
                            }
                        }))
                        .into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        },
    );
    let (origin, task) = serve_usage_fixture(upstream).await;
    let server = Server::start(include_str!("../../config.example.yaml"));
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version": 3,
            "stations": [{"id": "sub-site", "name": "Sub", "type": "sub2api", "origin": origin}],
            "accounts": [{
                "id": "sub-account",
                "station_id": "sub-site",
                "type": "sub2api",
                "label": "sub",
                "username": "sub-user",
                "login_status": "expired",
                "remember_session": true,
                "session": {
                    "cookie": "dash=session",
                    "access_token": "expired-token",
                    "refresh_token": "refresh-old"
                }
            }]
        })
        .to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let source = server
        .ipc(&cookie, "logs", json!({"tab": "online-usage"}))
        .await["result"]["log"]["sources"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let refreshed = select_usage_source(&server, &cookie, &source).await;
    assert_eq!(refreshed["ok"], true, "{refreshed}");
    let log = server
        .ipc(&cookie, "logs", json!({"tab": "online-usage"}))
        .await;
    assert_eq!(log["result"]["log"]["reason"], "");
    assert_eq!(log["result"]["log"]["records"][0]["model"], "fresh-model");
    assert_eq!(usage_calls.load(Ordering::SeqCst), 2);
    assert_eq!(profile_calls.load(Ordering::SeqCst), 1);
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved["accounts"][0]["login_status"], "signed_in");
    assert_eq!(
        saved["accounts"][0]["session"]["access_token"],
        "fresh-token"
    );
    assert_eq!(
        saved["accounts"][0]["session"]["refresh_token"],
        "refresh-new"
    );
    assert_eq!(saved["accounts"][0]["auto_login_unconfirmed"], false);
    task.abort();
}

#[tokio::test]
async fn online_usage_saved_password_callback_recovers_and_retries_once() {
    let usage_calls = Arc::new(AtomicUsize::new(0));
    let login_calls = Arc::new(AtomicUsize::new(0));
    let usage_counter = usage_calls.clone();
    let login_counter = login_calls.clone();
    let upstream = Router::new().fallback(
        move |method: axum::http::Method, uri: Uri, headers: HeaderMap, body: String| {
            let usage_counter = usage_counter.clone();
            let login_counter = login_counter.clone();
            async move {
                match (method.as_str(), uri.path()) {
                    ("GET", "/api/log/self") => {
                        usage_counter.fetch_add(1, Ordering::SeqCst);
                        if headers["authorization"] == "Bearer expired-token" {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({"success": false, "message": "登录已过期"})),
                            )
                                .into_response();
                        }
                        assert_eq!(headers["authorization"], "Bearer password-token");
                        Json(json!({
                            "success": true,
                            "data": {
                                "items": [{"created_at": 1_750_000_000, "model_name": "password-model", "status": "success"}],
                                "total": 1
                            }
                        }))
                        .into_response()
                    }
                    ("GET", "/api/user/self") => (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"success": false, "message": "登录已过期"})),
                    )
                        .into_response(),
                    ("POST", "/api/user/login") => {
                        login_counter.fetch_add(1, Ordering::SeqCst);
                        let request: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(request["username"], "saved-user");
                        assert_eq!(request["password"], "saved-password");
                        (
                            StatusCode::OK,
                            [(
                                axum::http::header::SET_COOKIE,
                                "session=password-session; Path=/; HttpOnly",
                            )],
                            Json(json!({
                                "success": true,
                                "access_token": "password-token",
                                "refresh_token": "password-refresh",
                                "user": {"id": "7", "username": "saved-user"}
                            })),
                        )
                            .into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        },
    );
    let (origin, task) = serve_usage_fixture(upstream).await;
    let server = Server::start(include_str!("../../config.example.yaml"));
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version": 3,
            "stations": [{"id": "new-site", "name": "New", "type": "newapi", "origin": origin}],
            "accounts": [{
                "id": "new-account",
                "station_id": "new-site",
                "type": "newapi",
                "label": "new",
                "username": "saved-user",
                "password": "saved-password",
                "remember_password": true,
                "remember_session": true,
                "user_id": "7",
                "login_status": "expired",
                "session": {"cookie": "session=old", "access_token": "expired-token"}
            }]
        })
        .to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let source = server
        .ipc(&cookie, "logs", json!({"tab": "online-usage"}))
        .await["result"]["log"]["sources"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let refreshed = select_usage_source(&server, &cookie, &source).await;
    assert_eq!(refreshed["ok"], true, "{refreshed}");
    let log = server
        .ipc(&cookie, "logs", json!({"tab": "online-usage"}))
        .await;
    assert_eq!(log["result"]["log"]["reason"], "");
    assert_eq!(
        log["result"]["log"]["records"][0]["model"],
        "password-model"
    );
    assert_eq!(usage_calls.load(Ordering::SeqCst), 2);
    assert_eq!(login_calls.load(Ordering::SeqCst), 1);
    let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved["accounts"][0]["login_status"], "signed_in");
    assert_eq!(
        saved["accounts"][0]["session"]["access_token"],
        "password-token"
    );
    assert_eq!(saved["accounts"][0]["auto_login_unconfirmed"], true);
    task.abort();
}
