use super::*;

struct WorkBuddyFixture {
    _root: tempfile::TempDir,
    worker: std::path::PathBuf,
    stage: std::path::PathBuf,
    state: std::path::PathBuf,
    calls: std::path::PathBuf,
    pid: std::path::PathBuf,
}

impl WorkBuddyFixture {
    fn new(state: &str, catalog: Value) -> Self {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        fs::create_dir_all(stage.join("lib")).unwrap();
        fs::write(stage.join("package.json"), "{}").unwrap();
        fs::write(stage.join("lib/index.js"), "export {};\n").unwrap();
        let worker = root.path().join("worker.mjs");
        let state_path = root.path().join("state.txt");
        let catalog_path = root.path().join("catalog.json");
        let calls = root.path().join("calls.log");
        let pid = root.path().join("worker.pid");
        fs::write(&state_path, format!("{state}\n")).unwrap();
        fs::write(&catalog_path, catalog.to_string()).unwrap();
        fs::write(
            &worker,
            r#"
import http from "node:http";
import fs from "node:fs";

const statePath = __STATE__;
const catalogPath = __CATALOG__;
const callLog = __CALLS__;
const pidPath = __PID__;
const parent = process.ppid;
setInterval(() => {
  if (process.ppid !== parent) process.exit(0);
}, 250).unref();

function account(provider) {
  const state = fs.readFileSync(statePath, "utf8").trim();
  const result = {
    provider,
    state,
    nickname: state === "signed-in" ? "Example User" : "",
    domain: provider === "workbuddy" ? "www.codebuddy.cn" : "www.workbuddy.ai",
    signInSource: state === "signed-in" ? "desktop" : "",
    appProfile: state === "signed-in" ? "default" : "",
    catalogSource: "live",
  };
  if (state === "signed-in") result.credits = {total: 42, unlimited: false};
  return result;
}

const server = http.createServer((request, response) => {
  fs.appendFileSync(callLog, request.url + "\n");
  response.setHeader("content-type", "application/json");
  const url = new URL(request.url, "http://127.0.0.1");
  if (url.pathname === "/control/status") {
    response.end(JSON.stringify({
      ready: true,
      providers: {
        workbuddy: account("workbuddy"),
        "workbuddy-global": account("workbuddy-global"),
      },
    }));
    return;
  }
  if (url.pathname === "/control/models") {
    const provider = url.searchParams.get("provider") || "workbuddy";
    const status = account(provider);
    if (status.state !== "signed-in") {
      response.end(JSON.stringify({
        provider,
        available: false,
        detail: "signed out",
        status,
        models: [],
      }));
      return;
    }
    response.end(JSON.stringify({
      provider,
      available: true,
      source: "live",
      fetchedAtMs: 1,
      status,
      models: JSON.parse(fs.readFileSync(catalogPath, "utf8")),
    }));
    return;
  }
  response.statusCode = 404;
  response.end(JSON.stringify({error: {message: "not found"}}));
});
server.listen(0, "127.0.0.1", () => {
  fs.writeFileSync(pidPath, String(process.pid));
  console.log(JSON.stringify({ready: true, port: server.address().port}));
});
"#
            .replace(
                "__STATE__",
                &serde_json::to_string(&state_path.to_string_lossy()).unwrap(),
            )
            .replace(
                "__CATALOG__",
                &serde_json::to_string(&catalog_path.to_string_lossy()).unwrap(),
            )
            .replace(
                "__CALLS__",
                &serde_json::to_string(&calls.to_string_lossy()).unwrap(),
            )
            .replace(
                "__PID__",
                &serde_json::to_string(&pid.to_string_lossy()).unwrap(),
            ),
        )
        .unwrap();
        Self {
            _root: root,
            worker,
            stage,
            state: state_path,
            calls,
            pid,
        }
    }

    fn set_state(&self, state: &str) {
        fs::write(&self.state, format!("{state}\n")).unwrap();
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.calls)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn start(&self, raw: &str) -> Server {
        Server::start_with_env(
            raw,
            &[
                (
                    "YOUNG_ROUTER_WORKBUDDY_WORKER".into(),
                    self.worker.to_string_lossy().into_owned(),
                ),
                (
                    "YOUNG_ROUTER_WORKBUDDY_DIR".into(),
                    self.stage.to_string_lossy().into_owned(),
                ),
                ("YOUNG_ROUTER_WORKBUDDY_NODE".into(), "node".into()),
            ],
        )
    }
}

