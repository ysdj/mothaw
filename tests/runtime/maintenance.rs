use super::*;
use axum::{
    Json, Router,
    http::{Method, StatusCode, Uri},
    response::IntoResponse,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

#[tokio::test]
async fn runtime_system_proxy_switch_controls_upstream_after_restart() {
    async fn endpoint(marker: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new().fallback(move || async move {
            Json(json!({"id":"test","object":"chat.completion","model":"Demo","choices":[{"index":0,"message":{"role":"assistant","content":marker},"finish_reason":"stop"}]}))
        });
        (
            format!("http://{addr}"),
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
        )
    }
    let (direct, upstream) = endpoint("direct").await;
    let (proxy, forwarder) = endpoint("proxy").await;
    let env = [
        ("http_proxy".into(), proxy.clone()),
        ("HTTP_PROXY".into(), proxy),
        ("no_proxy".into(), String::new()),
        ("NO_PROXY".into(), String::new()),
    ];
    let mut server = Server::start_with_env(
        &format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_key: fixture, api_base: {direct}/v1}}\n   model_info: {{id: a1234567, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
        ),
        &env,
    );
    server
        .apply_runtime_setting("YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING", "0")
        .await;
    async fn route(server: &Server) -> Value {
        let result = server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Demo","messages":[{"role":"user","content":"test"}]}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        result["choices"][0]["message"]["content"].clone()
    }
    assert_eq!(route(&server).await, "direct");
    server
        .apply_runtime_setting("LITELLM_USE_SYSTEM_PROXIES", "1")
        .await;
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    let server = Server::launch_with(dir, "300", &env);
    assert_eq!(route(&server).await, "proxy");
    upstream.abort();
    forwarder.abort();
}

