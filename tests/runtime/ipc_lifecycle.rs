use super::*;
use std::{
    io::{Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

const CONFIG: &str = "providers: {}\nmodel_list: []\n";
const TIMEOUT_KEY: &str = "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS";

struct ForeignListener {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for ForeignListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn foreign_listener(healthy: bool) -> (u16, ForeignListener) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let thread = thread::spawn(move || {
        while !thread_stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    thread::spawn(move || {
                        let mut request = [0_u8; 256];
                        let _ = stream.read(&mut request);
                        if healthy {
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            );
                        } else {
                            thread::sleep(Duration::from_millis(300));
                        }
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (
        port,
        ForeignListener {
            stop,
            thread: Some(thread),
        },
    )
}

// Oracle: tests/test_core_revision.py and CoreStore.apply's pre-refresh.
// A clean external runtime edit is adopted by Apply itself, and the revision
// captured before that internal refresh remains valid for this call.
#[tokio::test]
async fn runtime_apply_refreshes_clean_external_file_without_staling_its_revision() {
    let server = Server::start_with_env(CONFIG, &[("YOUNG_ROUTER_STANDBY".into(), "1".into())]);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let pid = snapshot["result"]["snapshot"]["service"]["pid"]
        .as_u64()
        .unwrap();
    assert_eq!(pid, u64::from(server.child.id()));

    let path = server.dir.path().join("runtime-settings.env");
    fs::write(&path, format!("{TIMEOUT_KEY}=4\n")).unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"runtime","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    let after = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        after["result"]["snapshot"]["domains"]["runtime"]["values"][TIMEOUT_KEY],
        "4"
    );
    assert_eq!(
        after["result"]["snapshot"]["disk"]["runtime"]["changed"],
        false
    );
}

// Oracle: test_core_disk_conflicts.py's explicit overwrite tests.
#[tokio::test]
async fn runtime_external_overwrite_requires_confirmation_and_preserves_draft() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"runtime","type":"set_setting",
                    "payload":{"key":TIMEOUT_KEY,"value":"9"}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let current = staged["result"]["revision"].as_u64().unwrap();
    let path = server.dir.path().join("runtime-settings.env");
    let external = format!("{TIMEOUT_KEY}=4\n");
    fs::write(&path, &external).unwrap();

    let refused = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"runtime","revision":current}),
        )
        .await;
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "confirmation_required");
    assert_eq!(fs::read_to_string(&path).unwrap(), external);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["runtime"]["values"][TIMEOUT_KEY],
        "9"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["runtime"]["dirty"],
        true
    );

    let confirmed = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "domain":"runtime","revision":current,
                "confirmation":"overwrite_external_runtime"
            }),
        )
        .await;
    assert_eq!(confirmed["ok"], true, "{confirmed}");
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains(&format!("{TIMEOUT_KEY}=9"))
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["runtime"]["dirty"],
        false
    );
}

// Oracle: test_core_service_supervision.py's explicit-stop persistence.
#[tokio::test]
async fn stop_persists_intent_when_the_service_is_already_stopped() {
    let (port, _foreign) = foreign_listener(false);
    let server = Server::start_on_port(CONFIG, port);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["state"],
        "stopped"
    );
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let stopped = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"type":"service.stop"}}),
        )
        .await;
    assert_eq!(stopped["ok"], true, "{stopped}");
    let runtime = server.dir.path().join(".litellm-runtime");
    assert!(runtime.join("service-stopped").is_file());
    let state: Value =
        serde_json::from_slice(&fs::read(runtime.join("core-state.json")).unwrap()).unwrap();
    assert_eq!(state["service_intent"], "stopped", "{state}");
    assert_eq!(state["service"]["state"], "stopped", "{state}");
}