fn core_workbuddy_catalog() -> Value {
    json!([
        {
            "id": "glm-5.3",
            "publicName": "GLM-5.3",
            "contextWindow": 1_000_000,
            "creditMultiplier": 0.79
        },
        {
            "id": "hy3",
            "publicName": "Hy3",
            "contextWindow": 192_000,
            "creditMultiplier": 0.0
        }
    ])
}

fn saved_workbuddy_route_config() -> &'static str {
    r#"general_settings: {master_key: client}
providers:
  "WorkBuddy QA":
    enabled: true
    api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_BASE
    api_keys:
      - name: WorkBuddy
        value: os.environ/YOUNG_ROUTER_WORKBUDDY_KEY
    x-young-router-provider-auth: {kind: workbuddy_login, credential_ref: workbuddy}
    auth_accounts: [{ref: workbuddy, label: WorkBuddy, enabled: true}]
model_list:
  - model_name: wb-chat
    litellm_params: {model: openai/wb-chat}
    model_info:
      id: a1b2c3d4
      provider: "WorkBuddy QA"
      api_key_name: WorkBuddy
      upstream_url_surface: openai/chat
      upstream_protocol_mode: fixed
"#
}

fn fixture_pid(fixture: &WorkBuddyFixture) -> u32 {
    fs::read_to_string(&fixture.pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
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
async fn launch_and_apply_follow_saved_workbuddy_routes() {
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    let provider_only = r#"general_settings: {master_key: client}
providers:
  "WorkBuddy QA":
    enabled: true
    api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_BASE
    api_keys:
      - name: WorkBuddy
        value: os.environ/YOUNG_ROUTER_WORKBUDDY_KEY
    x-young-router-provider-auth: {kind: workbuddy_login, credential_ref: workbuddy}
    auth_accounts: [{ref: workbuddy, label: WorkBuddy, enabled: true}]
model_list: []
"#;
    let server = fixture.start(provider_only);
    assert!(
        !fixture.pid.exists(),
        "a provider without a saved route must not start the worker"
    );
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    assert!(
        !fixture.pid.exists(),
        "a provider without a saved route must not start the worker"
    );
    assert!(
        !server
            .dir
            .path()
            .join(".litellm-runtime/workbuddy/worker.json")
            .exists()
    );

    let server = fixture.start(saved_workbuddy_route_config());
    let first_pid = fixture_pid(&fixture);
    assert_eq!(unsafe { libc::kill(first_pid as i32, 0) }, 0);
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

    fs::write(
        server.dir.path().join("router.yaml"),
        saved_workbuddy_route_config(),
    )
    .unwrap();
    let reloaded = server
        .ipc(
            &cookie,
            "reload",
            json!({"revision": deleted["result"]["revision"]}),
        )
        .await;
    assert_eq!(reloaded["ok"], true, "{reloaded}");
    let second_pid = fixture_pid(&fixture);
    assert_ne!(first_pid, second_pid);
    assert_eq!(unsafe { libc::kill(second_pid as i32, 0) }, 0);
}

#[tokio::test]
async fn workbuddy_projection_and_recheck_window_follow_live_observations() {
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    let server =
        fixture.start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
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
                    "payload":{
                        "kind":"workbuddy_login",
                        "name":"WorkBuddy QA",
                        "models":[]
                    }
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(created["result"]["revision"], 1, "{created}");
    assert_eq!(
        created["result"]["action_summary"]["auth_status"],
        "signed_in"
    );
    assert_eq!(fixture.calls(), vec!["/control/status"]);

    let refreshed = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"workbuddy_status",
                    "payload":{"refresh":true}
                }
            }),
        )
        .await;
    assert_eq!(refreshed["ok"], true, "{refreshed}");
    assert_eq!(refreshed["result"]["revision"], 1, "{refreshed}");
    assert_eq!(
        refreshed["result"]["action_summary"]["providers"]["workbuddy"]["nickname"],
        "Example User"
    );
    assert_eq!(
        fixture.calls(),
        vec!["/control/status", "/control/status?refresh=1"]
    );

    let observed = server.ipc(&cookie, "snapshot", json!({})).await;
    let snapshot = &observed["result"]["snapshot"];
    let row = &snapshot["domains"]["providers_models"]["providers"][0];
    assert_eq!(row["auth_status"], "signed_in");
    assert_eq!(row["auth_configured"], true);
    assert_eq!(row["auth_observed"]["state"], "signed-in");
    assert_eq!(row["auth_observed"]["nickname"], "Example User");
    assert_eq!(row["auth_observed"]["credits"]["total"], 42);
    assert!(row["auth_observed_seconds_ago"].is_number());
    let compact = &snapshot["providers_models"]["providers"][0];
    assert_eq!(compact["auth_observed"]["nickname"], "Example User");
    assert!(compact["auth_observed_seconds_ago"].is_number());
    let observed_at = row["auth_observed"]["observed_at"].clone();

    fixture.set_state("signed-out");
    let remembered = server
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
    assert_eq!(remembered["ok"], true, "{remembered}");
    assert_eq!(remembered["result"]["revision"], 1, "{remembered}");
    assert_eq!(remembered["result"]["action_summary"]["remembered"], true);
    assert_eq!(
        remembered["result"]["action_summary"]["providers"]["workbuddy"]["nickname"],
        "Example User"
    );
    assert_eq!(
        remembered["result"]["action_summary"]["providers"]["workbuddy"]["observed_at"],
        observed_at
    );
    assert_eq!(fixture.calls().len(), 2);

    let signed_out = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"workbuddy_status",
                    "payload":{"refresh":true}
                }
            }),
        )
        .await;
    assert_eq!(signed_out["ok"], true, "{signed_out}");
    assert_eq!(signed_out["result"]["revision"], 2, "{signed_out}");
    assert_eq!(fixture.calls().len(), 3);
    let signed_out_snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let row =
        &signed_out_snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(row["auth_status"], "signed_out");
    assert_eq!(row["auth_configured"], false);
    assert_eq!(row["auth_observed"]["state"], "signed-out");
    assert_eq!(
        row["auth_observed"]["credits"]["total"], 42,
        "a live read that omits credits preserves the last stated balance"
    );

    let repeated = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":2,
                "action":{
                    "domain":"providers_models",
                    "type":"workbuddy_status",
                    "payload":{"refresh":true}
                }
            }),
        )
        .await;
    assert_eq!(repeated["ok"], true, "{repeated}");
    assert_eq!(repeated["result"]["revision"], 2, "{repeated}");
    assert_eq!(fixture.calls().len(), 4);

    fs::write(
        server.dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_SERVICE_ACCOUNT_RECHECK_SECONDS=0\n",
    )
    .unwrap();
    let window_zero = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":2,
                "action":{
                    "domain":"providers_models",
                    "type":"workbuddy_status",
                    "payload":{"refresh":false}
                }
            }),
        )
        .await;
    assert_eq!(window_zero["ok"], true, "{window_zero}");
    assert!(
        window_zero["result"]["action_summary"]
            .get("remembered")
            .is_none(),
        "a zero window must bypass the remembered-answer path: {window_zero}"
    );

    let edited = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.patch",
                    "payload":{
                        "provider_id":"WorkBuddy QA",
                        "provider":{"enabled":false}
                    }
                }
            }),
        )
        .await;
    assert_eq!(
        edited["ok"], true,
        "a settings edit carrying a revision from before observation bumps must apply: {edited}"
    );
    let stale = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.patch",
                    "payload":{
                        "provider_id":"WorkBuddy QA",
                        "provider":{"enabled":true}
                    }
                }
            }),
        )
        .await;
    assert_eq!(stale["error"]["code"], "revision_conflict", "{stale}");
}