async fn stage_runtime_secret(
    server: &Server,
    cookie: &str,
    target: &str,
    value: &str,
) -> reqwest::Response {
    let endpoint = format!("{}/ipc/host/secret", server.base);
    let capability = server
        .http
        .post(format!("{endpoint}/capability"))
        .header("cookie", cookie)
        .json(&json!({
            "domain": "runtime",
            "field": "setting",
            "target": target,
            "purpose": "settings"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(capability.status(), reqwest::StatusCode::OK);
    let capability = capability.json::<Value>().await.unwrap();
    server
        .http
        .post(format!("{endpoint}/stage"))
        .header("cookie", cookie)
        .json(&json!({
            "secret_token": capability["secret_token"],
            "value": value
        }))
        .send()
        .await
        .unwrap()
}

async fn wait_for_report(s: &Server, cookie: &str, status: &str) -> Value {
    // A station request is paced to one per 0.5–1 s, so a grouping pass can
    // make several serialized reads before it records its outcome.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let reply = s
                .ipc(cookie, "logs", json!({"tab":"scheduled-tasks"}))
                .await;
            let found = reply["result"]["log"]["records"]
                .as_array()
                .and_then(|records| records.iter().find(|e| e["id"] == "relay-groups"))
                .and_then(|row| row["history"].as_array())
                .and_then(|history| {
                    history.iter().find(|run| {
                        run["outcome"]
                            == match status {
                                "completed" => "succeeded",
                                v => v,
                            }
                    })
                })
                .cloned();
            if let Some(run) = found {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    })
    .await
    .expect("relay group report")
}

#[tokio::test]
async fn scheduled_task_log_has_live_records_and_revision_polling() {
    let s = Server::start(include_str!("../../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let reply = s
        .ipc(&cookie, "logs", json!({"tab":"scheduled-tasks"}))
        .await;
    let log = &reply["result"]["log"];
    assert_eq!(log["available"], true);
    assert_eq!(log["line_count"], 8);
    assert_eq!(log["records"][4]["id"], "webdav-sync");
    assert_eq!(log["records"][6]["id"], "image-context-cleanup");
    // Startup tasks can publish a new plan between any two IPC requests.
    // Poll the revision we actually saw, including while cleanup finishes.
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut revision = reply["result"]["revision"].as_u64().unwrap();
        let mut cleanup = log["records"][6].clone();
        loop {
            let current = s
                .ipc(
                    &cookie,
                    "logs",
                    json!({"tab":"scheduled-tasks", "revision":revision}),
                )
                .await;
            let result = &current["result"];
            let next = result["revision"].as_u64().unwrap();
            if next == revision {
                assert_eq!(result["changed"], false, "{result}");
                assert_eq!(result.get("log"), Some(&Value::Null));
                // The next run is planned only after the history write finishes.
                if cleanup["state"] == "waiting" {
                    assert_eq!(cleanup["history"][0]["outcome"], "succeeded", "{cleanup}");
                    break;
                }
            } else {
                assert!(next > revision, "{result}");
                assert_eq!(result["changed"], true, "{result}");
                cleanup = result["log"]["records"][6].clone();
                assert_eq!(cleanup["id"], "image-context-cleanup", "{result}");
                revision = next;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stable scheduled-task revision after image context cleanup");
    assert!(s.dir.path().join("scheduled-task-history.json").is_file());
}

async fn grouping_scenario(draft: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let writes = Arc::new(AtomicUsize::new(0));
    let calls = writes.clone();
    let reads = Arc::new(AtomicUsize::new(0));
    let checks = reads.clone();
    let router=Router::new().fallback(move|method:Method,uri:Uri,body:String|{
 let calls=calls.clone();let checks=checks.clone();
 async move{
 let result=match (method,uri.path()){
 (Method::GET,"/api/v1/groups/available")=>{checks.fetch_add(1,SeqCst);json!([{"id":7,"name":"Created"}])},
 (Method::GET,"/api/v1/groups/rates")=>json!({}),
 (Method::GET,"/api/v1/user/profile")=>json!({"balance":10}),
 (Method::POST,"/api/v1/keys")=>{assert_eq!(serde_json::from_str::<Value>(&body).unwrap(),json!({"name":"Created","group_id":7}));calls.fetch_add(1,SeqCst);return StatusCode::SERVICE_UNAVAILABLE.into_response()},
 (Method::GET,"/api/v1/keys")=>if calls.load(SeqCst)==0{json!([])}else{json!([{"id":21,"name":"Created","group_id":7,"status":"active","key":"local-fixture-secret"}])},
 (Method::GET,"/v1/models")=>json!([{"id":"group-model"}]),
 _=>panic!("unexpected request {uri}")
 };
 Json(json!({"code":0,"data":result})).into_response()
 }});
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut s = Server::start(include_str!("../../config.example.yaml"));
    let c = s.login_cookie().await;
    let path = relay_fixture(s.dir.path());
    let journal = s.dir.path().join("relay-apply-operations.json");
    let doc = json!({"version":3,"stations":[{"id":"s","origin":origin,"type":"sub2api"}],"accounts":[{"id":"a","label":"Original","station_id":"s","type":"sub2api","auto_grouping":true,"session":{"cookie":"local=session"},"login_status":"signed_in","resources":[]}]});
    fs::write(&path, doc.to_string()).unwrap();
    for rev in 0..2 {
        let reply = s
            .http
            .post(format!("{}/ipc/host/relay/resources", s.base))
            .header("cookie", &c)
            .json(&json!({"account_id":"a","revision":rev}))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 200);
    }
    assert_eq!(writes.load(SeqCst), 0);
    if draft {
        let before = fs::read(&path).unwrap();
        let edit=s.ipc(&c,"dispatch",json!({"revision":2,"action":{"domain":"relay_accounts","type":"account.update","payload":{"id":"a","label":"Edited"}}})).await;
        assert_eq!(edit["ok"], true, "{edit}");
        let run = wait_for_report(&s, &c, "skipped").await;
        assert_eq!(run["succeeded"], 0);
        assert_eq!(run["failed"], 0);
        assert_eq!(run["skipped"], 1);
        assert!(run.get("detail").is_none());
        assert!(run.get("issues").is_none());
        let snap = s.ipc(&c, "snapshot", json!({})).await;
        assert_eq!(
            snap["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["label"],
            "Edited"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(writes.load(SeqCst), 0);
        assert_eq!(reads.load(SeqCst), 2);
        assert!(!journal.exists());
    } else {
        let run = wait_for_report(&s, &c, "failed").await;
        assert_eq!(run["succeeded"], 0);
        assert_eq!(run["failed"], 1);
        assert_eq!(run["skipped"], 0);
        assert!(run.get("detail").is_none());
        assert_eq!(run["issues"][0]["phase"], "apply_groups", "{run}");
        assert_eq!(run["issues"][0]["accounts"], 1);
        assert_eq!(writes.load(SeqCst), 1);
        assert_eq!(reads.load(SeqCst), 3);
        let log = fs::read_to_string(&journal).unwrap();
        assert!(!log.contains("local=session"));
        assert_eq!(
            serde_json::from_str::<Value>(&log).unwrap()["operations"][0]["scheduled"],
            true
        );
        s.child.kill().unwrap();
        s.child.wait().unwrap();
        let dir = std::mem::replace(&mut s.dir, tempfile::tempdir().unwrap());
        drop(s);
        let s = Server::launch(dir);
        let c = s.login_cookie().await;
        let run = wait_for_report(&s, &c, "completed").await;
        assert_eq!(run["succeeded"], 1);
        assert_eq!(run["failed"], 0);
        assert_eq!(run["skipped"], 0);
        assert!(run.get("detail").is_none());
        assert!(run.get("issues").is_none());
        assert_eq!(writes.load(SeqCst), 1);
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("local-fixture-secret"));
        let disk = serde_json::from_str::<Value>(&raw).unwrap();
        assert_eq!(
            disk["accounts"][0]["resources"][0]["models"],
            json!(["group-model"])
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(journal).unwrap()).unwrap()["operations"],
            json!([])
        );
    }
    task.abort();
}
#[tokio::test]
async fn scheduled_grouping_defers_for_unapplied_edits() {
    grouping_scenario(true).await;
}
#[tokio::test]
async fn scheduled_grouping_coalesces_refreshes_and_recovers_after_restart() {
    grouping_scenario(false).await;
}

#[tokio::test]
async fn automatic_grouping_commits_in_eight_create_batches() {
    use std::sync::{Mutex, atomic::AtomicUsize};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let keys = Arc::new(Mutex::new(Vec::<Value>::new()));
    let writes = Arc::new(AtomicUsize::new(0));
    let station_keys = keys.clone();
    let station_writes = writes.clone();
    let router = Router::new().fallback(move |method: Method, uri: Uri, body: String| {
        let keys = station_keys.clone();
        let writes = station_writes.clone();
        async move {
            match (method.clone(), uri.path()) {
                (Method::POST, "/api/v1/keys") => {
                    writes.fetch_add(1, SeqCst);
                    let payload: Value = serde_json::from_str(&body).unwrap();
                    let mut rows = keys.lock().unwrap();
                    let id = 100 + rows.len();
                    rows.push(json!({
                        "id":id,
                        "name":payload["name"],
                        "group_id":payload["group_id"],
                        "status":"active",
                        "key":format!("local-key-{id}"),
                    }));
                    Json(json!({"id":id})).into_response()
                }
                (Method::GET, "/api/v1/keys") => {
                    let rows = keys.lock().unwrap().clone();
                    Json(json!({"code":0,"data":{"items":rows,"total":rows.len()}})).into_response()
                }
                (Method::GET, "/v1/models") => {
                    Json(json!({"data":[{"id":"group-model"}]})).into_response()
                }
                _ => panic!("unexpected request {method} {uri}"),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(include_str!("../../config.example.yaml"));
    let c = s.login_cookie().await;
    let path = relay_fixture(s.dir.path());
    let groups: Vec<Value> = (1..=9)
        .map(|id| json!({"id":id.to_string(),"name":format!("Group {id}")}))
        .collect();
    fs::write(
        &path,
        json!({
            "version":3,
            "stations":[{"id":"s","origin":origin,"type":"sub2api"}],
            "accounts":[{
                "id":"a","label":"Original","station_id":"s","type":"sub2api",
                "auto_grouping":false,"session":{"cookie":"local=session"},
                "login_status":"signed_in","groups":groups,"resources":[]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let staged = s
        .ipc(
            &c,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"relay_accounts","type":"api_key.set_auto_grouping",
                    "payload":{"account_id":"a","enabled":true}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let first = s
        .ipc(&c, "apply", json!({"revision":1,"domain":"relay_accounts"}))
        .await;
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(first["result"]["status"], "partial", "{first}");
    assert_eq!(first["result"]["applied"], false, "{first}");
    assert_eq!(first["result"]["completed_operations"], 8, "{first}");
    assert_eq!(first["result"]["pending_operations"], 1, "{first}");
    assert_eq!(writes.load(SeqCst), 8);
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        saved["accounts"][0]["resources"].as_array().unwrap().len(),
        8
    );
    let journal: Value = serde_json::from_slice(
        &fs::read(s.dir.path().join("relay-apply-operations.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(journal["operations"].as_array().unwrap().len(), 1);

    // A committed partial batch clears the old auto-grouping baseline.  Turning
    // the switch off before the remaining create runs must not restore the
    // pre-batch empty account and hide the eight keys already created.
    let disabled = s
        .ipc(
            &c,
            "dispatch",
            json!({
                "revision":2,
                "action":{
                    "domain":"relay_accounts",
                    "type":"api_key.set_auto_grouping",
                    "payload":{"account_id":"a","enabled":false}
                }
            }),
        )
        .await;
    assert_eq!(disabled["ok"], true, "{disabled}");
    let snapshot = s.ipc(&c, "snapshot", json!({})).await;
    let account = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
    assert_eq!(account["auto_grouping"], false, "{snapshot}");
    assert_eq!(
        account["resources"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|resource| resource["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("sub2api-")))
            .count(),
        8,
        "{snapshot}"
    );
    assert_eq!(account["pending_operation_count"], 1, "{snapshot}");

    let second = s
        .ipc(&c, "apply", json!({"revision":3,"domain":"relay_accounts"}))
        .await;
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(second["result"]["status"], "applied", "{second}");
    assert_eq!(second["result"]["completed_operations"], 1, "{second}");
    assert_eq!(second["result"]["pending_operations"], 0, "{second}");
    assert_eq!(writes.load(SeqCst), 9);
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        saved["accounts"][0]["resources"].as_array().unwrap().len(),
        9
    );
    task.abort();
}

#[tokio::test]
async fn runtime_cache_protection_only_changes_after_apply_and_survives_restart() {
    use std::sync::{Arc, Mutex};
    const KEY: &str = "YOUNG_ROUTER_CACHE_AWARE_ROUTING";
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().fallback(move |uri: axum::http::Uri| {
        let seen = seen.clone();
        async move {
            let route = uri.path().split('/').nth(1).unwrap().to_owned();
            seen.lock().unwrap().push(route.clone());
            if route == "a" {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            let frames = [
                json!({"type":"message_start","message":{"id":route,"type":"message","role":"assistant","content":[]}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":route}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                json!({"type":"message_stop"}),
            ];
            let text = frames.iter().map(|frame| {
                format!("event: {}\ndata: {frame}\n\n", frame["type"].as_str().unwrap())
            }).collect::<String>();
            ([("content-type", "text/event-stream")], text).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let routes = [("a", "a1b2c3d4"), ("b", "b1b2c3d4")]
        .into_iter().enumerate().map(|(order, (route, id))| json!({
            "model_name":"CacheToggle",
            "litellm_params":{"model":"anthropic/claude-opus-5-6","api_key":route,
                "api_base":format!("http://{addr}/{route}"),"order":order},
            "model_info":{"id":id,"upstream_url_surface":"anthropic","upstream_protocol_mode":"fixed"}
        })).collect::<Vec<_>>();
    fs::write(
        dir.path().join("router.yaml"),
        json!({
            "general_settings":{"master_key":"client"},"model_list":routes
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        concat!(
            "YOUNG_ROUTER_STREAM_HEDGE_ENABLED=1\n",
            "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS=0.1\n",
            "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=4\n",
            "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=6\n",
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=0\n",
            "YOUNG_ROUTER_HEAD_HEDGE_ABANDONED_FAILURES=0\n",
            "YOUNG_ROUTER_RECOVERY_MAX_SECONDS=0\n",
        ),
    )
    .unwrap();
    let server = Server::launch(dir);
    async fn ask(server: &Server, calls: &Arc<Mutex<Vec<String>>>, protected: bool) {
        calls.lock().unwrap().clear();
        let response = server
            .http
            .post(format!("{}/v1/messages", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"CacheToggle","stream":true,"max_tokens":16,
                "messages":[{"role":"user","content":[{"type":"text","text":"synthetic",
                    "cache_control":{"type":"ephemeral"}}]}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let text = response.text().await.unwrap();
        assert_eq!(text.matches("event: message_stop").count(), 1, "{text}");
        let winner = if protected { "a" } else { "b" };
        assert!(text.contains(&format!("\"text\":\"{winner}\"")), "{text}");
        let expected = if protected { vec!["a"] } else { vec!["a", "b"] };
        assert_eq!(*calls.lock().unwrap(), expected);
    }
    async fn stage(server: &Server, cookie: &str, value: &str) -> u64 {
        let snapshot = server.ipc(cookie, "snapshot", json!({})).await;
        let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
        let staged = server.ipc(cookie, "dispatch", json!({"revision":revision,
            "action":{"domain":"runtime","type":"set_setting","payload":{"key":KEY,"value":value}}})).await;
        assert_eq!(staged["ok"], true, "{staged}");
        staged["result"]["revision"].as_u64().unwrap()
    }
    async fn apply(server: &Server, cookie: &str, revision: u64) {
        let applied = server
            .ipc(
                cookie,
                "apply",
                json!({"domain":"runtime","revision":revision}),
            )
            .await;
        assert_eq!(applied["ok"], true, "{applied}");
        assert_eq!(applied["result"]["applied"], true, "{applied}");
        let snapshot = server.ipc(cookie, "snapshot", json!({})).await;
        assert_eq!(
            snapshot["result"]["snapshot"]["drafts"]["runtime"]["dirty"],
            false
        );
    }
    fn restart(mut server: Server) -> Server {
        server.child.kill().unwrap();
        server.child.wait().unwrap();
        let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
        drop(server);
        Server::launch(dir)
    }
    let cookie = server.login_cookie().await;
    ask(&server, &calls, true).await;
    let revision = stage(&server, &cookie, "0").await;
    ask(&server, &calls, true).await;
    apply(&server, &cookie, revision).await;
    ask(&server, &calls, false).await;
    let server = restart(server);
    let cookie = server.login_cookie().await;
    ask(&server, &calls, false).await;
    let revision = stage(&server, &cookie, "1").await;
    ask(&server, &calls, false).await;
    apply(&server, &cookie, revision).await;
    ask(&server, &calls, true).await;
    let server = restart(server);
    ask(&server, &calls, true).await;
    task.abort();
}

#[tokio::test]
async fn runtime_timeouts_take_effect_after_apply_and_survive_restart() {
    use axum::{body::Body, http::HeaderValue};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().fallback(|Json(body): Json<Value>| async move {
        if body["stream"] == true {
            let stream = async_stream::stream! {
                tokio::time::sleep(Duration::from_millis(350)).await;
                let frame = json!({"id":"fixture","choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]});
                yield Ok::<_,std::io::Error>(format!("data: {frame}\n\ndata: [DONE]\n\n"));
            };
            let mut response = Body::from_stream(stream).into_response();
            response.headers_mut().insert("content-type", HeaderValue::from_static("text/event-stream"));
            response
        } else {
            tokio::time::sleep(Duration::from_millis(350)).await;
            Json(json!({"id":"fixture","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})).into_response()
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Stream\n   litellm_params: {{model: openai/actual, api_base: http://{addr}/v1}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n - model_name: Normal\n   litellm_params: {{model: openai/actual, api_base: http://{addr}/v1}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    );
    let mut server = Server::start(&raw);
    let cookie = server.login_cookie().await;
    async fn set(s: &Server, cookie: &str, revision: u64, request: &str, first: &str) {
        let staged = s.ipc(cookie,"dispatch",json!({"revision":revision,"action":{"domain":"runtime","type":"patch","payload":{"values":{"YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS":first,"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS":request,"YOUNG_ROUTER_RECOVERY_MAX_SECONDS":"0"}}}})).await;
        assert_eq!(staged["ok"], true, "{staged}");
        let applied = s
            .ipc(
                cookie,
                "apply",
                json!({"revision":revision+1,"domain":"runtime"}),
            )
            .await;
        assert_eq!(applied["ok"], true, "{applied}");
    }
    async fn call(s: &Server, stream: bool) -> reqwest::StatusCode {
        s.http.post(format!("{}/v1/chat/completions", s.base)).bearer_auth("client")
            .json(&json!({"model":if stream {"Stream"} else {"Normal"},"stream":stream,"messages":[]}))
            .send().await.unwrap().status()
    }
    set(&server, &cookie, 0, "1", "0.1").await;
    assert_eq!(call(&server, true).await, StatusCode::GATEWAY_TIMEOUT);
    set(&server, &cookie, 2, "0.1", "1").await;
    assert_eq!(call(&server, false).await, StatusCode::GATEWAY_TIMEOUT);
    set(&server, &cookie, 4, "0", "0").await;
    assert_eq!(call(&server, true).await, StatusCode::OK);
    assert_eq!(call(&server, false).await, StatusCode::OK);
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["runtime"]["values"]["YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS"],
        "0"
    );
    assert_eq!(call(&server, true).await, StatusCode::OK);
    assert_eq!(call(&server, false).await, StatusCode::OK);
    upstream.abort();
}

#[tokio::test]
async fn runtime_search_memory_setting_applies_to_existing_observation() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let upstream = Router::new().fallback(move |Json(data): Json<Value>| {
        let count = count.clone();
        async move {
            if count.fetch_add(1, SeqCst) == 0 {
                StatusCode::NOT_FOUND.into_response()
            } else {
                Json(json!({"id":data["id"],"output":"available"})).into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Search\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n"
    ));
    let cookie = server.login_cookie().await;
    let request = || {
        server
            .http
            .post(format!("{}/v1/alpha/search", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"Search","query":"demo"}))
            .send()
    };
    assert_eq!(request().await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(
        request().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(calls.load(SeqCst), 1);
    let staged = server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"runtime","type":"patch","payload":{"values":{"YOUNG_ROUTER_ALPHA_SEARCH_UNSUPPORTED_TTL_SECONDS":"0"}}}})).await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(
        request().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let applied = server
        .ipc(&cookie, "apply", json!({"revision":1,"domain":"runtime"}))
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(request().await.unwrap().status(), StatusCode::OK);
    assert_eq!(calls.load(SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn runtime_schema_round_trip_redaction_and_disk_conflict() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    const CONFIG: &str = "YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON";
    const BACKEND: &str = "YOUNG_ROUTER_DSH_VISION_ROUTER_BACKEND";
    const OLLAMA: &str = "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_OLLAMA_ENABLED";
    const LOG: &str = "YOUNG_ROUTER_LOG_MAX_BYTES";
    const ENABLED: &str = "YOUNG_ROUTER_STREAM_HEDGE_ENABLED";
    const AUTO_STREAM: &str = "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING";
    const CACHE_AWARE: &str = "YOUNG_ROUTER_CACHE_AWARE_ROUTING";
    const POLICY: &str = "YOUNG_ROUTER_RECOVERY_POLICY_NETWORK";
    const DIR: &str = "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_DATA_DIR";
    const WEB: &str = "YOUNG_ROUTER_WEB_PASSWORD";
    let settings_dir = tempfile::tempdir().unwrap();
    let path = settings_dir.path().join("runtime-settings.env");
    let initial = "# preserve comment\nEXTERNAL_SETTING=abc\n";
    fs::write(&path, initial).unwrap();
    let settings_override = [(
        "YOUNG_ROUTER_RUNTIME_SETTINGS_FILE".to_owned(),
        path.to_string_lossy().into_owned(),
    )];
    let mut server = Server::start_with_env(
        include_str!("../../config.example.yaml"),
        &settings_override,
    );
    let cookie = server.login_cookie().await;
    let initial_snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let runtime = &initial_snapshot["result"]["snapshot"]["domains"]["runtime"];
    let toggle = runtime["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["key"] == AUTO_STREAM)
        .unwrap();
    assert_eq!(toggle["kind"], "toggle");
    assert_eq!(toggle["label_zh"], "自动使用上游流式响应");
    assert_eq!(toggle["category_zh"], "流式与续写");
    assert_eq!(toggle["default"], "1");
    assert_eq!(toggle["value"], "1");
    let cache_toggle = runtime["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["key"] == CACHE_AWARE)
        .unwrap();
    assert_eq!(cache_toggle["kind"], "toggle");
    assert_eq!(cache_toggle["default"], "1");
    assert_eq!(cache_toggle["value"], "1");
    for invalid in [
        json!({"YOUNG_ROUTER_SPEED_TEST_WINDOW_SECONDS":"8.1"}),
        json!({"YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_VISIBLE_PICTURES":"-1"}),
        json!({(LOG):"0.2"}),
        json!({(LOG):"NaN"}),
        json!({(POLICY):"wrong"}),
        json!({(ENABLED):5}),
        json!({(DIR):"bad\nline"}),
        json!({"unknown":"1"}),
        json!({(ENABLED):"yes",(BACKEND):"wrong"}),
    ] {
        let reply=server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"runtime","type":"patch","payload":{"values":invalid}}})).await;
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "invalid_config");
    }
    let rejected =
        stage_runtime_secret(&server, &cookie, CONFIG, r#"{"list":[{"k":1,"k":2}]}"#).await;
    assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
    let rejected = rejected.json::<Value>().await.unwrap();
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["error"]["code"], "invalid_secret", "{rejected}");
    assert_eq!(
        rejected["error"]["message"], "The secret value is invalid",
        "{rejected}"
    );
    let doc = json!({"backend":"api","providers":[{"apiKey":"fixture-#secret"}],"localOllama":{"path":"custom"}});
    let config_staged = stage_runtime_secret(&server, &cookie, CONFIG, &doc.to_string()).await;
    assert_eq!(config_staged.status(), reqwest::StatusCode::OK);
    let config_staged = config_staged.json::<Value>().await.unwrap();
    assert_eq!(config_staged["present"], true, "{config_staged}");
    assert!(!config_staged.to_string().contains("fixture-#secret"));
    let config_revision = config_staged["revision"].as_u64().unwrap();
    let patch = json!({
        (LOG):"2.5", (ENABLED):"Off", (AUTO_STREAM):"0", (CACHE_AWARE):"0",
        (POLICY):"ERROR", (DIR):"data dir", (OLLAMA):"on"
    });
    let staged=server.ipc(&cookie,"dispatch",json!({"revision":config_revision,"action":{"domain":"runtime","type":"patch","payload":{"values":patch}}})).await;
    assert_eq!(staged["ok"], true);
    assert!(!staged.to_string().contains("fixture-#secret"));
    let current = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(!current.to_string().contains("fixture-#secret"));
    let values = &current["result"]["snapshot"]["domains"]["runtime"]["values"];
    assert_eq!(values[CONFIG], "configured");
    assert_eq!(values[BACKEND], "api");
    assert_eq!(values[ENABLED], "0");
    assert_eq!(values[AUTO_STREAM], "0");
    assert_eq!(values[CACHE_AWARE], "0");
    assert_eq!(values[POLICY], "error");
    assert_eq!(values[DIR], "data dir");
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);
    let staged_revision = staged["result"]["revision"].as_u64().unwrap();
    let local_staged=server.ipc(&cookie,"dispatch",json!({"revision":staged_revision,"action":{"domain":"runtime","type":"patch","payload":{"values":{(BACKEND):"local"}}}})).await;
    assert_eq!(local_staged["ok"], true, "{local_staged}");
    let local_revision = local_staged["result"]["revision"].as_u64().unwrap();
    let result = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"runtime","revision":local_revision}),
        )
        .await;
    assert_eq!(result["ok"], true);
    let disk = fs::read_to_string(&path).unwrap();
    assert!(disk.starts_with(initial));
    assert!(!disk.contains("test-pass"));
    assert!(disk.contains(&format!("{LOG}=2621440")));
    assert!(disk.contains(&format!("{AUTO_STREAM}=0")));
    assert!(disk.contains(&format!("{CACHE_AWARE}=0")));
    assert!(!disk.contains(BACKEND));
    let encoded = disk
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{CONFIG}=base64:")))
        .unwrap();
    let document: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).unwrap()).unwrap();
    assert_eq!(document["providers"], doc["providers"]);
    assert_eq!(
        document["localOllama"],
        json!({"enabled":true,"path":"custom"})
    );
    assert_eq!(document["backend"], "local");
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let server = Server::launch_with(dir, "300", &settings_override);
    let cookie = server.login_cookie().await;
    let snap = server.ipc(&cookie, "snapshot", json!({})).await;
    assert!(!snap.to_string().contains("fixture-#secret"));
    let values = &snap["result"]["snapshot"]["domains"]["runtime"]["values"];
    assert_eq!(values[BACKEND], "local");
    assert_eq!(values[OLLAMA], "on");
    assert_eq!(values[LOG], "2.5");
    assert_eq!(values[AUTO_STREAM], "0");
    assert_eq!(values[CACHE_AWARE], "0");
    let resumed_revision = snap["result"]["snapshot"]["revision"].as_u64().unwrap();
    let staged=server.ipc(&cookie,"dispatch",json!({"revision":resumed_revision,"action":{"domain":"runtime","type":"patch","payload":{"values":{(ENABLED):"1",(CACHE_AWARE):"1"}}}})).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let staged_revision = staged["result"]["revision"].as_u64().unwrap();
    let current = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        current["result"]["snapshot"]["domains"]["runtime"]["values"][ENABLED],
        "1"
    );
    assert_eq!(
        current["result"]["snapshot"]["domains"]["runtime"]["values"][CACHE_AWARE],
        "1"
    );
    assert_eq!(
        current["result"]["snapshot"]["drafts"]["runtime"]["dirty"],
        true
    );
    fs::write(&path, format!("{disk}{WEB}=fixture-web-secret\n")).unwrap();
    let conflict = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"runtime","revision":staged_revision}),
        )
        .await;
    assert_eq!(conflict["error"]["code"], "confirmation_required");
    let reload = server
        .ipc(
            &cookie,
            "reload",
            json!({"domain":"runtime","revision":staged_revision}),
        )
        .await;
    assert_eq!(reload["ok"], true, "{reload}");
    let current = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        current["result"]["snapshot"]["domains"]["runtime"]["values"][WEB],
        "configured"
    );
    assert_eq!(
        current["result"]["snapshot"]["domains"]["runtime"]["values"][ENABLED],
        "0"
    );
    assert!(!reload.to_string().contains("fixture-web-secret"));
    assert_eq!(
        current["result"]["snapshot"]["domains"]["runtime"]["values"][CACHE_AWARE],
        "0"
    );
    assert_eq!(
        current["result"]["snapshot"]["drafts"]["runtime"]["dirty"],
        false
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("{disk}{WEB}=fixture-web-secret\n")
    );
    let revision = current["result"]["snapshot"]["revision"].as_u64().unwrap();
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"domain":"runtime","type":"set_setting",
                "payload":{"key":CACHE_AWARE,"value":"1"}}}),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let revision = staged["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"runtime","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let current = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        current["result"]["snapshot"]["domains"]["runtime"]["values"][CACHE_AWARE],
        "1"
    );
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_eq!(
        current["result"]["snapshot"]["drafts"]["runtime"]["dirty"],
        false
    );
    assert!(
        !fs::read_to_string(&path)
            .unwrap()
            .contains(&format!("{CACHE_AWARE}=0"))
    );
    let mut server = server;
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let server = Server::launch_with(dir, "300", &settings_override);
    let cookie = server.login_cookie().await;
    let current = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        current["result"]["snapshot"]["domains"]["runtime"]["values"][CACHE_AWARE],
        "1"
    );
    assert_eq!(
        current["result"]["snapshot"]["drafts"]["runtime"]["dirty"],
        false
    );
}
