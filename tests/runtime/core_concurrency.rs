use super::*;
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const CONFIG: &str = "providers: {}\nmodel_list: []\n";

fn write_script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

struct ReleaseFile(PathBuf);

impl Drop for ReleaseFile {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "release\n");
    }
}

async fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.is_file() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn spawn_ipc(
    server: &Server,
    cookie: &str,
    method: &str,
    params: Value,
) -> tokio::task::JoinHandle<Value> {
    let client = server.http.clone();
    let endpoint = format!("{}/ipc", server.base);
    let cookie = cookie.to_owned();
    let method = method.to_owned();
    let request_id = uuid::Uuid::new_v4().simple().to_string();
    tokio::spawn(async move {
        client
            .post(endpoint)
            .header("cookie", cookie)
            .json(&json!({
                "protocol_version": 1,
                "request_id": request_id,
                "method": method,
                "params": params,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    })
}

#[tokio::test]
async fn model_list_plugin_cli_runs_outside_the_core_lock() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("router.yaml"), CONFIG).unwrap();
    let bin = directory.path().join("fake-bin");
    let started = directory.path().join("plugin-started");
    let release = directory.path().join("plugin-release");
    let _release = ReleaseFile(release.clone());
    write_script(
        &bin.join("claude"),
        &format!(
            "touch '{}'\ni=0\nwhile [ ! -f '{}' ] && [ \"$i\" -lt 100 ]; do sleep 0.05; i=$((i + 1)); done\nprintf '[]'",
            started.display(),
            release.display()
        ),
    );
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let server = Server::launch_with(directory, "300", &[("PATH".into(), path)]);
    let cookie = server.login_cookie().await;
    let initial = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = initial["result"]["snapshot"]["revision"].as_u64().unwrap();

    let plugin = spawn_ipc(
        &server,
        &cookie,
        "dispatch",
        json!({
            "revision": revision,
            "action": {
                "type": "model_list_plugin",
                "payload": {"host": "claude", "operation": "status"}
            }
        }),
    );
    wait_for_file(&started).await;

    let snapshot_started = Instant::now();
    let during = tokio::time::timeout(
        Duration::from_secs(1),
        server.ipc(&cookie, "snapshot", json!({})),
    )
    .await
    .expect("snapshot waited for the plugin CLI");
    assert_eq!(during["ok"], true, "{during}");
    assert!(
        snapshot_started.elapsed() < Duration::from_secs(1),
        "snapshot waited for the plugin CLI"
    );

    let write_started = Instant::now();
    let staged = tokio::time::timeout(
        Duration::from_secs(1),
        server.ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "runtime",
                    "type": "set_setting",
                    "payload": {
                        "key": "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS",
                        "value": "9"
                    }
                }
            }),
        ),
    )
    .await
    .expect("runtime write waited for the plugin CLI");
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(staged["result"]["revision"], revision + 1);
    assert!(write_started.elapsed() < Duration::from_secs(1));

    fs::write(&release, "release\n").unwrap();
    let completed = plugin.await.unwrap();
    assert_eq!(completed["ok"], true, "{completed}");
    assert_eq!(completed["result"]["revision"], revision + 1);
    assert_eq!(
        completed["result"]["action_summary"],
        json!({"installed": false, "available": true, "enabled": false})
    );

    let final_snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        final_snapshot["result"]["snapshot"]["revision"],
        revision + 1
    );
    assert_eq!(
        final_snapshot["result"]["snapshot"]["domains"]["runtime"]["values"]["YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS"],
        "9"
    );
}