#[tokio::test]
async fn workbuddy_selected_catalog_create_resolves_public_name_and_imports_only_picks() {
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    let server =
        fixture.start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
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
                    "payload":{
                        "kind":"workbuddy_login",
                        "name":"Picked WorkBuddy",
                        "models":["GLM-5.3"]
                    }
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(
        created["result"]["action_summary"]["auth_status"],
        "signed_in"
    );
    assert_eq!(fixture.calls(), vec!["/control/models?provider=workbuddy"]);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_status"], "signed_in");
    assert_eq!(provider["models"].as_array().unwrap().len(), 1);
    assert_eq!(provider["models"][0]["model_name"], "glm-5.3");
    assert_eq!(provider["models"][0]["upstream_model"], "glm-5.3");
    assert_eq!(provider["models"][0]["upstream_context_window"], 1_000_000);
    assert_eq!(provider["models"][0]["upstream_url_surface"], "openai/chat");
    assert_eq!(provider["models"][0]["upstream_protocol_mode"], "fixed");
    assert_eq!(provider["models"][0]["order"], 0);
}

#[tokio::test]
async fn workbuddy_signed_out_catalog_create_refuses_while_explicit_empty_creation_observes() {
    let fixture = WorkBuddyFixture::new("signed-out", core_workbuddy_catalog());
    let server =
        fixture.start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
    let cookie = server.login_cookie().await;

    let refused = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.add",
                    "payload":{"kind":"workbuddy_login"}
                }
            }),
        )
        .await;
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "domain_error");
    assert_eq!(
        refused["error"]["message"],
        "Sign in to WorkBuddy before adding this account"
    );
    let before = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        before["result"]["snapshot"]["domains"]["providers_models"]["providers"],
        json!([])
    );

    let created = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"service_provider.add",
                    "payload":{
                        "kind":"workbuddy_login",
                        "name":"Signed Out WorkBuddy",
                        "models":[]
                    }
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(
        created["result"]["action_summary"]["auth_status"],
        "signed_out"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_status"], "signed_out");
    assert_eq!(provider["auth_configured"], false);
    assert_eq!(provider["auth_observed"]["state"], "signed-out");
    assert!(provider["models"].as_array().unwrap().is_empty());
    assert_eq!(
        fixture.calls(),
        vec![
            "/control/models?provider=workbuddy&refresh=1",
            "/control/status"
        ]
    );
}

