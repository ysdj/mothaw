use super::*;

struct OurFreeModelFixture {
    _root: tempfile::TempDir,
    worker: std::path::PathBuf,
    stage: std::path::PathBuf,
    calls: std::path::PathBuf,
    settings: std::path::PathBuf,
}

impl OurFreeModelFixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        fs::create_dir_all(&stage).unwrap();
        fs::write(stage.join("package.json"), r#"{"version":"test"}"#).unwrap();
        let worker = root.path().join("our_free_model_worker.mjs");
        let calls = root.path().join("calls.log");
        let settings = root.path().join("settings.log");
        fs::write(
            &worker,
            r#"
import http from "node:http";
import fs from "node:fs";
import path from "node:path";

const args = process.argv.slice(2);
const value = flag => args[args.indexOf(flag) + 1];
const port = Number(value("--port"));
const root = value("--root");
const token = process.env.YOUNG_ROUTER_OUR_FREE_MODEL_TOKEN || "";
const callLog = __CALLS__;
const settingsLog = __SETTINGS__;
const settings = {};
for (let index = 0; index < args.length; index += 1) {
  if (args[index] === "--setting") {
    const setting = String(args[index + 1] || "");
    const separator = setting.indexOf("=");
    if (separator > 0) settings[setting.slice(0, separator)] = setting.slice(separator + 1);
  }
}
fs.appendFileSync(settingsLog, JSON.stringify({ pid: process.pid, settings }) + "\n");
const catalog = {
  ok: true,
  models: [
    { id: "big-pickle", name: "big-pickle", publicName: "Big Pickle", context_window: 200000 },
    { id: "kilo-auto/free", name: "Kilo Auto", publicName: "Kilo Auto", context_window: 131072 },
    { id: "opencode/eac-only", name: "EAC only", context_window: 999999 }
  ],
  routes: {
    "our-free-model": ["big-pickle"],
    "our-free-model-region": ["kilo-auto/free"]
  },
  channels: {
    "big-pickle": "",
    "kilo-auto/free": "kilo",
    "opencode/eac-only": "eac"
  },
  wires: {
    "big-pickle": "chat",
    "kilo-auto/free": "responses",
    "opencode/eac-only": "chat"
  }
};
const server = http.createServer(async (request, response) => {
  fs.appendFileSync(callLog, `${request.method} ${request.url}\n`);
  if (request.headers.authorization !== `Bearer ${token}`) {
    response.statusCode = 401;
    response.end(JSON.stringify({ ok: false, error: "unauthorized" }));
    return;
  }
  response.setHeader("content-type", "application/json");
  if (request.url === "/control/status") {
    response.end(JSON.stringify({ ok: true, version: "test", laneState: "ready" }));
    return;
  }
  if (request.url === "/control/models") {
    response.end(JSON.stringify(catalog));
    return;
  }
  if (request.url === "/control/refresh") {
    for await (const _ of request) {}
    response.end(JSON.stringify(catalog));
    return;
  }
  response.statusCode = 404;
  response.end(JSON.stringify({ ok: false, error: "not found" }));
});
server.listen(port, "127.0.0.1", () => {
  const ready = path.join(root, "online.json");
  fs.writeFileSync(path.join(root, "worker.pid"), String(process.pid));
  fs.writeFileSync(ready, JSON.stringify({ controlPort: port, gatewayPort: port }) + "\n", { mode: 0o600 });
});
process.on("SIGTERM", () => server.close(() => process.exit(0)));
"#
            .replace(
                "__CALLS__",
                &serde_json::to_string(&calls.to_string_lossy()).unwrap(),
            )
            .replace(
                "__SETTINGS__",
                &serde_json::to_string(&settings.to_string_lossy()).unwrap(),
            ),
        )
        .unwrap();
        Self {
            _root: root,
            worker,
            stage,
            calls,
            settings,
        }
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.calls)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn worker_settings(&self) -> Vec<Value> {
        fs::read_to_string(&self.settings)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn start(&self, raw: &str) -> Server {
        Server::start_with_env(
            raw,
            &[
                (
                    "YOUNG_ROUTER_OUR_FREE_MODEL_WORKER".into(),
                    self.worker.to_string_lossy().into_owned(),
                ),
                (
                    "YOUNG_ROUTER_OUR_FREE_MODEL_SOURCE_DIR".into(),
                    self.stage.to_string_lossy().into_owned(),
                ),
                ("YOUNG_ROUTER_OUR_FREE_MODEL_NODE".into(), "node".into()),
            ],
        )
    }
}

