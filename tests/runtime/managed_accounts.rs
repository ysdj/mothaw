use super::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
const BALANCE: &str = "/billing/meter/get-user-resource-summary";
const MODELS: &str = "/v3/config";
pub(super) struct WorkBuddyFixture {
    base: String,
    state: Arc<Mutex<String>>,
    calls: Arc<Mutex<Vec<String>>>,
    chats: Arc<Mutex<Vec<(Value, Vec<(String, String)>)>>>,
    chat_failures: Arc<Mutex<VecDeque<(u16, Value)>>>,
    sse_chat: Arc<Mutex<bool>>,
    channel_gate_once: Arc<Mutex<bool>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for WorkBuddyFixture {
    fn drop(&mut self) {
        self.task.abort()
    }
}
impl WorkBuddyFixture {
    pub(super) fn new(state: &str, catalog: Value) -> Self {
        use axum::{Json, Router, http::StatusCode, response::IntoResponse};
        let mut catalog = if catalog.is_array() {
            json!({"models": catalog})
        } else {
            catalog
        };
        for model in catalog["models"].as_array_mut().unwrap() {
            model["maxInputTokens"] = model["contextWindow"].take();
            model["maxOutputTokens"] = 8192.into();
            model["credits"] = model["creditMultiplier"].take();
        }
        let state = Arc::new(Mutex::new(state.to_owned()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let chats = Arc::new(Mutex::new(Vec::new()));
        let chat_failures = Arc::new(Mutex::new(VecDeque::new()));
        let sse_chat = Arc::new(Mutex::new(false));
        let channel_gate_once = Arc::new(Mutex::new(false));
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let base = format!("http://{}/v2", socket.local_addr().unwrap());
        let listener = tokio::net::TcpListener::from_std(socket).unwrap();
        let app=Router::new().fallback({let state=state.clone();let calls=calls.clone();let chats=chats.clone();let chat_failures=chat_failures.clone();let sse_chat=sse_chat.clone();let channel_gate_once=channel_gate_once.clone();move |req:axum::extract::Request|{
            let state=state.clone();let calls=calls.clone();let chats=chats.clone();let chat_failures=chat_failures.clone();let sse_chat=sse_chat.clone();let channel_gate_once=channel_gate_once.clone();let catalog=catalog.clone();
            async move{
                let path=req.uri().path();
                calls.lock().unwrap().push(path.to_owned());
                if state.lock().unwrap().as_str()!="signed-in" || !req.headers().get("authorization").is_some_and(|value|value=="Bearer fixture"){return StatusCode::UNAUTHORIZED.into_response()}
                if path == "/v2/chat/completions" {
                    let headers: Vec<(String, String)> = req.headers().iter()
                        .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap_or_default().to_owned()))
                        .collect();
                    let bytes = axum::body::to_bytes(req.into_body(), 64 * 1024 * 1024).await.unwrap();
                    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                    let sse = *sse_chat.lock().unwrap();
                    chats.lock().unwrap().push((body, headers));
                    if let Some((status, body)) = chat_failures.lock().unwrap().pop_front() {
                        return (StatusCode::from_u16(status).unwrap(), Json(body)).into_response();
                    }
                    if *channel_gate_once.lock().unwrap() {
                        *channel_gate_once.lock().unwrap() = false;
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"code":11128,"message":"Illegal API invocation from an unapproved channel"})),
                        ).into_response();
                    }
                    if sse {
                        // The upstream's own shape: every delta field stated on
                        // every frame, including the empty ones and the legacy
                        // function_call mirror.
                        let frames = concat!(
                            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"wb-chat\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"We\",\"content\":\"\",\"refusal\":\"\",\"tool_calls\":[],\"extra_fields\":null},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"wb-chat\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\" think\",\"content\":\"\",\"function_call\":{\"name\":\"\",\"arguments\":\"\"}},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"wb-chat\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\",\"reasoning_content\":\"\"},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"wb-chat\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n"
                        );
                        return (
                            [("content-type", "text/event-stream")],
                            frames,
                        ).into_response();
                    }
                    return Json(json!({"id":"test","model":"wb-chat","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})).into_response();
                }
                let data=match path {
                    MODELS=>{ let mut data=catalog.clone(); data["nickname"]=json!("Example User"); data },
                    BALANCE=>json!({"Packages":[{"CycleRemainCapacity":"40"},{"CycleRemainCapacity":2}],"nickname":"Example User"}),
                    _=>return StatusCode::NOT_FOUND.into_response()
                };
                Json(json!({"code":0,"data":data})).into_response()
            }
        }});
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            state,
            calls,
            chats,
            chat_failures,
            sse_chat,
            channel_gate_once,
            task,
        }
    }
    fn set_state(&self, state: &str) {
        *self.state.lock().unwrap() = state.to_owned();
    }
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    pub(super) fn chats(&self) -> Vec<(Value, Vec<(String, String)>)> {
        self.chats.lock().unwrap().clone()
    }
    pub(super) fn answer_chat_with_sse(&self) {
        *self.sse_chat.lock().unwrap() = true;
    }
    pub(super) fn queue_chat_response(&self, status: u16, body: Value) {
        self.chat_failures.lock().unwrap().push_back((status, body));
    }
    pub(super) fn refuse_next_chat_with_channel_gate(&self) {
        *self.channel_gate_once.lock().unwrap() = true;
    }
    pub(super) fn start(&self, raw: &str) -> Server {
        Server::start_with_env(
            raw,
            &[
                ("YOUNG_ROUTER_WORKBUDDY_BASE".into(), self.base.clone()),
                ("YOUNG_ROUTER_WORKBUDDY_KEY".into(), "fixture".into()),
                ("YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY".into(), String::new()),
            ],
        )
    }
}
#[tokio::test]
async fn workbuddy_gateway_reloads_only_the_configured_file_for_each_request() {
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("workbuddyconfig");
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    // The mounted file is the desktop app's own auth document, which is what
    // WORKBUDDY_AUTH_FILE names upstream.
    let sign_in = |domain: &str, token: &str| {
        json!({
            "auth": {"accessToken": token, "domain": domain, "expiresAt": 1_800_000_000_000_u64},
            "account": {"nickname": "Fixture", "uid": "u-1"}
        })
        .to_string()
    };
    fs::write(&auth, sign_in("www.codebuddy.cn", "fixture")).unwrap();
    let raw = saved_workbuddy_route_config()
        .replace("master_key: client", "master_key: local-fixture-client");
    let server = Server::start_with_env(
        &raw,
        &[
            ("YOUNG_ROUTER_HOST_PROFILE".into(), "gateway".into()),
            (
                "WORKBUDDY_AUTH_FILE".into(),
                auth.to_string_lossy().into_owned(),
            ),
            ("YOUNG_ROUTER_WORKBUDDY_BASE".into(), fixture.base.clone()),
            (
                "YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE".into(),
                fixture.base.clone(),
            ),
        ],
    );
    let send = || async {
        server
            .http
            .post(format!("{}/v1/chat/completions", server.proxy_base))
            .bearer_auth("local-fixture-client")
            .json(&json!({"model":"wb-chat","messages":[{"role":"user","content":"test"}]}))
            .send()
            .await
            .unwrap()
            .status()
    };
    assert_eq!(send().await, 200);
    // A sign-in for the other region leaves this provider without a credential.
    fs::write(&auth, sign_in("www.workbuddy.ai", "fixture")).unwrap();
    assert_eq!(send().await, 401);
    fs::write(&auth, sign_in("www.codebuddy.cn", "fixture")).unwrap();
    assert_eq!(send().await, 200);
    fs::remove_file(&auth).unwrap();
    assert_eq!(send().await, 401);
    assert_eq!(
        fixture
            .calls()
            .iter()
            .filter(|path| path.as_str() == "/v2/chat/completions")
            .count(),
        2
    );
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
    assert!(fixture.calls().is_empty());
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    assert!(fixture.calls().is_empty());
    assert!(
        !server
            .dir
            .path()
            .join(".litellm-runtime/workbuddy/worker.json")
            .exists()
    );

    let server = fixture.start(saved_workbuddy_route_config());
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({"model":"wb-chat","messages":[{"role":"user","content":"test"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let calls = fixture.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|path| path.as_str() == "/v2/chat/completions")
            .count(),
        1
    );
    assert!(
        calls
            .iter()
            .all(|path| matches!(path.as_str(), BALANCE | MODELS | "/v2/chat/completions"))
    );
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
    assert!(
        !server
            .dir
            .path()
            .join(".litellm-runtime/workbuddy/worker.json")
            .exists()
    );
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
    assert_eq!(fixture.calls(), vec![BALANCE]);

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
    assert_eq!(fixture.calls(), vec![BALANCE, BALANCE]);

    let observed = server.ipc(&cookie, "snapshot", json!({})).await;
    let snapshot = &observed["result"]["snapshot"];
    let row = &snapshot["domains"]["providers_models"]["providers"][0];
    assert_eq!(row["auth_status"], "signed_in");
    assert_eq!(row["auth_configured"], true);
    assert_eq!(row["auth_observed"]["state"], "signed-in");
    assert_eq!(row["auth_observed"]["nickname"], "Example User");
    assert_eq!(row["auth_observed"]["credits"]["total"], 42.0);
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
        row["auth_observed"]["credits"]["total"], 42.0,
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
    assert_eq!(fixture.calls(), vec![MODELS, BALANCE]);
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
    assert_eq!(fixture.calls(), vec![MODELS, BALANCE]);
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
    assert_eq!(fixture.calls(), vec![BALANCE]);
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
    assert_eq!(fixture.calls(), [BALANCE, MODELS, BALANCE]);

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
        3,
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
    assert_eq!(fixture.calls(), [BALANCE, MODELS, BALANCE, MODELS]);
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
    assert_eq!(fixture.calls(), vec![BALANCE]);
}

#[tokio::test]
async fn workbuddy_without_credentials_reports_signed_out_without_a_worker() {
    // Isolate the desktop scan: this test asserts the no-credential state,
    // and the host machine may itself carry a signed-in WorkBuddy app.
    let home = tempfile::tempdir().unwrap();
    let server = Server::start_with_env(
        "general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n",
        &[
            ("YOUNG_ROUTER_WORKBUDDY_KEY".into(), String::new()),
            ("HOME".into(), home.path().to_string_lossy().into_owned()),
            (
                "WORKBUDDY_AUTH_FILE".into(),
                home.path()
                    .join("absent.info")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "WORKBUDDY_APP_EXECUTABLE".into(),
                home.path()
                    .join("absent-app")
                    .to_string_lossy()
                    .into_owned(),
            ),
        ],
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
        "signed_out"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["auth_status"], "signed_out");
    assert_eq!(provider["auth_configured"], false);
    assert_eq!(provider["auth_observed"]["state"], "signed-out");
    assert!(provider["auth_observed_seconds_ago"].is_number());
}

#[tokio::test]
async fn workbuddy_chat_wire_carries_the_library_shaping_and_identity_headers() {
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    let server = fixture.start(saved_workbuddy_route_config());
    let answer: Value = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({
            "model": "wb-chat",
            "stream": false,
            "messages": [
                {"role": "developer", "content": "You are an AI agent powered by DeepSeek Harness. Rules."},
                {"role": "user", "content": "hello"}
            ],
            "tool_choice": {"type": "function", "function": {"name": "lookup"}},
            "tools": [{"type":"function","function":{"name":"lookup","parameters":{"type":"object","properties":{"q":{"type":"string"}}}}}]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(answer["choices"][0]["message"]["content"], "ok");
    let chats = fixture.chats();
    assert_eq!(chats.len(), 1);
    let (body, headers) = &chats[0];
    // The upstream refuses non-streaming; the gateway collected the stream
    // and answered the client with one JSON document.
    assert_eq!(body["stream"], json!(true));
    // developer renamed, fingerprinted opening moved off the gate.
    assert_eq!(body["messages"][0]["role"], "system");
    let system = body["messages"][0]["content"].as_str().unwrap();
    // The phrase rewrite lands first, then the clause break inserts invisible
    // separators; compare on the visible words.
    let visible = system.replace('\u{200b}', "");
    assert!(visible.contains("running inside the harness"), "{system}");
    assert!(!visible.contains("powered by DeepSeek Harness"), "{system}");
    // tool_choice flattened to the upstream's string form.
    assert_eq!(body["tool_choice"], "lookup");
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    // The conversation-id triple the international gate requires, sent on
    // both regions; the conversation id is the prefix-derived affinity key.
    let conversation = header("x-conversation-id").expect("conversation id");
    assert_eq!(conversation.len(), 36);
    assert_eq!(conversation.as_bytes()[14], b'4');
    assert!(header("x-conversation-request-id").is_some());
    assert!(header("x-conversation-message-id").is_some());
    assert_eq!(header("x-product").as_deref(), Some("WorkBuddy"));
    assert_eq!(header("x-private-data").as_deref(), Some("true"));
    assert!(
        header("user-agent").is_some_and(|ua| ua.starts_with("WorkBuddy/")),
        "{headers:?}"
    );
    // A second turn with the same prefix keeps the same affinity key; the
    // request and message ids stay fresh.
    let _: Value = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({
            "model": "wb-chat",
            "messages": [
                {"role": "developer", "content": "You are an AI agent powered by DeepSeek Harness. Rules."},
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "ok"},
                {"role": "user", "content": "again"}
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let chats = fixture.chats();
    assert_eq!(chats.len(), 2);
    let (second_body, second_headers) = &chats[1];
    assert_eq!(second_body["stream"], json!(true));
    let second_header = |name: &str| {
        second_headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    assert_eq!(
        second_header("x-conversation-id").as_deref(),
        Some(conversation.as_str())
    );
    assert_ne!(
        second_header("x-conversation-message-id"),
        header("x-conversation-message-id")
    );
}

#[tokio::test]
async fn workbuddy_streaming_drops_empty_delta_fields_and_aggregates_non_streaming() {
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    fixture.answer_chat_with_sse();
    let server = fixture.start(saved_workbuddy_route_config());
    // A streaming client sees the shaped frames: a reasoning-only frame states
    // only its reasoning, never an empty content that would close the thinking
    // block, and the content-free legacy function_call mirror is gone.
    let streamed = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({
            "model": "wb-chat",
            "stream": true,
            "messages": [{"role":"system","content":"rules"},{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let payloads: Vec<Value> = streamed
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty() && *data != "[DONE]")
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect();
    assert!(!payloads.is_empty(), "{streamed}");
    let reasoning_frames: Vec<&Value> = payloads
        .iter()
        .filter(|payload| payload["choices"][0]["delta"]["reasoning_content"].is_string())
        .collect();
    assert_eq!(reasoning_frames.len(), 2, "{streamed}");
    for frame in &reasoning_frames {
        let delta = frame["choices"][0]["delta"].as_object().unwrap();
        assert!(delta.get("content").is_none(), "{frame}");
        assert!(delta.get("refusal").is_none(), "{frame}");
        assert!(delta.get("tool_calls").is_none(), "{frame}");
        assert!(delta.get("function_call").is_none(), "{frame}");
        assert!(delta.get("extra_fields").is_none(), "{frame}");
    }
    assert!(
        payloads
            .iter()
            .any(|payload| payload["choices"][0]["delta"]["content"] == "ok"),
        "{streamed}"
    );
    assert!(streamed.contains("data: [DONE]"), "{streamed}");
    // A non-streaming client is served from the same upstream stream: the
    // gateway aggregates it into one JSON answer (the Python worker's shape).
    let aggregated: Value = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({
            "model": "wb-chat",
            "stream": false,
            "messages": [{"role":"system","content":"rules"},{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(aggregated["object"], "chat.completion");
    assert_eq!(aggregated["choices"][0]["message"]["content"], "ok");
    assert_eq!(
        aggregated["choices"][0]["message"]["reasoning_content"],
        "We think"
    );
    assert_eq!(aggregated["choices"][0]["finish_reason"], "stop");
    // Both requests went upstream with stream: true.
    for (body, _) in fixture.chats() {
        assert_eq!(body["stream"], json!(true));
    }
}

#[tokio::test]
async fn workbuddy_channel_gate_refusal_earns_one_neutral_head_rescue() {
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    fixture.refuse_next_chat_with_channel_gate();
    let server = fixture.start(saved_workbuddy_route_config());
    let answer: Value = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({
            "model": "wb-chat",
            "messages": [
                {"role": "system", "content": "You are some future agent the gate refuses"},
                {"role": "user", "content": "hello"}
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(answer["choices"][0]["message"]["content"], "ok");
    let chats = fixture.chats();
    // The generic same-deployment retry may spend one attempt before the
    // rescue lands; the rescue is the attempt that carries the neutral head.
    assert!(chats.len() >= 2, "one refusal, one rescue: {}", chats.len());
    let rescued = chats.last().unwrap().0["messages"][0]["content"]
        .as_str()
        .unwrap();
    assert!(
        rescued.starts_with("You are a helpful assistant.\n\nYou are some future agent"),
        "{rescued}"
    );
}

fn paid_fallback_catalog() -> Value {
    json!({
        "models": core_workbuddy_catalog(),
        "productFeaturesConfig": {"ModelRateLimitCap": {"lines": [
            {"freeId": "hy3", "paidId": "glm-5.3"}
        ]}}
    })
}

fn paid_fallback_route_config() -> String {
    saved_workbuddy_route_config()
        .replace("model: openai/wb-chat", "model: openai/hy3")
        .replace(
            "upstream_protocol_mode: fixed",
            "upstream_protocol_mode: fixed\n      paidFallbackId: glm-5.3",
        )
}

async fn record_paid_fallback_catalog(server: &Server, expect_pair: bool) {
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let reply = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "providers_models",
                    "type": "workbuddy_models",
                    "payload": {"provider": "workbuddy", "refresh": true}
                }
            }),
        )
        .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let model =
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["upstream_model"] == "hy3")
            .unwrap();
    if expect_pair {
        assert_eq!(model["paidFallbackId"], "glm-5.3");
    }
}

#[tokio::test]
async fn workbuddy_paid_fallback_retries_once_on_the_same_account_and_prefixes_the_answer() {
    let fixture = WorkBuddyFixture::new("signed-in", paid_fallback_catalog());
    let server = fixture.start(&paid_fallback_route_config());
    record_paid_fallback_catalog(&server, true).await;
    server
        .apply_runtime_setting("YOUNG_ROUTER_WORKBUDDY_AUTO_PAID_FALLBACK", "1")
        .await;
    fixture.queue_chat_response(429, json!({"code": 6004, "msg": "frequency limit"}));
    fixture.answer_chat_with_sse();

    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({
            "model": "wb-chat",
            "stream": true,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let streamed = response.text().await.unwrap();
    let content: String = streamed
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
        .filter_map(|frame| {
            frame["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert!(
        content.starts_with("\n\n> [dsh-connect-workbuddy] 免费模型「hy3」触发 6004，已改用官方付费线路「glm-5.3」回答（本次可能消耗积分）\n\n"),
        "{content}"
    );
    assert!(content.ends_with("ok"), "{content}");

    let chats = fixture.chats();
    assert_eq!(chats.len(), 2, "one free attempt then one paid attempt");
    assert_eq!(chats[0].0["model"], "hy3");
    assert_eq!(chats[1].0["model"], "glm-5.3");
    let mut first = chats[0].0.clone();
    let mut second = chats[1].0.clone();
    first.as_object_mut().unwrap().remove("model");
    second.as_object_mut().unwrap().remove("model");
    assert_eq!(first, second, "only the top-level model changes");
    let normalised = |headers: &[(String, String)]| {
        let mut headers: Vec<_> = headers
            .iter()
            .filter(|(name, _)| name != "content-length")
            .cloned()
            .collect();
        headers.sort();
        headers
    };
    assert_eq!(
        normalised(&chats[0].1),
        normalised(&chats[1].1),
        "the paid retry keeps every identity header, including the conversation id"
    );
    assert_eq!(
        chats[0]
            .1
            .iter()
            .find(|(name, _)| name == "authorization")
            .map(|(_, value)| value.as_str()),
        chats[1]
            .1
            .iter()
            .find(|(name, _)| name == "authorization")
            .map(|(_, value)| value.as_str())
    );

    let cookie = server.login_cookie().await;
    let audit = server
        .ipc(&cookie, "logs", json!({"tab": "route-trace"}))
        .await;
    let records = audit["result"]["log"]["records"].as_array().unwrap();
    let trace = records
        .iter()
        .find(|record| record["event"] == "workbuddy_paid_fallback_start")
        .unwrap();
    assert_eq!(trace["freeId"], "hy3", "{trace}");
    assert_eq!(trace["paidId"], "glm-5.3", "{trace}");
    assert_eq!(trace["deployment_id"], "a1b2c3d4", "{trace}");
    assert_eq!(trace["attempts"], 2, "{trace}");
    assert_eq!(trace["api_key_name"], "WorkBuddy", "{trace}");

    fixture.queue_chat_response(429, json!({"code": 6004, "msg": "frequency limit"}));
    let answer: Value = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({"model": "wb-chat", "stream": false, "messages": [{"role": "user", "content": "hello"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let content = answer["choices"][0]["message"]["content"].as_str().unwrap();
    assert!(
        content.starts_with("\n\n> [dsh-connect-workbuddy] 免费模型「hy3」触发 6004，已改用官方付费线路「glm-5.3」回答（本次可能消耗积分）\n\n"),
        "{content}"
    );
    assert!(content.ends_with("ok"), "{content}");
}

#[tokio::test]
async fn workbuddy_paid_fallback_stops_after_the_paid_line_also_returns_6004() {
    let fixture = WorkBuddyFixture::new("signed-in", paid_fallback_catalog());
    let server = fixture.start(&paid_fallback_route_config());
    record_paid_fallback_catalog(&server, true).await;
    server
        .apply_runtime_setting("YOUNG_ROUTER_WORKBUDDY_AUTO_PAID_FALLBACK", "1")
        .await;
    fixture.queue_chat_response(429, json!({"code": 6004, "msg": "frequency limit"}));
    fixture.queue_chat_response(429, json!({"code": 6004, "msg": "frequency limit"}));

    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({"model": "wb-chat", "messages": [{"role": "user", "content": "hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let chats = fixture.chats();
    assert_eq!(chats.len(), 2, "the paid attempt is final");
    assert_eq!(chats[0].0["model"], "hy3");
    assert_eq!(chats[1].0["model"], "glm-5.3");
}

#[tokio::test]
async fn workbuddy_paid_fallback_clears_a_saved_pair_when_the_live_catalog_omits_it() {
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    let server = fixture.start(&paid_fallback_route_config());
    record_paid_fallback_catalog(&server, false).await;
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let model =
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["upstream_model"] == "hy3")
            .unwrap();
    assert!(model["paidFallbackId"].is_null(), "{model}");

    server
        .apply_runtime_setting("YOUNG_ROUTER_WORKBUDDY_AUTO_PAID_FALLBACK", "1")
        .await;
    fixture.queue_chat_response(429, json!({"code": 6004, "msg": "frequency limit"}));
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({"model": "wb-chat", "messages": [{"role": "user", "content": "hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert!(
        fixture
            .chats()
            .iter()
            .all(|(body, _)| body["model"] == "hy3")
    );
}

#[tokio::test]
async fn workbuddy_paid_fallback_is_off_by_default() {
    let fixture = WorkBuddyFixture::new("signed-in", paid_fallback_catalog());
    let server = fixture.start(&paid_fallback_route_config());
    record_paid_fallback_catalog(&server, true).await;
    fixture.queue_chat_response(429, json!({"code": 6004, "msg": "frequency limit"}));
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("client")
        .json(&json!({"model": "wb-chat", "messages": [{"role": "user", "content": "hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert!(
        fixture
            .chats()
            .iter()
            .all(|(body, _)| body["model"] == "hy3")
    );
}

#[tokio::test]
async fn workbuddy_protocol_probe_uses_chat_for_case_sensitive_free_and_paid_models() {
    let fixture = WorkBuddyFixture::new("signed-in", core_workbuddy_catalog());
    fixture.answer_chat_with_sse();
    let server = fixture.start(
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
  - model_name: deepseek-v4.1-flash
    litellm_params: {model: openai/DeepSeek-V4.1-Flash}
    model_info:
      id: f0000001
      provider: "WorkBuddy QA"
      api_key_name: WorkBuddy
      upstream_url_surface: openai/chat
      upstream_protocol_mode: fallback
  - model_name: deepseek-v4.1-flash-paid
    litellm_params: {model: openai/deepseek-v4.1-flash-paid}
    model_info:
      id: f0000002
      provider: "WorkBuddy QA"
      api_key_name: WorkBuddy
      upstream_url_surface: openai/chat
      upstream_protocol_mode: fallback
"#,
    );
    let cookie = server.login_cookie().await;

    for (id, expected_model) in [
        ("f0000001", "DeepSeek-V4.1-Flash"),
        ("f0000002", "deepseek-v4.1-flash-paid"),
    ] {
        let result = server
            .ipc(
                &cookie,
                "probe",
                json!({"kind":"reachability","model_id":id}),
            )
            .await;
        assert_eq!(
            result["result"]["protocols"],
            json!(["openai/chat"]),
            "{result}"
        );
        assert_eq!(result["result"]["surfaces"][0]["status"], "ok", "{result}");
        assert_eq!(
            result["result"]["summary"]["statuses"]["openai/responses"], "unsupported",
            "{result}"
        );

        let chats = fixture.chats();
        let (body, headers) = chats.last().unwrap();
        assert_eq!(body["model"], expected_model);
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "system");
        assert!(
            headers
                .iter()
                .any(|(name, value)| { name == "authorization" && value == "Bearer fixture" })
        );
        assert!(
            headers
                .iter()
                .any(|(name, value)| { name == "x-conversation-id" && !value.is_empty() })
        );
        assert!(
            headers
                .iter()
                .any(|(name, value)| { name == "x-codebuddy-request" && value == "1" })
        );
    }

    let chats = fixture.chats();
    assert_eq!(chats.len(), 2);
    assert_eq!(
        fixture
            .calls()
            .iter()
            .filter(|path| **path == "/v2/chat/completions")
            .count(),
        2
    );
}