#[tokio::test]
async fn workbuddy_models_live_read_updates_observation_and_revision() {
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    let server =
        fixture.start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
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
                    "payload":{
                        "kind":"workbuddy_login",
                        "name":"WorkBuddy Models",
                        "models":[{
                            "name":"glm-5.3",
                            "upstream_model":"glm-5.3",
                            "enabled":true,
                            "order":0
                        }]
                    }
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(created["result"]["revision"], 1, "{created}");
    assert_eq!(fixture.calls(), vec!["/control/status"]);
    let before = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        before["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"][0]["upstream_context_window"],
        Value::Null
    );

    let models = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"workbuddy_models",
                    "payload":{"provider":"workbuddy","refresh":true}
                }
            }),
        )
        .await;
    assert_eq!(models["ok"], true, "{models}");
    assert_eq!(models["result"]["revision"], 1, "{models}");
    assert_eq!(models["result"]["action_summary"]["available"], true);
    assert_eq!(
        models["result"]["action_summary"]["models"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(fixture.calls().len(), 2);
    assert!(fixture.calls()[1].starts_with("/control/models?provider=workbuddy"));
    assert!(fixture.calls()[1].contains("refresh=1"));
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_status"], "signed_in");
    assert_eq!(provider["auth_observed"]["nickname"], "Example User");
    assert_eq!(provider["models"][0]["upstream_context_window"], 1_000_000);

    let cached = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"workbuddy_models",
                    "payload":{"provider":"workbuddy"}
                }
            }),
        )
        .await;
    assert_eq!(cached["ok"], true, "{cached}");
    assert_eq!(cached["result"]["revision"], 1, "{cached}");
    assert_eq!(
        fixture.calls().len(),
        2,
        "a catalog read inside the worker cache window must not reach upstream"
    );

    fixture.set_state("signed-out");
    let signed_out = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"workbuddy_models",
                    "payload":{"provider":"workbuddy","refresh":true}
                }
            }),
        )
        .await;
    assert_eq!(signed_out["ok"], true, "{signed_out}");
    assert_eq!(signed_out["result"]["revision"], 2, "{signed_out}");
    assert_eq!(signed_out["result"]["action_summary"]["available"], false);
    assert_eq!(fixture.calls().len(), 3);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_status"], "signed_out");
    assert_eq!(provider["auth_configured"], false);
}