fn empty_config() -> &'static str {
    "general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n"
}

fn worker_pid(server: &Server) -> u32 {
    fs::read_to_string(
        server
            .dir
            .path()
            .join(".litellm-runtime/our-free-model/worker.pid"),
    )
    .unwrap()
    .trim()
    .parse()
    .unwrap()
}

fn saved_route_config() -> &'static str {
    r#"general_settings: {master_key: client}
providers:
  free:
    enabled: true
    api_base: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE
    api_keys:
      - name: our-free-model-local
        value: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KEY
    x-young-router-relay-keys:
      version: 1
      slots:
        - id: "11111111"
          api_key_name: our-free-model-local
          source: {kind: independent}
    x-young-router-provider-auth: {kind: our_free_model_login, credential_ref: configured}
model_list:
  - model_name: big pickle
    litellm_params: {model: openai/big-pickle}
    model_info:
      id: a1b2c3d4
      provider: free
      api_key_name: our-free-model-local
      upstream_url_surface: openai/chat
      upstream_protocol_mode: fixed
"#
}

async fn wait_until_dead(pid: u32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while unsafe { libc::kill(pid as i32, 0) } == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_ne!(
        unsafe { libc::kill(pid as i32, 0) },
        0,
        "the worker process must stop"
    );
}

#[tokio::test]
async fn launch_and_apply_follow_saved_free_model_routes() {
    let fixture = OurFreeModelFixture::new();
    let provider_only = r#"general_settings: {master_key: client}
providers:
  free:
    enabled: true
    api_base: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE
    api_keys:
      - name: our-free-model-local
        value: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KEY
    x-young-router-provider-auth: {kind: our_free_model_login, credential_ref: configured}
model_list: []
"#;
    let server = fixture.start(provider_only);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    assert!(
        !server
            .dir
            .path()
            .join(".litellm-runtime/our-free-model/worker.pid")
            .exists(),
        "a provider without a saved route must not start the worker"
    );
    assert!(fixture.calls().is_empty(), "{}", fixture.calls().join("\n"));

    let server = fixture.start(saved_route_config());
    let first_pid = worker_pid(&server);
    assert_eq!(fixture.worker_settings().len(), 1);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider_id = snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]
        ["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();

    let deleted = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "providers_models",
                    "type": "service_provider_delete",
                    "payload": {"provider_id": provider_id}
                }
            }),
        )
        .await;
    assert_eq!(deleted["ok"], true, "{deleted}");
    assert_eq!(deleted["result"]["action_summary"]["applied"], true);
    wait_until_dead(first_pid).await;
    assert_eq!(fixture.worker_settings().len(), 1);

    fs::write(server.dir.path().join("router.yaml"), saved_route_config()).unwrap();
    let reloaded = server
        .ipc(
            &cookie,
            "reload",
            json!({"revision": deleted["result"]["revision"]}),
        )
        .await;
    assert_eq!(reloaded["ok"], true, "{reloaded}");
    let second_pid = worker_pid(&server);
    assert_ne!(first_pid, second_pid);
    assert_eq!(fixture.worker_settings().len(), 2);
    assert_eq!(unsafe { libc::kill(second_pid as i32, 0) }, 0);
}