// Oracle: test_core_ipc.py's monotonic replacement-Core revision tests and
// metadata persistence boundaries.
#[tokio::test]
async fn metadata_restores_revision_and_explicit_stop_after_core_restart() {
    let server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"runtime","type":"set_setting",
                    "payload":{"key":TIMEOUT_KEY,"value":"9"}
                }
            }),
        )
        .await;
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"runtime","revision":staged["result"]["revision"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let revision = applied["result"]["revision"].as_u64().unwrap();
    let runtime = server.dir.path().join(".litellm-runtime");
    let running_state: Value =
        serde_json::from_slice(&fs::read(runtime.join("core-state.json")).unwrap()).unwrap();
    assert!(running_state.get("stopped_by").is_none(), "{running_state}");
    let stopped = server
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":revision,"action":{"type":"service.stop"}}),
        )
        .await;
    assert_eq!(stopped["ok"], true, "{stopped}");
    let stopped_state: Value =
        serde_json::from_slice(&fs::read(runtime.join("core-state.json")).unwrap()).unwrap();
    assert!(stopped_state.get("stopped_by").is_none(), "{stopped_state}");
    let persisted = stopped["result"]["revision"].as_u64().unwrap();
    let restarted = server.restart_with(|dir| {
        fs::remove_file(dir.join(".litellm-runtime/service-stopped")).unwrap();
    });
    let cookie = restarted.login_cookie().await;
    let snapshot = restarted.ipc(&cookie, "snapshot", json!({})).await;
    assert!(snapshot["result"]["snapshot"]["revision"].as_u64().unwrap() >= persisted);
    assert_eq!(
        snapshot["result"]["snapshot"]["service"]["state"],
        "stopped"
    );
    assert!(snapshot["result"]["snapshot"]["service"]["pid"].is_null());
}

#[tokio::test]
async fn malformed_core_metadata_does_not_prevent_startup_or_recover_a_stop() {
    let cases = [
        "{not-json".to_owned(),
        "[]".to_owned(),
        json!({"version":999,"revision":12}).to_string(),
        json!({"version":1,"revision":"many"}).to_string(),
    ];
    for corrupt in cases {
        let server = Server::start(CONFIG);
        let cookie = server.login_cookie().await;
        let stopped = server
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision":0,"action":{"type":"service.stop"}}),
            )
            .await;
        assert_eq!(stopped["ok"], true, "{stopped}");
        let restarted = server.restart_with(|dir| {
            let runtime = dir.join(".litellm-runtime");
            fs::remove_file(runtime.join("service-stopped")).unwrap();
            fs::write(runtime.join("core-state.json"), corrupt.as_bytes()).unwrap();
        });
        let cookie = restarted.login_cookie().await;
        let snapshot = restarted.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(
            snapshot["result"]["snapshot"]["service"]["state"], "running",
            "{corrupt}: {snapshot}"
        );
        assert_eq!(
            snapshot["result"]["snapshot"]["service"]["pid"].as_u64(),
            Some(u64::from(restarted.child.id()))
        );
    }
}

#[tokio::test]
async fn host_shutdown_records_the_actor_without_changing_user_intent() {
    let mut server = Server::start(CONFIG);
    let cookie = server.login_cookie().await;
    let response = server
        .http
        .post(format!("{}/ipc/host/shutdown", server.base))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while server.child.try_wait().unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "Core did not exit");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let state: Value = serde_json::from_slice(
        &fs::read(server.dir.path().join(".litellm-runtime/core-state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(state["stopped_by"], "app_exit", "{state}");
    assert_eq!(state["service_intent"], "running", "{state}");
    assert_eq!(state["service"]["state"], "stopped", "{state}");
}

// Oracle: test_core_service_supervision.py's foreign listener test and
// operations.py's healthy foreign listener => unknown contract.
#[tokio::test]
async fn healthy_foreign_listener_projects_unknown_instead_of_stopped() {
    let (port, _foreign) = foreign_listener(true);
    let server = Server::start_on_port(CONFIG, port);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let service = &snapshot["result"]["snapshot"]["service"];
    assert_eq!(service["state"], "unknown", "{snapshot}");
    assert_eq!(service["port_conflict"]["port"], port);
    assert!(service["pid"].is_null());
}

// Oracle: test_core_revision.py accepts a revision that only missed a
// projection update. Service state is not part of the relay settings draft.
#[tokio::test]
async fn relay_dispatch_accepts_revision_after_projection_only_advance() {
    let server = Server::start(CONFIG);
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
    let added = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{
                    "domain":"relay_accounts","type":"station.add",
                    "payload":{"name":"One","origin":"https://one.example.test","type":"newapi"}
                }
            }),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
}