#[tokio::test]
async fn workbuddy_models_publish_context_and_expanded_reasoning_to_the_shared_cache() {
    let fixture = WorkBuddyFixture::new(
        "signed-in",
        json!([{
            "id": "hy4flash",
            "publicName": "Hy4Flash",
            "contextWindow": 200_000,
            "reasoning": {
                "supportedEfforts": ["high"],
                "defaultEffort": "high",
                "canDisableThinking": true
            }
        }]),
    );
    let server =
        fixture.start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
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
                    "payload":{
                        "kind":"workbuddy_login",
                        "name":"WorkBuddy Reasoning"
                    }
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    let cache_path = server.dir.path().join("model-contexts.json");
    let imported_cache: Value =
        serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
    assert_eq!(imported_cache["stated_windows"]["hy4flash"], 200_000);
    assert_eq!(
        imported_cache["stated_reasoning"]["hy4flash"]["supported_reasoning_levels"],
        json!(["none", "low", "medium", "high", "xhigh", "max"])
    );
    fs::remove_file(&cache_path).unwrap();
    let models = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":created["result"]["revision"],
                "action":{
                    "domain":"providers_models",
                    "type":"workbuddy_models",
                    "payload":{"provider":"workbuddy","refresh":true}
                }
            }),
        )
        .await;
    assert_eq!(models["ok"], true, "{models}");
    let cache: Value = serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
    assert_eq!(cache["stated_windows"]["hy4flash"], 200_000);
    assert_eq!(
        cache["stated_reasoning"]["hy4flash"],
        json!({
            "reasoning": true,
            "supported_reasoning_levels": ["none", "low", "medium", "high", "xhigh", "max"],
            "default_reasoning_level": "high"
        })
    );
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":models["result"]["revision"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let listing: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = listing["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "hy4flash")
        .unwrap_or_else(|| panic!("hy4flash missing from {listing}"));
    assert_eq!(
        row["supported_efforts"],
        json!(["off", "low", "medium", "high", "xhigh", "max"])
    );
    assert_eq!(row["default_reasoning_level"], "high");
}

#[tokio::test]
async fn workbuddy_routes_added_later_inherit_the_account_route_without_rewriting_protocol_choice()
{
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    let server =
        fixture.start("general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n");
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
                    "payload":{
                        "kind":"workbuddy_login",
                        "name":"WorkBuddy Routes",
                        "models":[{
                            "name":"first",
                            "upstream_model":"first",
                            "enabled":true,
                            "order":0
                        }]
                    }
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    let first_id = provider["models"][0]["id"].as_str().unwrap().to_owned();
    let key_id = provider["models"][0]["provider_key_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(provider["models"][0]["api_key_name"], "workbuddy-local");
    assert_eq!(provider["models"][0]["upstream_url_surface"], "openai/chat");
    assert_eq!(provider["models"][0]["upstream_protocol_mode"], "fixed");

    let patched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"providers_models",
                    "type":"model.patch",
                    "payload":{
                        "provider_id":"WorkBuddy Routes",
                        "model_id":first_id,
                        "patch":{"upstream_protocol_mode":"fallback"}
                    }
                }
            }),
        )
        .await;
    assert_eq!(patched["ok"], true, "{patched}");
    let added = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":2,
                "action":{
                    "domain":"providers_models",
                    "type":"model.add",
                    "payload":{
                        "provider_id":"WorkBuddy Routes",
                        "model":{"name":"extra","upstream_model":"extra"}
                    }
                }
            }),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let models =
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"]
            .as_array()
            .unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["upstream_protocol_mode"], "fallback");
    assert_eq!(models[1]["upstream_protocol_mode"], "fixed");
    assert_eq!(models[1]["upstream_url_surface"], "openai/chat");
    assert_eq!(models[1]["api_key_name"], "workbuddy-local");
    assert_eq!(models[1]["provider_key_id"], key_id);
    assert_eq!(fixture.calls(), vec!["/control/status"]);
}

#[tokio::test]
async fn unstaged_workbuddy_explicit_empty_create_reports_unsupported_without_a_worker() {
    let root = tempfile::tempdir().unwrap();
    let missing_stage = root.path().join("missing-stage");
    let server = Server::start_with_env(
        "general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n",
        &[(
            "YOUNG_ROUTER_WORKBUDDY_DIR".into(),
            missing_stage.to_string_lossy().into_owned(),
        )],
    );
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
                    "payload":{"kind":"workbuddy_login","models":[]}
                }
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(
        created["result"]["action_summary"]["auth_status"],
        "unsupported"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_status"], "unsupported");
    assert_eq!(provider["auth_configured"], false);
    assert_eq!(provider["auth_observed"], json!({}));
    assert_eq!(provider["auth_observed_seconds_ago"], Value::Null);
}