#[tokio::test]
async fn applying_the_last_route_removal_stops_and_readdition_restarts_the_worker() {
    let fixture = OurFreeModelFixture::new();
    let server = fixture.start(saved_route_config());
    let first_pid = worker_pid(&server);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    let provider_id = provider["id"].as_str().unwrap().to_owned();
    let model_id = provider["models"][0]["id"].as_str().unwrap().to_owned();
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();

    let deleted = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "providers_models",
                    "type": "model.delete_many",
                    "payload": {"provider_id": provider_id, "model_ids": [model_id]}
                }
            }),
        )
        .await;
    assert_eq!(deleted["ok"], true, "{deleted}");
    assert_eq!(unsafe { libc::kill(first_pid as i32, 0) }, 0);
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "domain": "providers_models",
                "revision": deleted["result"]["revision"]
            }),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    wait_until_dead(first_pid).await;
    assert_eq!(fixture.worker_settings().len(), 1);

    let added = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": applied["result"]["revision"],
                "action": {
                    "domain": "providers_models",
                    "type": "model.add",
                    "payload": {
                        "provider_id": provider_id,
                        "model": {"name": "second", "upstream_model": "second", "enabled": true, "order": 0}
                    }
                }
            }),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
    let second_pid = worker_pid(&server);
    assert_ne!(first_pid, second_pid);
    assert_eq!(fixture.worker_settings().len(), 2);
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({
                "domain": "providers_models",
                "revision": added["result"]["revision"]
            }),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(worker_pid(&server), second_pid);
    assert_eq!(unsafe { libc::kill(second_pid as i32, 0) }, 0);
}

#[tokio::test]
async fn creation_imports_the_live_catalog_and_projects_channel_readings() {
    let fixture = OurFreeModelFixture::new();
    let server = fixture.start(empty_config());
    let cookie = server.login_cookie().await;

    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.add",
                    "payload":{"kind":"our_free_model_login"}
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(
        created["result"]["action_summary"]["provider_id"],
        "Our Free Model · OpenCode"
    );
    assert_eq!(
        created["result"]["action_summary"]["auth_kind"],
        "our_free_model_login"
    );
    assert_eq!(
        created["result"]["action_summary"]["auth_status"],
        "signed_in"
    );

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["name"], "Our Free Model · OpenCode");
    assert_eq!(provider["auth_status"], "signed_in");
    assert_eq!(
        provider["api_base"],
        "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE"
    );
    assert_eq!(provider["key_states"][0]["name"], "our-free-model-local");
    assert_eq!(provider["key_states"][0]["managed"], true);
    assert_eq!(provider["key_states"][0]["configured"], true);
    let models = provider["models"].as_array().unwrap();
    assert_eq!(models.len(), 1, "{provider}");
    let model = &models[0];
    assert_eq!(model["model_name"], "big pickle");
    assert_eq!(model["upstream_model"], "big-pickle");
    assert_eq!(model["litellm_model"], "openai/big-pickle");
    assert_eq!(model["order"], 0);
    assert_eq!(model["upstream_url_surface"], "openai/chat");
    assert_eq!(model["upstream_protocol_mode"], "fixed");
    assert_eq!(model["max_input_tokens"], Value::Null);
    assert_eq!(model["upstream_context_window"], 200_000);
    assert_eq!(model["lane_source"], "our-free-model");
    assert_eq!(model["api_key_name"], "our-free-model-local");
    assert!(
        model["provider_key_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );

    let revision = created["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["model_contexts"]["big pickle"]
            ["context_window"],
        200_000
    );
}

#[tokio::test]
async fn kilo_is_a_separate_provider_with_its_own_surface_and_window() {
    let fixture = OurFreeModelFixture::new();
    let server = fixture.start(empty_config());
    let cookie = server.login_cookie().await;

    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.add",
                    "payload":{"kind":"our_free_model_kilo"}
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(
        created["result"]["action_summary"]["provider_id"],
        "Our Free Model · Kilo"
    );
    assert_eq!(
        created["result"]["action_summary"]["auth_kind"],
        "our_free_model_login"
    );

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["channel"], "kilo");
    assert_eq!(
        provider["api_base"],
        "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE"
    );
    let models = provider["models"].as_array().unwrap();
    assert_eq!(models.len(), 1, "{provider}");
    assert_eq!(models[0]["upstream_model"], "kilo-auto/free");
    assert_eq!(models[0]["upstream_url_surface"], "openai/responses");
    assert_eq!(models[0]["upstream_protocol_mode"], "fixed");
    assert_eq!(models[0]["upstream_context_window"], 131_072);
    assert_eq!(models[0]["lane_source"], "our-free-model-region");

    let rejected = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":created["result"]["revision"].as_u64().unwrap(),
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.add",
                    "payload":{"kind":"our_free_model_login","channel":"eac"}
                }
            }),
        )
        .await;
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["error"]["code"], "domain_error");
}

