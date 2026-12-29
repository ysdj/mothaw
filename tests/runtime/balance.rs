use super::*;
use axum::{
    Json, Router,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::IntoResponse,
};
use std::sync::{
    Arc,
    atomic::{AtomicI64, AtomicUsize, Ordering::SeqCst},
};

#[tokio::test]
async fn station_balance_changes_select_the_correct_key_and_preserve_free_routes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let balance = Arc::new(AtomicI64::new(0));
    let balance_at_station = balance.clone();
    let refresh = Arc::new(tokio::sync::Barrier::new(2));
    let in_flight = refresh.clone();
    let router = Router::new().fallback(move |method: Method, uri: Uri, h: HeaderMap| {
        let balance = balance_at_station.clone();
        let in_flight = in_flight.clone();
        async move {
            if uri.path().starts_with("/slow/") {
                in_flight.wait().await;
                in_flight.wait().await;
                return StatusCode::BAD_GATEWAY.into_response();
            }
            if method == Method::POST && uri.path() == "/v1/chat/completions" {
                let key = h["authorization"].to_str().unwrap().to_owned();
                return Json(json!({"id":"fixture","choices":[{"message":{"role":"assistant","content":key},"finish_reason":"stop"}]})).into_response();
            }
            if uri.path() == "/v1/models" {return Json(json!({"data":[{"id":"test"}]})).into_response();}
            let v = match uri.path() {
                "/api/v1/keys" => json!([{"id":"one","name":"A","status":"active","group_id":7,"key":"fixture-a"},{"id":"free","name":"Free","status":"active","group_id":8,"key":"fixture-free"}]),
                "/api/v1/user/profile" => json!({"balance":balance.load(SeqCst)}),
                "/api/v1/groups/available" => json!([{"id":7,"name":"paid"},{"id":8,"name":"free"}]),
                "/api/v1/groups/rates" => json!({"7":1,"8":0}),
                p => panic!("unexpected upstream {p}"),
            };
            Json(json!({"code":0,"data":v})).into_response()
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = json!({"general_settings":{"master_key":"test-gateway"},"providers":{"p":{"api_base":format!("{origin}/v1"),"api_keys":[{"name":"A","value":"fixture-a"},{"name":"B","value":"fixture-b"},{"name":"Free","value":"fixture-free"}],"x-young-router-relay-keys":{"version":1,"slots":[{"id":"paid","api_key_name":"A","source":{"kind":"relay","account_id":"acct","resource_id":"sub2api-one"}},{"id":"free","api_key_name":"Free","source":{"kind":"relay","account_id":"acct","resource_id":"sub2api-free"}},{"id":"independent","api_key_name":"B","source":{"kind":"independent"}}]}}},"model_list":[
        {"model_name":"Switch","litellm_params":{"model":"openai/test","api_key":"fixture","api_base":format!("{origin}/slow/v1"),"order":0}},
        {"model_name":"Switch","litellm_params":{"model":"openai/test","order":1},"model_info":{"provider":"p","x-young-router-provider-key-id":"paid"}},
        {"model_name":"Switch","litellm_params":{"model":"openai/test","order":2},"model_info":{"provider":"p","x-young-router-provider-key-id":"independent"}},
        {"model_name":"Paid","litellm_params":{"model":"openai/test","order":1},"model_info":{"provider":"p","x-young-router-provider-key-id":"paid"}},
        {"model_name":"Paid","litellm_params":{"model":"openai/test","order":2},"model_info":{"provider":"p","x-young-router-provider-key-id":"independent"}},
        {"model_name":"FreeGroup","litellm_params":{"model":"openai/test"},"model_info":{"provider":"p","x-young-router-provider-key-id":"free"}},
        {"model_name":"FreeFollow","litellm_params":{"model":"openai/test"},"model_info":{"provider":"p","order":0,"x-young-router-order-mode":"relay_multiplier","x-young-router-provider-key-id":"paid"}}
    ]});
    let server = Server::start(&config.to_string());
    let cookie = server.login_cookie().await;
    let path = relay_fixture(server.dir.path());
    fs::write(&path,json!({"version":3,"stations":[{"id":"s","origin":origin,"type":"sub2api"}],"accounts":[{"id":"acct","station_id":"s","label":"Fixture","type":"sub2api","session":{"cookie":"fixture=session"},"login_status":"signed_in","balance":0,"balance_observed_at":chrono::Utc::now().to_rfc3339(),"resources":[{"id":"sub2api-one","group_id":"7"},{"id":"sub2api-free","group_id":"8"}],"groups":[{"id":"7","multiplier":1},{"id":"8","multiplier":0}]}]}).to_string()).unwrap();
    async fn invoke(s: &Server, model: &str) -> String {
        s.http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("test-gateway")
            .json(&json!({"model":model,"messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    assert_eq!(invoke(&server, "Paid").await, "Bearer fixture-b");
    assert_eq!(invoke(&server, "FreeGroup").await, "Bearer fixture-free");
    assert_eq!(invoke(&server, "FreeFollow").await, "Bearer fixture-a");
    let mut stale: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    stale["accounts"][0]["balance"] = json!(-0.05);
    stale["accounts"][0]["balance_observed_at"] = json!("");
    fs::write(&path, stale.to_string()).unwrap();
    assert_eq!(invoke(&server, "Paid").await, "Bearer fixture-a");
    let update = async {
        refresh.wait().await;
        stale["accounts"][0]["balance_observed_at"] = json!(chrono::Utc::now().to_rfc3339());
        fs::write(&path, stale.to_string()).unwrap();
        refresh.wait().await;
    };
    let (selected, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(invoke(&server, "Switch"), update)
    })
    .await
    .unwrap();
    assert_eq!(selected, "Bearer fixture-b");
    assert_eq!(invoke(&server, "Paid").await, "Bearer fixture-b");
    assert_eq!(invoke(&server, "FreeGroup").await, "Bearer fixture-free");
    for (revision, amount, expected) in [(0, 10, "Bearer fixture-a"), (1, 0, "Bearer fixture-b")] {
        balance.store(amount, SeqCst);
        let refreshed = server
            .http
            .post(format!("{}/ipc/host/relay/resources", server.base))
            .header("cookie", &cookie)
            .json(&json!({"account_id":"acct","revision":revision,"force":true}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(refreshed["revision"], revision + 1, "{refreshed}");
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(
            snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["balance"]
                .as_f64(),
            Some(amount as f64)
        );
        assert_eq!(invoke(&server, "Paid").await, expected);
        assert_eq!(invoke(&server, "FreeGroup").await, "Bearer fixture-free");
    }
    upstream.abort();
}

#[tokio::test]
async fn stale_negative_balance_is_refreshed_by_the_running_scheduler() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let reads = Arc::new(AtomicUsize::new(0));
    let calls = reads.clone();
    let router = Router::new().fallback(move |uri: Uri| {
        let calls = calls.clone();
        async move {
            assert_eq!(uri.path(), "/api/v1/user/profile");
            if calls.fetch_add(1, SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
            Json(json!({"code":0,"data":{"balance":8}}))
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    let old = (chrono::Utc::now() - chrono::Duration::minutes(6)).to_rfc3339();
    fs::write(relay_fixture(dir.path()),json!({"version":3,"stations":[{"id":"s","origin":origin,"type":"sub2api"}],"accounts":[{"id":"acct","station_id":"s","label":"Fixture","type":"sub2api","session":{"cookie":"fixture=session"},"login_status":"signed_in","balance":0,"balance_observed_at":old}]}).to_string()).unwrap();
    let server = Server::launch(dir);
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let data: Value = serde_json::from_str(
                &fs::read_to_string(relay_fixture(server.dir.path())).unwrap(),
            )
            .unwrap();
            if data["accounts"][0]["balance"].as_f64() == Some(8.) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("scheduler did not refresh stale balance");
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["balance"]
            .as_f64(),
        Some(8.)
    );
    assert_eq!(reads.load(SeqCst), 2);
    upstream.abort();
}

#[tokio::test]
async fn running_balance_scheduler_summarizes_partial_batches_and_dedupes_issues() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let reads = Arc::new(AtomicUsize::new(0));
    let calls = reads.clone();
    let router = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let calls = calls.clone();
        async move {
            assert_eq!(uri.path(), "/api/v1/user/profile");
            calls.fetch_add(1, SeqCst);
            if headers["cookie"] == "good=session" {
                Json(json!({"code":0,"data":{"balance":8}})).into_response()
            } else if headers["cookie"] == "unavailable=session" {
                Json(json!({"code":503,"data":{"balance":-99}})).into_response()
            } else {
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    let old = (chrono::Utc::now() - chrono::Duration::minutes(6)).to_rfc3339();
    fs::write(
        relay_fixture(dir.path()),
        json!({
            "version": 3,
            "stations": [
                {"id":"s","origin":origin,"type":"sub2api"},
                {"id":"offline","origin":"http://127.0.0.1:9","type":"sub2api"}
            ],
            "accounts": [
                {
                    "id":"good",
                    "station_id":"s",
                    "label":"Good",
                    "type":"sub2api",
                    "session":{"cookie":"good=session"},
                    "login_status":"signed_in",
                    "balance":0,
                    "balance_observed_at":old
                },
                {
                    "id":"bad-one",
                    "station_id":"s",
                    "label":"Bad One",
                    "type":"sub2api",
                    "session":{"cookie":"bad=session"},
                    "login_status":"signed_in",
                    "balance":0,
                    "balance_observed_at":old
                },
                {
                    "id":"bad-two",
                    "station_id":"s",
                    "label":"Bad Two",
                    "type":"sub2api",
                    "session":{"cookie":"bad=session"},
                    "login_status":"signed_in",
                    "balance":0,
                    "balance_observed_at":old
                },
                {
                    "id":"unavailable",
                    "station_id":"s",
                    "label":"Unavailable",
                    "type":"sub2api",
                    "session":{"cookie":"unavailable=session"},
                    "login_status":"signed_in",
                    "balance":0,
                    "balance_observed_at":old
                },
                {
                    "id":"no-session",
                    "station_id":"s",
                    "label":"No Session",
                    "type":"sub2api",
                    "session":{},
                    "login_status":"signed_in",
                    "balance":0,
                    "balance_observed_at":old
                },
                {
                    "id":"offline",
                    "station_id":"offline",
                    "label":"Offline",
                    "type":"sub2api",
                    "session":{"cookie":"offline=session"},
                    "login_status":"signed_in",
                    "balance":0,
                    "balance_observed_at":old
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let run = tokio::time::timeout(std::time::Duration::from_secs(12), async {
        loop {
            let reply = server
                .ipc(&cookie, "logs", json!({"tab":"scheduled-tasks"}))
                .await;
            if let Some(run) = reply["result"]["log"]["records"]
                .as_array()
                .and_then(|rows| {
                    rows.iter()
                        .find(|row| row["id"] == "relay-negative-balance")
                })
                .and_then(|row| row["history"].as_array())
                .and_then(|history| history.first())
                .cloned()
            {
                return run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("negative balance batch history");
    assert_eq!(run["outcome"], "partial");
    assert_eq!(run["succeeded"], 1);
    assert_eq!(run["failed"], 5);
    assert_eq!(run["skipped"], 0);
    assert!(run.get("detail").is_none());
    assert_eq!(
        run["issues"],
        json!([{
            "phase": "read_balance",
            "error_type": "RelayAccountsError",
            "message": "Relay request was rejected",
            "accounts": 2
        }, {
            "phase": "read_balance",
            "error_type": "RelayAccountsError",
            "message": "Relay account balance is unavailable",
            "accounts": 1
        }, {
            "phase": "read_balance",
            "message": "No saved relay session",
            "accounts": 1
        }, {
            "phase": "read_balance",
            "error_type": "RelayTransportError",
            "message": "Relay is unavailable",
            "accounts": 1
        }])
    );
    assert_eq!(reads.load(SeqCst), 4);
    let stored: Value =
        serde_json::from_slice(&fs::read(relay_fixture(server.dir.path())).unwrap()).unwrap();
    assert_eq!(stored["accounts"][0]["balance"].as_f64(), Some(8.));
    assert_eq!(stored["accounts"][1]["balance_observed_at"], "");
    assert_eq!(stored["accounts"][2]["balance_observed_at"], "");
    assert_eq!(stored["accounts"][3]["balance_observed_at"], "");
    assert_eq!(stored["accounts"][4]["balance_observed_at"], "");
    assert_eq!(stored["accounts"][5]["balance_observed_at"], "");
    upstream.abort();
}

#[tokio::test]
async fn managed_zero_credit_filters_only_priced_routes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded = seen.clone();
    let router =
        Router::new().fallback(move |method: Method, uri: Uri, body: axum::body::Bytes| {
            let recorded = recorded.clone();
            async move {
                if method == Method::POST && uri.path() == "/v1/chat/completions" {
                    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let model = body["model"]
                        .as_str()
                        .unwrap_or_default()
                        .strip_prefix("openai/")
                        .unwrap_or_else(|| body["model"].as_str().unwrap_or_default())
                        .to_owned();
                    recorded.lock().unwrap().push(model.clone());
                    return Json(json!({
                        "id":"fixture",
                        "choices":[{
                            "message":{"role":"assistant","content":model},
                            "finish_reason":"stop"
                        }]
                    }))
                    .into_response();
                }
                if uri.path() == "/v1/models" {
                    return Json(json!({"data":[{"id":"priced-model"}]})).into_response();
                }
                Json(json!({})).into_response()
            }
        });
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = json!({
        "general_settings": {"master_key": "test-gateway"},
        "providers": {
            "wb": {
                "api_base": format!("{origin}/v1"),
                "api_keys": [{"name":"WorkBuddy","value":"wb-key"}],
                "x-young-router-provider-auth": {
                    "kind": "workbuddy_login",
                    "credential_ref": "wb-account"
                },
                "x-young-router-relay-keys": {
                    "version": 1,
                    "slots": [{
                        "id": "slot",
                        "api_key_name": "WorkBuddy",
                        "source": {"kind": "independent"}
                    }]
                }
            }
        },
        "model_list": [
            {"model_name":"Priced","litellm_params":{"model":"openai/priced-model"},"model_info":{"provider":"wb","x-young-router-provider-key-id":"slot"}},
            {"model_name":"Free","litellm_params":{"model":"openai/free-model"},"model_info":{"provider":"wb","x-young-router-provider-key-id":"slot"}},
            {"model_name":"Unlisted","litellm_params":{"model":"openai/unlisted"},"model_info":{"provider":"wb","x-young-router-provider-key-id":"slot"}},
            {"model_name":"UnmanagedPrefix","litellm_params":{"model":"openrouter/free-model"},"model_info":{"provider":"wb","x-young-router-provider-key-id":"slot"}},
            {"model_name":"StringFollow","litellm_params":{"model":"openai/string-follow"},"model_info":{"provider":"wb","x-young-router-provider-key-id":"slot","order":" 0.0 ","x-young-router-order-mode":"relay_multiplier"}},
            {"model_name":"MissingOrder","litellm_params":{"model":"openai/missing-order"},"model_info":{"provider":"wb","x-young-router-provider-key-id":"slot","x-young-router-order-mode":"relay_multiplier"}},
            {"model_name":"Follow","litellm_params":{"model":"openai/follow-model"},"model_info":{"provider":"wb","x-young-router-provider-key-id":"slot","order":0,"x-young-router-order-mode":"relay_multiplier"}}
        ]
    });
    let server = Server::start(&config.to_string());
    let credits_path = relay_fixture(server.dir.path()).with_file_name("account-credits.json");
    let write_credits = |stamp: Option<String>, state: &str, credits: Value, rates: Value| {
        let stamp = stamp.unwrap_or_default();
        fs::write(
            &credits_path,
            json!({
                "version": 1,
                "accounts": {
                    "workbuddy": {
                        "auth_kind": "workbuddy_login",
                        "state": state,
                        "credits": credits,
                        "credits_observed_at": stamp,
                        "rates": rates,
                        "rates_observed_at": stamp
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
    };
    async fn invoke(server: &Server, model: &str) -> (u16, String) {
        let response = server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .bearer_auth("test-gateway")
            .json(&json!({"model":model,"messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap();
        let content = body["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        (status, content)
    }

    let fresh = chrono::Utc::now().to_rfc3339();
    write_credits(
        Some(fresh.clone()),
        "signed-in",
        json!({"total": 0.0}),
        json!({"priced-model": 0.69, "free-model": 0.0}),
    );
    assert_eq!(invoke(&server, "Priced").await.0, 503);
    assert_eq!(invoke(&server, "Unlisted").await.0, 503);
    assert_eq!(invoke(&server, "UnmanagedPrefix").await.0, 503);
    let (status, body) = invoke(&server, "Free").await;
    assert_eq!(status, 200);
    assert!(body.contains("free-model"), "{body}");
    let (status, body) = invoke(&server, "Follow").await;
    assert_eq!(status, 200);
    assert!(body.contains("follow-model"), "{body}");
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec!["free-model".to_owned(), "follow-model".to_owned()]
    );

    write_credits(
        Some(fresh.clone()),
        "signed-in",
        json!({"total": 0.0}),
        json!({" free-model ": 0.0, "priced-model": false}),
    );
    assert_eq!(invoke(&server, "Free").await.0, 200);
    assert_eq!(invoke(&server, "Priced").await.0, 503);
    assert_eq!(invoke(&server, "StringFollow").await.0, 200);
    assert_eq!(invoke(&server, "MissingOrder").await.0, 503);
    assert_eq!(&seen.lock().unwrap()[2..], &["free-model", "string-follow"]);

    // A positive balance, an unlimited or unstated credit, a signed-out
    // account, an expired observation and an unreadable document all leave
    // the priced route eligible.
    seen.lock().unwrap().clear();
    for (stamp, state, credits) in [
        (fresh.clone(), "signed-in", json!({"total": 150000.0})),
        (fresh.clone(), "signed-in", json!({"unlimited": true})),
        (fresh.clone(), "signed-in", json!({"unavailable": true})),
        (fresh.clone(), "signed-out", json!({"total": 0.0})),
        (
            (chrono::Utc::now() - chrono::Duration::minutes(6)).to_rfc3339(),
            "signed-in",
            json!({"total": 0.0}),
        ),
    ] {
        write_credits(Some(stamp), state, credits, json!({"priced-model": 0.69}));
        let (status, body) = invoke(&server, "Priced").await;
        assert_eq!(status, 200, "state={state} body={body}");
        assert!(body.contains("priced-model"), "{body}");
    }
    fs::write(&credits_path, "not-json").unwrap();
    let (status, body) = invoke(&server, "Priced").await;
    assert_eq!(status, 200);
    assert!(body.contains("priced-model"), "{body}");
    assert_eq!(seen.lock().unwrap().len(), 6);
    upstream.abort();
}