#[tokio::test]
async fn fetch_and_catalog_import_use_the_lane_and_add_each_route_once() {
    let fixture = OurFreeModelFixture::new();
    let server = fixture.start(empty_config());
    let cookie = server.login_cookie().await;

    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.add",
                    "payload":{"kind":"our_free_model_login","models":[]}
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    let provider_id = created["result"]["action_summary"]["provider_id"]
        .as_str()
        .unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let fetched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":provider_id}
                }
            }),
        )
        .await;
    assert_eq!(fetched["ok"], true, "{fetched}");
    assert_eq!(
        fetched["result"]["action_summary"]["operation"],
        "our_free_model_models"
    );
    assert_eq!(fetched["result"]["action_summary"]["available"], true);
    assert_eq!(
        fetched["result"]["action_summary"]["models"][0]["id"],
        "big-pickle"
    );
    let calls_before_import = fixture.calls();
    assert_eq!(calls_before_import, vec!["POST /control/refresh"]);

    let imported = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":fetched["result"]["revision"].as_u64().unwrap(),
                "action":{
                    "domain":"providers_models",
                    "type":"model.import_service_catalog",
                    "payload":{
                        "provider_id":provider_id,
                        "models":[{"name":"big-pickle","upstream_model":"big-pickle","max_input_tokens":123}],
                        "public_name_case":"original"
                    }
                }
            }),
        )
        .await;
    assert_eq!(imported["ok"], true, "{imported}");
    assert_eq!(
        imported["result"]["action_summary"]["operation"],
        "model_import_service_catalog"
    );
    assert_eq!(imported["result"]["action_summary"]["imported"], 1);
    assert_eq!(
        imported["result"]["action_summary"]["added_rows"][0]["index"],
        0
    );
    let calls_after_import = fixture.calls();
    assert_eq!(
        calls_after_import.last().map(String::as_str),
        Some("GET /control/models")
    );
    assert_eq!(
        calls_after_import
            .iter()
            .filter(|call| call.as_str() == "POST /control/refresh")
            .count(),
        1,
        "catalog import must not refresh the upstream again"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let models =
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"]
            .as_array()
            .unwrap();
    assert_eq!(models.len(), 1, "{snapshot}");
    assert_eq!(models[0]["model_name"], "Big Pickle");
    assert_eq!(models[0]["upstream_model"], "big-pickle");
    assert_eq!(models[0]["max_input_tokens"], Value::Null);
    assert_eq!(models[0]["upstream_context_window"], 200_000);
    assert_eq!(models[0]["upstream_url_surface"], "openai/chat");

    let again = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":imported["result"]["revision"].as_u64().unwrap(),
                "action":{
                    "domain":"providers_models",
                    "type":"model.import_service_catalog",
                    "payload":{"provider_id":provider_id,"models":["Big Pickle"]}
                }
            }),
        )
        .await;
    assert_eq!(again["ok"], true, "{again}");
    assert_eq!(again["result"]["action_summary"]["imported"], 0);

    let stale = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":again["result"]["revision"].as_u64().unwrap(),
                "action":{
                    "domain":"providers_models",
                    "type":"model.import_service_catalog",
                    "payload":{"provider_id":provider_id,"models":["no-such-model"]}
                }
            }),
        )
        .await;
    assert_eq!(stale["ok"], false, "{stale}");
    assert_eq!(stale["error"]["code"], "domain_error");
}

#[tokio::test]
async fn a_dead_worker_is_restarted_before_the_next_operation() {
    let fixture = OurFreeModelFixture::new();
    let server = fixture.start(empty_config());
    let cookie = server.login_cookie().await;
    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.add",
                    "payload":{"kind":"our_free_model_login","models":[]}
                }
            }),
        )
        .await;
    let provider_id = created["result"]["action_summary"]["provider_id"]
        .as_str()
        .unwrap();
    let request = json!({
        "revision":0,
        "action":{
            "domain":"providers_models",
            "type":"providers.fetch_models",
            "payload":{"provider_id":provider_id}
        }
    });
    let first = server.ipc(&cookie, "dispatch", request.clone()).await;
    assert_eq!(first["ok"], true, "{first}");
    let first_pid = worker_pid(&server);
    unsafe {
        libc::kill(first_pid as i32, libc::SIGKILL);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while unsafe { libc::kill(first_pid as i32, 0) } == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let restarted = server.ipc(&cookie, "dispatch", request).await;
    assert_eq!(restarted["ok"], true, "{restarted}");
    assert_eq!(
        restarted["result"]["action_summary"]["models"][0]["id"],
        "big-pickle"
    );
    let second_pid = worker_pid(&server);
    assert_ne!(first_pid, second_pid);
}

#[tokio::test]
async fn committing_runtime_settings_stops_the_worker_and_reaches_the_next_start() {
    let fixture = OurFreeModelFixture::new();
    let server = fixture.start(empty_config());
    let cookie = server.login_cookie().await;
    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.add",
                    "payload":{"kind":"our_free_model_login","models":[]}
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    let provider_id = created["result"]["action_summary"]["provider_id"]
        .as_str()
        .unwrap();
    let request = json!({
        "revision":0,
        "action":{
            "domain":"providers_models",
            "type":"providers.fetch_models",
            "payload":{"provider_id":provider_id}
        }
    });
    let first = server.ipc(&cookie, "dispatch", request.clone()).await;
    assert_eq!(first["ok"], true, "{first}");
    let first_pid = worker_pid(&server);

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":first["result"]["revision"],
                "action":{
                    "domain":"runtime",
                    "type":"set_setting",
                    "payload":{"key":"YOUNG_ROUTER_OUR_FREE_MODEL_MAX_TOKENS","value":"4096"}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(worker_pid(&server), first_pid);
    assert_eq!(unsafe { libc::kill(first_pid as i32, 0) }, 0);

    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"runtime","revision":staged["result"]["revision"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while unsafe { libc::kill(first_pid as i32, 0) } == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_ne!(
        unsafe { libc::kill(first_pid as i32, 0) },
        0,
        "committing the settings must stop the running worker"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");

    let added = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":applied["result"]["revision"],
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.add",
                    "payload":{"kind":"our_free_model_kilo","models":[]}
                }
            }),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
    let second_pid = worker_pid(&server);
    assert_ne!(first_pid, second_pid);
    let settings = fixture.worker_settings();
    assert_eq!(settings.len(), 2, "{settings:?}");
    assert_eq!(settings[1]["settings"]["defaultMaxTokens"], "4096");

    let restarted = server.ipc(&cookie, "dispatch", request).await;
    assert_eq!(restarted["ok"], true, "{restarted}");
    assert_eq!(worker_pid(&server), second_pid);
}
