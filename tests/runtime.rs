#[path = "runtime/anthropic_dsml.rs"]
mod anthropic_dsml;
#[path = "runtime/antigravity.rs"]
mod antigravity;
#[path = "runtime/assistant_task_sharing.rs"]
mod assistant_task_sharing;
#[path = "runtime/audio.rs"]
mod audio;
#[path = "runtime/audio_generation.rs"]
mod audio_generation;
#[path = "runtime/auth_headers.rs"]
mod auth_headers;
#[path = "runtime/auto_stream.rs"]
mod auto_stream;
#[path = "runtime/balance.rs"]
mod balance;
#[path = "runtime/browser_compat.rs"]
mod browser_compat;
#[path = "runtime/cache_routing.rs"]
mod cache_routing;
#[path = "runtime/capability_state.rs"]
mod capability_state;
#[path = "runtime/chat_routing.rs"]
mod chat_routing;
#[path = "runtime/client_import.rs"]
mod client_import;
#[path = "runtime/client_model_sync.rs"]
mod client_model_sync;
#[path = "runtime/codex_contract.rs"]
mod codex_contract;
#[path = "runtime/codex_fast_tier.rs"]
mod codex_fast_tier;
#[path = "runtime/concurrency.rs"]
mod concurrency;
#[path = "runtime/context_window.rs"]
mod context_window;
#[path = "runtime/core_concurrency.rs"]
mod core_concurrency;
#[path = "runtime/disk_state.rs"]
mod disk_state;
#[path = "runtime/ephone_media.rs"]
mod ephone_media;
#[path = "runtime/fingerprint.rs"]
mod fingerprint;
#[path = "runtime/gemini.rs"]
mod gemini;
#[path = "runtime/gemini_logs.rs"]
mod gemini_logs;
#[path = "runtime/gemini_native.rs"]
mod gemini_native;
#[path = "runtime/general_api_key.rs"]
mod general_api_key;
#[path = "runtime/generation_tools.rs"]
mod generation_tools;
#[path = "runtime/historical_reasoning_note.rs"]
mod historical_reasoning_note;
#[path = "runtime/http_surface.rs"]
mod http_surface;
#[path = "runtime/image_context.rs"]
mod image_context;
#[path = "runtime/image_generation.rs"]
mod image_generation;
#[path = "runtime/image_inputs.rs"]
mod image_inputs;
#[path = "runtime/ipc_contract.rs"]
mod ipc_contract;
#[path = "runtime/ipc_lifecycle.rs"]
mod ipc_lifecycle;
#[path = "runtime/language.rs"]
mod language;
#[path = "runtime/logs.rs"]
mod logs;
#[path = "runtime/logs_actions.rs"]
mod logs_actions;
#[path = "runtime/maintenance.rs"]
mod maintenance;
#[path = "runtime/managed_accounts.rs"]
mod managed_accounts;
#[path = "runtime/messages_responses.rs"]
mod messages_responses;
#[path = "runtime/messages_web_search.rs"]
mod messages_web_search;
#[path = "runtime/model_contexts.rs"]
mod model_contexts;
#[path = "runtime/native.rs"]
mod native;
#[path = "runtime/online_usage.rs"]
mod online_usage;
#[path = "runtime/our_free_model.rs"]
mod our_free_model;
#[path = "runtime/packages.rs"]
mod packages;
#[path = "runtime/parent_watchdog.rs"]
mod parent_watchdog;
#[path = "runtime/probes.rs"]
mod probes;
#[path = "runtime/provider_auth.rs"]
mod provider_auth;
#[path = "runtime/provider_catalog.rs"]
mod provider_catalog;
#[path = "runtime/provider_live_edits.rs"]
mod provider_live_edits;
#[path = "runtime/provider_wizard_staging.rs"]
mod provider_wizard_staging;
#[path = "runtime/provider_workspace.rs"]
mod provider_workspace;
#[path = "runtime/providers_secret_parity.rs"]
mod providers_secret_parity;
#[path = "runtime/public_name_case.rs"]
mod public_name_case;
#[path = "runtime/realtime.rs"]
mod realtime;
#[path = "runtime/reasoning_capability.rs"]
mod reasoning_capability;
#[path = "runtime/reasoning_cleanup.rs"]
mod reasoning_cleanup;
#[path = "runtime/reasoning_signature.rs"]
mod reasoning_signature;
#[path = "runtime/recovery.rs"]
mod recovery;
#[path = "runtime/relay_account_station.rs"]
mod relay_account_station;
#[path = "runtime/relay_dependencies.rs"]
mod relay_dependencies;
#[path = "runtime/relay_request_pacing.rs"]
mod relay_request_pacing;
#[path = "runtime/responses_bridge.rs"]
mod responses_bridge;
#[path = "runtime/responses_fragments.rs"]
mod responses_fragments;
#[path = "runtime/responses_request.rs"]
mod responses_request;
#[path = "runtime/routes.rs"]
mod routes;
#[allow(dead_code)]
#[path = "../src/runtime_paths.rs"]
mod runtime_paths;
#[path = "../src/runtime_store.rs"]
mod runtime_store;
#[path = "runtime/search.rs"]
mod search;
#[path = "runtime/service.rs"]
mod service;
#[path = "runtime/service_operations.rs"]
mod service_operations;
#[path = "runtime/session.rs"]
mod session;
#[path = "runtime/stream.rs"]
mod stream;
#[path = "runtime/stream_continuation.rs"]
mod stream_continuation;
#[path = "runtime/streaming_error_fallback.rs"]
mod streaming_error_fallback;
#[path = "runtime/thinking_block_replay.rs"]
mod thinking_block_replay;
#[path = "runtime/trace_details.rs"]
mod trace_details;
#[path = "runtime/video_json.rs"]
mod video_json;
#[path = "runtime/video_status.rs"]
mod video_status;
#[path = "runtime/vision.rs"]
mod vision;
#[path = "runtime/webdav_secret.rs"]
mod webdav_secret;
#[path = "runtime/webdav_sync.rs"]
mod webdav_sync;
#[path = "runtime/websocket.rs"]
mod websocket;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
};
fn relay_fixture(root: &std::path::Path) -> std::path::PathBuf {
    let directory = root.join(".litellm-runtime");
    fs::create_dir_all(&directory).unwrap();
    directory.join("relay-accounts.json")
}
fn runtime_document(path: &std::path::Path) -> Value {
    Value::Object(runtime_store::read_document(path).unwrap_or_default())
}
struct Server {
    child: Child,
    base: String,
    proxy_base: String,
    dir: tempfile::TempDir,
    http: reqwest::Client,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Server {
    async fn login_cookie(&self) -> String {
        self.http
            .post(format!("{}/ipc/web/login", self.base))
            .json(&json!({"password":"test-pass"}))
            .send()
            .await
            .unwrap()
            .headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    }
    fn start(raw: &str) -> Self {
        Self::configured(raw, None)
    }
    fn start_with_env(raw: &str, extra: &[(String, String)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("router.yaml"), raw).unwrap();
        Self::launch_with(dir, "300", extra)
    }
    fn start_on_port(raw: &str, port: u16) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("router.yaml"), raw).unwrap();
        Self::launch_with_port(dir, "300", &[], port)
    }
    fn restart_with(mut self, prepare: impl FnOnce(&std::path::Path)) -> Self {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let dir = std::mem::replace(&mut self.dir, tempfile::tempdir().unwrap());
        prepare(dir.path());
        Self::launch_with(dir, "300", &[])
    }
    fn configured(raw: &str, webdav: Option<String>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("router.yaml");
        let settings = dir.path().join("webdav-sync.json");
        if let Some(url) = webdav {
            fs::create_dir_all(dir.path().join(".litellm-runtime")).unwrap();
            fs::write(
                dir.path().join(".litellm-runtime/webdav-sync.enabled"),
                "1\n",
            )
            .unwrap();
            fs::write(&settings, json!({"url":url}).to_string()).unwrap();
        }
        fs::write(&path, raw).unwrap();
        Self::launch(dir)
    }
    fn launch(dir: tempfile::TempDir) -> Self {
        Self::launch_search_ttl(dir, "300")
    }
    fn launch_search_ttl(dir: tempfile::TempDir, ttl: &str) -> Self {
        Self::launch_with(dir, ttl, &[])
    }
    fn launch_with(dir: tempfile::TempDir, ttl: &str, extra: &[(String, String)]) -> Self {
        Self::launch_with_port(dir, ttl, extra, 0)
    }
    fn launch_with_port(
        dir: tempfile::TempDir,
        ttl: &str,
        extra: &[(String, String)],
        port: u16,
    ) -> Self {
        let path = dir.path().join("router.yaml");
        let settings = dir.path().join("webdav-sync.json");
        let port = port.to_string();
        let mut command = Command::new(env!("CARGO_BIN_EXE_young-router"));
        command
            .env_remove("YOUNG_ROUTER_HOST_PROXY_KEY_FILE")
            .env_remove("YOUNG_ROUTER_LAUNCH_BACKGROUND_STATE_FILE")
            .env_remove("LITELLM_MASTER_KEY")
            .env("YOUNG_ROUTER_FIRST_FRAME_TIMEOUT_SECONDS", "1")
            .env("YOUNG_ROUTER_ALPHA_SEARCH_UNSUPPORTED_TTL_SECONDS", ttl)
            .env_remove("LITELLM_WEBDAV_URL")
            .env_remove("LITELLM_WEBDAV_SYNC_ENABLED_FILE")
            .env_remove("LITELLM_WEBDAV_SYNC_INTERVAL_MINUTES")
            .env_remove("LITELLM_WEBDAV_TIMEOUT_SECONDS")
            .env_remove("LITELLM_WEBDAV_REMOTE_NAME")
            .env_remove("LITELLM_WEBDAV_USERNAME")
            .env_remove("LITELLM_WEBDAV_PASSWORD")
            .env_remove("LITELLM_WEBDAV_CONFLICT_FILE")
            .env("YOUNG_ROUTER_DISABLE_MODEL_CONTEXT_REFRESH", "1")
            // Pin the WorkBuddy desktop scan to an absent file so runtime
            // tests never read the host machine's real sign-in or send its
            // credential to a real upstream. A test that exercises the
            // desktop path overrides these through its own extra env.
            .env(
                "WORKBUDDY_AUTH_FILE",
                dir.path().join("workbuddy-auth-absent.info"),
            )
            .env(
                "WORKBUDDY_APP_EXECUTABLE",
                dir.path().join("workbuddy-app-absent"),
            )
            .env("CODEX_HOME", dir.path().join(".codex"))
            .env(
                "CLAUDE_DESKTOP_CONFIG_LIBRARY",
                dir.path().join(".claude-desktop/configLibrary"),
            )
            .env(
                "CLAUDE_DESKTOP_DEVELOPER_SETTINGS",
                dir.path().join(".claude/developer_settings.json"),
            )
            .env("LITELLM_WEBDAV_SYNC_SETTINGS", settings)
            .env("YOUNG_ROUTER_WEB_PASSWORD", "test-pass")
            .args(["--port", &port, "--address", "127.0.0.1", "--runtime-root"])
            .arg(dir.path())
            .arg("--client-home")
            .arg(dir.path())
            .arg("--endpoint-file")
            .arg(dir.path().join("endpoint.json"))
            .arg("--config")
            .arg(path)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (name, value) in extra {
            command.env(name, value);
        }
        let mut child = command.spawn().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = output.next().unwrap().unwrap();
        let base = line.split_whitespace().last().unwrap().into();
        let gateway_line = output.next().unwrap().unwrap();
        let proxy_base = gateway_line.split_whitespace().last().unwrap().into();
        Self {
            child,
            dir,
            base,
            proxy_base,
            http: reqwest::Client::builder()
                .no_proxy()
                // Relay IPC calls may serialize several station reads; the
                // original station lane spaces them by 0.5–1 s each.
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap(),
        }
    }
    async fn ipc(&self, c: &str, m: &str, p: Value) -> Value {
        let request_id = uuid::Uuid::new_v4().simple().to_string();
        self.http
            .post(format!("{}/ipc", self.base))
            .header("cookie", c)
            .json(&json!({"protocol_version":1,"request_id":request_id,"method":m,"params":p}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    async fn apply_runtime_setting(&self, key: &str, value: &str) {
        let cookie = self.login_cookie().await;
        let initial = self.ipc(&cookie, "snapshot", json!({})).await;
        let staged = self.ipc(&cookie, "dispatch", json!({
            "revision": initial["result"]["snapshot"]["revision"],
            "action": {"domain":"runtime", "type":"set_setting", "payload":{ "key":key, "value":value }}
        })).await;
        assert_eq!(staged["ok"], true);
        let applied = self
            .ipc(
                &cookie,
                "apply",
                json!({
                    "domain":"runtime", "revision":staged["result"]["revision"]
                }),
            )
            .await;
        assert_eq!(applied["ok"], true);
    }
    async fn catalog(&self) -> Value {
        self.http
            .get(format!("{}/v1/models", self.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}
#[tokio::test]
async fn edit_and_apply() {
    let server = Server::start(include_str!("../config.example.yaml"));
    let s = &server;
    let login = s
        .http
        .post(format!("{}/ipc/web/login", s.base))
        .json(&json!({"password":"test-pass"}))
        .send()
        .await
        .unwrap();
    let c = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let snapshot = s.ipc(c, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true);
    assert!(!snapshot.to_string().contains("replace-me"));
    assert!(!snapshot.to_string().contains("sk-young-router"));
    let change = |rev, old, new| json!({"revision":rev,"action":{"type":"public.model_patch","domain":"providers_models","payload":{"public_model":old,"new_name":new}}});
    let draft = s.ipc(c, "dispatch", change(0, "default-chat", "New")).await;
    assert_eq!(draft["result"]["revision"], 1, "{draft}");
    assert_eq!(s.catalog().await["data"][0]["id"], "default-chat");
    let apply = |rev| json!({"revision":rev,"domain":"providers_models"});
    assert_eq!(
        s.ipc(c, "apply", apply(0)).await["error"]["code"],
        "revision_conflict"
    );
    assert_eq!(s.ipc(c, "apply", apply(1)).await["result"]["applied"], true);
    assert_eq!(s.catalog().await["data"][0]["id"], "New");
    let path = s.dir.path().join("router.yaml");
    assert!(fs::read_to_string(&path).unwrap().contains("New"));
    assert_eq!(
        s.ipc(c, "dispatch", change(2, "New", "Third")).await["ok"],
        true
    );
    fs::write(&path, "bad: [").unwrap();
    assert_eq!(
        s.ipc(c, "apply", apply(3)).await["error"]["code"],
        "revision_conflict"
    );
    assert_eq!(
        s.ipc(c, "reload", json!({})).await["error"]["code"],
        "invalid_config"
    );
    assert_eq!(s.catalog().await["data"][0]["id"], "New");
    assert_eq!(fs::read_to_string(path).unwrap(), "bad: [");
}

#[tokio::test]
async fn failover_and_surface_memory() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let upstream=Router::new().fallback(move|uri:Uri,h:HeaderMap,Json(body):Json<Value>|{let tx=tx.clone();async move{
 tx.send((uri.path().to_owned(),h,body)).unwrap();match uri.path(){"/a/v1/responses"=>(StatusCode::SERVICE_UNAVAILABLE,"busy").into_response(),"/b/v1/responses"=>(StatusCode::NOT_FOUND,"unsupported").into_response(),"/b/v1/chat/completions"=>Json(json!({"id":"reply","choices":[{"message":{"content":"arrived"},"finish_reason":"stop"}]})).into_response(),_=>StatusCode::BAD_REQUEST.into_response()}}});
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let s=Server::start(&format!("general_settings: {{master_key: client}}\nmodel_list:\n{}",["a","b"].iter().enumerate().map(|(i,key)|format!(" - model_name: Test\n   litellm_params: {{model: openai/actual, api_key: {key}, api_base: http://{addr}/{key}, order: {i}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fallback}}\n")).collect::<String>()));
    for _ in 0..3 {
        let r = s
            .http
            .post(format!("{}/v1/responses", s.base))
            .bearer_auth("client")
            .header("cookie", "web-session=private")
            .header("x-test", "unchanged")
            .json(&json!({"model":"Test","input":"hello"}))
            .send()
            .await
            .unwrap();
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["output"][0]["content"][0]["text"], "arrived", "{v}")
    }
    for path in [
        "/a/v1/responses",
        "/b/v1/responses",
        "/b/v1/chat/completions",
        "/a/v1/responses",
        "/b/v1/chat/completions",
        "/b/v1/chat/completions",
    ] {
        let (observed, h, data) = rx.try_recv().unwrap();
        assert_eq!(observed, path);
        assert_eq!(h["authorization"], format!("Bearer {}", &path[1..2]));
        assert!(!h.contains_key("cookie"));
        assert_eq!(h["x-test"], "unchanged");
        assert_eq!(data["model"], "actual");
        if path.ends_with("completions") {
            assert_eq!(data["messages"][0]["content"], "hello")
        }
    }
    assert!(rx.try_recv().is_err());
}
#[tokio::test]
async fn route_protocol_changes_apply_reset_and_reach_selected_upstream() {
    use axum::{Json, Router, http::Uri};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router=Router::new().fallback(move|uri:Uri,Json(body):Json<Value>|{let tx=tx.clone();async move{
        tx.send((uri.path().to_owned(),body)).unwrap();
        Json(match uri.path(){
            "/v1/responses"=>json!({"id":"resp_fixture","object":"response","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]}),
            "/v1/messages"=>json!({"id":"msg_fixture","type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}),
            "/v1/chat/completions"=>json!({"id":"chat_fixture","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}),
            _=>panic!("unexpected upstream path")
        })
    }});
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(
        &include_str!("../config.example.yaml").replace("https://api.example.test/v1", &origin),
    );
    let cookie = s.login_cookie().await;
    let change = |revision, surface, mode| {
        s.ipc(&cookie,"dispatch",json!({"revision":revision,"action":{"type":"model.patch","domain":"providers_models","payload":{"provider_id":"default","model_id":"a1b2c3d4","changes":{"upstream_url_surface":surface,"upstream_protocol_mode":mode}}}}))
    };
    let send = || {
        s.http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("sk-young-router")
            .json(&json!({"model":"default-chat","messages":[{"role":"user","content":"hello"}]}))
            .send()
    };
    assert_eq!(change(0, "invalid", "fixed").await["ok"], false);
    for (rev, surface, mode, path) in [
        (0, "openai/responses", "fixed", "/v1/responses"),
        (2, "anthropic", "fixed", "/v1/messages"),
        (4, "", "", "/v1/chat/completions"),
    ] {
        let result = change(rev, surface, mode).await;
        assert_eq!(result["ok"], true, "{result}");
        let apply = s
            .ipc(
                &cookie,
                "apply",
                json!({"revision":rev+1,"domain":"providers_models"}),
            )
            .await;
        assert_eq!(apply["ok"], true, "{apply}");
        let response = send().await.unwrap().json::<Value>().await.unwrap();
        let (observed, body) = rx.try_recv().unwrap();
        assert_eq!(observed, path);
        assert_eq!(body["model"], "chat-model");
        assert_eq!(
            response["choices"][0]["message"]["content"], "ok",
            "{response}"
        );
    }
    let disk: Value =
        serde_yaml::from_str(&fs::read_to_string(s.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert!(
        disk["model_list"][0]["model_info"]
            .get("upstream_url_surface")
            .is_none()
    );
    assert!(
        disk["model_list"][0]["model_info"]
            .get("upstream_protocol_mode")
            .is_none()
    );
    task.abort();
}
#[tokio::test]
async fn stable_key_slots_route_and_rotate_independently() {
    use axum::{Json, Router, http::HeaderMap};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router=Router::new().fallback(move |headers:HeaderMap|{let tx=tx.clone();async move{
        tx.send(headers["authorization"].to_str().unwrap().to_owned()).unwrap();
        Json(json!({"id":"fixture","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}))
    }});
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = json!({"general_settings":{"master_key":"test-gateway"},"providers":{"multi":{"api_base":base,"api_keys":[{"name":"One","value":"fixture-one"},{"name":"Two","value":"fixture-two"},{"name":"Spare","value":"fixture-spare"}],"x-young-router-relay-keys":{"version":1,"slots":[{"id":"slot1","api_key_name":"One","source":{"kind":"independent"}},{"id":"slot2","api_key_name":"Two","source":{"kind":"independent"}},{"id":"slot3","api_key_name":"Spare","source":{"kind":"independent"}}]}}},"model_list":[
        {"model_name":"Slot","litellm_params":{"model":"openai/example"},"model_info":{"provider":"multi","x-young-router-provider-key-id":"slot2"}},
        {"model_name":"Named","litellm_params":{"model":"openai/example"},"model_info":{"provider":"multi","api_key_name":"One"}},
        {"model_name":"Literal","litellm_params":{"model":"openai/example","api_key":"fixture-private"},"model_info":{"provider":"multi"}}
    ]});
    let s = Server::start(&config.to_string());
    let cookie = s.login_cookie().await;
    let request = |model| {
        s.http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("test-gateway")
            .json(&json!({"model":model,"messages":[{"role":"user","content":"hello"}]}))
            .send()
    };
    let issue = |id| {
        s.http.post(format!("{}/ipc/host/secret/capability",s.base)).header("cookie",&cookie).json(&json!({"domain":"providers_models","field":"api_key","target":format!("multi\x1fid\x1f{id}")})).send()
    };
    for (id, new_value) in [("slot2", Some("fixture-new")), ("slot3", None)] {
        let lease = issue(id).await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(lease["present"], true);
        let mut body = json!({"secret_token":lease["secret_token"]});
        if let Some(v) = new_value {
            body["value"] = v.into()
        } else {
            body["clear"] = true.into()
        }
        let result = s
            .http
            .post(format!("{}/ipc/host/secret/stage", s.base))
            .header("cookie", &cookie)
            .json(&body)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(result["present"], new_value.is_some(), "{result}");
    }
    assert!(request("Slot").await.unwrap().status().is_success());
    assert_eq!(rx.try_recv().unwrap(), "Bearer fixture-two");
    let result = s
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":2}),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    for (name, expected) in [
        ("Slot", "fixture-new"),
        ("Named", "fixture-one"),
        ("Literal", "fixture-private"),
    ] {
        assert!(request(name).await.unwrap().status().is_success());
        assert_eq!(rx.try_recv().unwrap(), format!("Bearer {expected}"));
    }
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let keys = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["key_states"];
    assert_eq!(keys[1]["model_count"], 1);
    assert_eq!(keys[2]["configured"], false);
    assert_eq!(keys[2]["id"], "slot3");
    assert_eq!(
        issue("slot3").await.unwrap().json::<Value>().await.unwrap()["present"],
        false
    );
    let rename = |label| {
        s.ipc(&cookie,"dispatch",json!({"revision":3,"action":{"domain":"providers_models","type":"provider.key_patch","payload":{"provider_id":"multi","old_name":"Two","name":label}}}))
    };
    assert_eq!(rename("One").await["ok"], false);
    let result = rename("Revised").await;
    assert_eq!(result["ok"], true, "{result}");
    let applied = s
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":4}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let snap = s.ipc(&cookie, "snapshot", json!({})).await;
    let key =
        &snap["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["key_states"][1];
    assert_eq!(key["name"], "Revised");
    assert_eq!(key["id"], "slot2");
    assert!(request("Slot").await.unwrap().status().is_success());
    assert_eq!(rx.try_recv().unwrap(), "Bearer fixture-new");
    let switch = |rev, patch| {
        s.ipc(&cookie,"dispatch",json!({"revision":rev,"action":{"domain":"providers_models","type":"model.patch","payload":{"model_id":"route-0","patch":patch}}}))
    };
    let bad = switch(
        5,
        json!({"provider_key_id":"slot1","api_key_name":"Revised"}),
    )
    .await;
    assert_eq!(bad["ok"], false);
    for (rev, patch, expected) in [
        (5, json!({"api_key_name":"One"}), "fixture-one"),
        (7, json!({"provider_key_id":"slot2"}), "fixture-new"),
        (9, json!({"api_key_name":""}), "fixture-one"),
    ] {
        let staged = switch(rev, patch).await;
        assert_eq!(staged["ok"], true, "{staged}");
        let result = s
            .ipc(
                &cookie,
                "apply",
                json!({"domain":"providers_models","revision":rev+1}),
            )
            .await;
        assert_eq!(result["ok"], true, "{result}");
        assert!(request("Slot").await.unwrap().status().is_success());
        assert_eq!(rx.try_recv().unwrap(), format!("Bearer {expected}"));
        assert!(request("Literal").await.unwrap().status().is_success());
        assert_eq!(rx.try_recv().unwrap(), "Bearer fixture-private");
    }
    task.abort();
}
#[tokio::test]
async fn provider_slot_add_stage_delete_preserves_unrelated_routes() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let edit = |rev, kind, payload| {
        s.ipc(&cookie,"dispatch",json!({"revision":rev,"action":{"domain":"providers_models","type":kind,"payload":payload}}))
    };
    let key = json!({"provider_id":"default","name":"Second"});
    assert_eq!(edit(0, "provider.key_add", key.clone()).await["ok"], true);
    assert_eq!(edit(1, "provider.key_add", key.clone()).await["ok"], false);
    let snap = s.ipc(&cookie, "snapshot", json!({})).await;
    let slot =
        &snap["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["key_states"][1];
    assert_eq!(slot["configured"], false);
    let target = format!("default\x1fid\x1f{}", slot["id"].as_str().unwrap());
    let lease = s
        .http
        .post(format!("{}/ipc/host/secret/capability", s.base))
        .header("cookie", &cookie)
        .json(&json!({"domain":"providers_models","field":"api_key","target":target}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(lease["present"], false);
    let staged = s
        .http
        .post(format!("{}/ipc/host/secret/stage", s.base))
        .header("cookie", &cookie)
        .json(&json!({"secret_token":lease["secret_token"],"value":"fixture-second"}))
        .send()
        .await
        .unwrap();
    assert_eq!(staged.status(), 200);
    let model=edit(2,"model.add",json!({"provider_id":"default","patch":{"model_name":"SecondModel","upstream_model":"openai/second","api_key_name":"Second"}})).await;
    assert_eq!(model["ok"], true, "{model}");
    assert_eq!(
        s.ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":3})
        )
        .await["ok"],
        true
    );
    assert!(s.catalog().await.to_string().contains("SecondModel"));
    assert_eq!(edit(4, "provider.key_delete", key).await["ok"], true);
    assert!(s.catalog().await.to_string().contains("SecondModel"));
    assert_eq!(
        s.ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":5})
        )
        .await["ok"],
        true
    );
    let catalog = s.catalog().await.to_string();
    assert!(catalog.contains("default-chat"));
    assert!(!catalog.contains("SecondModel"));
    let raw = fs::read_to_string(s.dir.path().join("router.yaml")).unwrap();
    assert!(!raw.contains("fixture-second"));
    assert!(!raw.contains("SecondModel"));
}
#[tokio::test]
async fn rename_then_rotate_without_preexisting_slot_metadata() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let rename=s.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"providers_models","type":"provider.key_patch","payload":{"provider_id":"default","old_name":"default","name":"Revised"}}})).await;
    assert_eq!(rename["ok"], true, "{rename}");
    let issue = s
        .http
        .post(format!("{}/ipc/host/secret/capability", s.base))
        .header("cookie", &cookie)
        .json(&json!({"domain":"providers_models","field":"api_key","target":"default\x1fRevised"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(issue["present"], true);
    let result = s
        .http
        .post(format!("{}/ipc/host/secret/stage", s.base))
        .header("cookie", &cookie)
        .json(&json!({"secret_token":issue["secret_token"],"value":"fixture-rotated"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(result["revision"], 2, "{result}");
    assert_eq!(
        s.ipc(
            &cookie,
            "apply",
            json!({"revision":2,"domain":"providers_models"})
        )
        .await["ok"],
        true
    );
    let doc: Value =
        serde_yaml::from_str(&fs::read_to_string(s.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        doc["providers"]["default"]["x-young-router-relay-keys"]["slots"][0]["api_key_name"],
        "Revised"
    );
    assert_eq!(
        doc["model_list"][0]["model_info"]["api_key_name"],
        "Revised"
    );
    assert_eq!(
        doc["model_list"][0]["litellm_params"]["api_key"],
        "fixture-rotated"
    );
}
#[tokio::test]
async fn inline_model_key_has_an_editable_provider_without_rewriting_on_open() {
    let raw = "general_settings: {master_key: client}\nmodel_list:\n  - model_name: Local-Check\n    litellm_params: {model: openai/local-chat, api_key: local-fixture, api_base: http://127.0.0.1:49531}\n    model_info: {id: aabb1122, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}\n";
    let s = Server::start(raw);
    let c = s.login_cookie().await;
    let snap = s.ipc(&c, "snapshot", json!({})).await;
    let p = &snap["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(p["editor_id"], "provider-1");
    let target = format!(
        "{}\x1fid\x1f{}",
        p["editor_id"].as_str().unwrap(),
        p["key_states"][0]["id"].as_str().unwrap()
    );
    assert!(!snap.to_string().contains("local-fixture"));
    let lease = s
        .http
        .post(format!("{}/ipc/host/secret/capability", s.base))
        .header("cookie", &c)
        .json(&json!({"domain":"providers_models","field":"api_key","target":target}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(lease["present"], true);
    let file = s.dir.path().join("router.yaml");
    assert_eq!(fs::read_to_string(&file).unwrap(), raw);
    let staged = s
        .http
        .post(format!("{}/ipc/host/secret/stage", s.base))
        .header("cookie", &c)
        .json(&json!({"secret_token":lease["secret_token"],"value":"local-updated"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(staged["revision"], 1, "{staged}");
    let result = s
        .ipc(
            &c,
            "apply",
            json!({"domain":"providers_models","revision":1}),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    let doc: Value = serde_yaml::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(
        doc["model_list"][0]["litellm_params"]["api_key"],
        "local-updated"
    );
}

#[tokio::test]
async fn inline_projection_preserves_multi_base_keys_and_unbound_selection() {
    let raw = r#"general_settings: {master_key: client}
model_list:
  - model_name: One
    litellm_params: {model: openai/one, api_key: key-one, api_base: https://one.example/v1}
    model_info: {id: aabb1101}
  - model_name: Two
    litellm_params: {model: openai/two, api_key: key-two, api_base: https://two.example/v1}
    model_info: {id: aabb1102}
  - model_name: Three
    litellm_params: {model: openai/three, api_key: key-three, api_base: https://three.example/v1}
    model_info: {id: aabb1103, x-young-router-key-binding: unbound}
"#;
    let server = Server::start(raw);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    let provider = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(provider["editor_id"], "provider-1");
    assert_eq!(
        provider["models"].as_array().unwrap().len(),
        3,
        "{provider}"
    );
    let route = |id: &str| {
        provider["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap()
    };
    assert_eq!(route("aabb1101")["api_base"], "");
    assert_eq!(route("aabb1102")["api_base"], "https://two.example/v1");
    assert_eq!(route("aabb1103")["api_base"], "https://three.example/v1");
    assert_eq!(route("aabb1103")["api_key_name"], "");
    assert_eq!(route("aabb1103")["provider_key_id"], "");
    let keys = provider["key_states"].as_array().unwrap();
    assert_eq!(keys.len(), 2, "{provider}");
    assert_eq!(
        keys.iter()
            .map(|key| key["name"].as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>(),
        ["default", "Two"].into_iter().collect()
    );
    assert!(!snapshot.to_string().contains("key-one"));
    assert!(!snapshot.to_string().contains("key-two"));
    assert!(!snapshot.to_string().contains("key-three"));
    assert_eq!(
        fs::read_to_string(server.dir.path().join("router.yaml")).unwrap(),
        raw
    );
}

#[tokio::test]
async fn provider_key_edit_requires_one_session_and_current_draft() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let c = s.login_cookie().await;
    let other = s.login_cookie().await;
    let issue = || {
        s.http.post(format!("{}/ipc/host/secret/capability",s.base)).header("cookie",&c).json(&json!({"domain":"providers_models","field":"api_key","target":"default\u{1f}default"})).send()
    };
    let lease = issue().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(lease["present"], true);
    let stale = issue().await.unwrap().json::<Value>().await.unwrap();
    let stage = |cookie: &str, v: &Value| {
        s.http
            .post(format!("{}/ipc/host/secret/stage", s.base))
            .header("cookie", cookie)
            .json(&json!({"secret_token":v["secret_token"],"value":"fixture-replacement"}))
            .send()
    };
    assert_eq!(stage(&other, &lease).await.unwrap().status(), 400);
    let ok = stage(&c, &lease)
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        ok,
        json!({"protocol_version":1,"present":true,"revision":1})
    );
    assert_eq!(stage(&c, &lease).await.unwrap().status(), 400);
    let conflict = stage(&c, &stale)
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(conflict["error"]["code"], "revision_conflict");
    let invalid = stage(&c, &stale)
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(invalid["error"]["code"], "invalid_secret");
    let file = s.dir.path().join("router.yaml");
    assert!(
        !fs::read_to_string(&file)
            .unwrap()
            .contains("fixture-replacement")
    );
    let snap = s.ipc(&c, "snapshot", json!({})).await;
    assert!(!snap.to_string().contains("fixture-replacement"));
    assert_eq!(
        s.ipc(
            &c,
            "apply",
            json!({"domain":"providers_models","revision":1})
        )
        .await["ok"],
        true
    );
    let doc: Value = serde_yaml::from_str(&fs::read_to_string(file).unwrap()).unwrap();
    assert_eq!(
        doc["providers"]["default"]["api_keys"][0]["value"],
        "fixture-replacement"
    );
    assert_eq!(
        doc["model_list"][0]["litellm_params"]["api_key"],
        "fixture-replacement"
    );
}
#[tokio::test]
async fn capabilities_events_and_auth() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let post = |path: &str| s.http.post(format!("{}/ipc/{path}", s.base));
    let desc: Value =
        serde_json::from_slice(&fs::read(s.dir.path().join("endpoint.json")).unwrap()).unwrap();
    let hello = || {
        post("hello")
            .bearer_auth(desc["bootstrap_token"].as_str().unwrap())
            .send()
    };
    let first = hello().await.unwrap();
    let native = &first.headers()["x-litellm-core-session"];
    assert_eq!(hello().await.unwrap().status(), 401);
    let login = || post("web/login").json(&json!({"password":"test-pass"}));
    let cross_origin = post("web/login")
        .header("origin", "https://invalid.example")
        .json(&json!({"password":"wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), 401);
    assert_eq!(
        cross_origin.json::<Value>().await.unwrap()["error"]["code"],
        "invalid_password"
    );
    let c = login().send().await.unwrap().headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let call = |m: &'static str, p: Value| s.ipc(&c, m, p);
    let files = call("files", json!({})).await;
    assert_eq!(files["result"]["files"][0]["id"], "codex.config");
    let sub = call("subscribe", json!({})).await;
    let id = sub["result"]["subscription_id"].as_str().unwrap();
    let file = |p: Value| {
        post("host/file-download")
            .header("cookie", &c)
            .json(&p)
            .send()
    };
    let cap: Value = file(json!({"purpose":"export","name":"out.json"}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let k = &cap["token"];
    let sections = json!(["providers_models"]);
    let export = call("export", json!({"destination_token":k,"sections":sections})).await;
    assert_eq!(export["ok"], true, "{export}");
    let get = json!({"token":k});
    assert_eq!(
        post("host/file-download")
            .bearer_auth(native.to_str().unwrap())
            .json(&get)
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let bytes: Value = file(get.clone()).await.unwrap().json().await.unwrap();
    assert_eq!(file(get).await.unwrap().status(), 400);
    use base64::{Engine, engine::general_purpose::STANDARD};
    let raw = STANDARD.decode(bytes["data"].as_str().unwrap()).unwrap();
    let mut pkg: Value = serde_json::from_slice(&raw).unwrap();
    let disabled = "disabled_model_list: []\n";
    assert_eq!(pkg["format"], "young-router-domain-settings");
    assert_eq!(pkg["domain"], "providers_models");
    assert_eq!(pkg["settings"]["providers"][0]["name"], "default");
    pkg["settings"]["document"]["disabled"] = disabled.into();
    let body = pkg.to_string().replace("default-chat", "Changed");
    let upload:Value=post("host/file-upload").header("cookie",&c).json(&json!({"purpose":"import","name":"out.json","size":body.len(),"data":STANDARD.encode(body)})).send().await.unwrap().json().await.unwrap();
    let preview = call(
        "import_preview",
        json!({"source_token":upload["token"],"revision":0}),
    )
    .await;
    let import=call("import",json!({"import_plan_token":preview["result"]["import_plan_token"],"revision":0,"sections":sections})).await;
    assert_eq!(import["result"]["revision"], 1, "{import}");
    let event: Value = s
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={id}&timeout=1",
            s.base
        ))
        .header("cookie", &c)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(event["event"]["revision"], 1);
    let side = s.dir.path().join("router.disabled-models.yaml");
    assert!(!side.exists());
    fs::write(&side, "disabled_model_list: []").unwrap();
    assert_eq!(
        call("apply", json!({"domain":"providers_models","revision":1})).await["error"]["code"],
        "revision_conflict"
    );
    fs::remove_file(&side).unwrap();
    assert_eq!(s.catalog().await["data"][0]["id"], "default-chat");
    assert_eq!(
        call("apply", json!({"domain":"providers_models","revision":1})).await["ok"],
        true
    );
    assert_eq!(s.catalog().await["data"][0]["id"], "Changed");
    assert_eq!(fs::read_to_string(side).unwrap(), disabled);
    assert_eq!(
        call("logs", json!({"tab":"actions"})).await["result"]["log"]["line_count"],
        0
    );
}
#[tokio::test]
async fn messages_initial_blocks_and_fragmented_calls_survive_conversion() {
    use axum::{Json, Router};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let upstream=Router::new().fallback(|Json(v):Json<Value>|async move{
 assert_eq!(v["model"],"actual");let mut events=vec![json!({"type":"message_start","message":{"id":"msg_demo","usage":{"input_tokens":3}}})];
 for (i,block) in [json!({"type":"thinking","thinking":"start"}),json!({"type":"text","text":"initial"}),json!({"type":"tool_use","id":"one","name":"lookup","input":{"x":1}}),json!({"type":"tool_use","id":"two","name":"ping","input":{}}),json!({"type":"tool_use","id":"three","name":"lookup","input":{}})].into_iter().enumerate(){
 events.push(json!({"type":"content_block_start","index":i,"content_block":block}));
 if i==1{events.push(json!({"type":"content_block_delta","index":i,"delta":{"type":"text_delta","text":" tail"}}))}
 if i==4{for fragment in [r#"{"x":"#, "3}"]{events.push(json!({"type":"content_block_delta","index":i,"delta":{"type":"input_json_delta","partial_json":fragment}}))}}
 events.push(json!({"type":"content_block_stop","index":i}));}
 events.push(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}));events.push(json!({"type":"message_stop"}));
 ([("content-type","text/event-stream")],events.iter().map(|v|format!("data: {v}\n\n")).collect::<String>())});
    let task = tokio::spawn(async move { axum::serve(l, upstream).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: anthropic/actual, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: anthropic}}\n"
    ));
    for endpoint in ["chat/completions", "responses"] {
        let body = if endpoint == "responses" {
            json!({"model":"Demo","stream":true,"input":"hi","reasoning":{"summary":"auto"}})
        } else {
            json!({"model":"Demo","stream":true,"messages":[{"role":"user","content":"hi"}]})
        };
        let raw = s
            .http
            .post(format!("{}/v1/{endpoint}", s.base))
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let events = raw
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|x| *x != "[DONE]")
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .collect::<Vec<_>>();
        let mut text = String::new();
        let mut args = [String::new(), String::new(), String::new()];
        let mut ids = vec![];
        if endpoint == "responses" {
            let end = events.last().unwrap();
            assert_eq!(end["type"], "response.completed");
            let output = &end["response"]["output"];
            assert_eq!(output[0]["summary"][0]["text"], "start");
            let summaries = events
                .iter()
                .filter(|event| {
                    event["type"]
                        .as_str()
                        .is_some_and(|ty| ty.starts_with("response.reasoning_summary_"))
                })
                .collect::<Vec<_>>();
            assert!(summaries.len() >= 4, "{raw}");
            for event in &summaries {
                assert_eq!(event["summary_index"], 0);
                assert_eq!(event["output_index"], 0);
                assert_eq!(event["item_id"], output[0]["id"]);
                assert!(event.get("content_index").is_none());
            }
            assert_eq!(
                summaries[0]["type"],
                "response.reasoning_summary_part.added"
            );
            let joined = summaries
                .iter()
                .filter_map(|e| e["delta"].as_str())
                .collect::<String>();
            assert_eq!(joined, "start");
            let done = summaries[summaries.len() - 2];
            assert_eq!(done["type"], "response.reasoning_summary_text.done");
            assert_eq!(done["text"], joined);
            let part = summaries.last().unwrap();
            assert_eq!(part["type"], "response.reasoning_summary_part.done");
            assert_eq!(part["part"], output[0]["summary"][0]);
            text.push_str(output[1]["content"][0]["text"].as_str().unwrap());
            for (i, arg) in args.iter_mut().enumerate() {
                ids.push(output[i + 2]["call_id"].as_str().unwrap());
                arg.push_str(output[i + 2]["arguments"].as_str().unwrap())
            }
            assert_eq!(end["response"]["usage"]["total_tokens"], 8)
        } else {
            for e in &events {
                let delta = &e["choices"][0]["delta"];
                text.push_str(delta["content"].as_str().unwrap_or_default());
                let c = &delta["tool_calls"][0];
                if let Some(i) = c["index"].as_u64() {
                    if let Some(id) = c["id"].as_str() {
                        ids.push(id)
                    }
                    args[i as usize].push_str(c["function"]["arguments"].as_str().unwrap())
                }
            }
            assert!(raw.ends_with("data: [DONE]\n\n"));
            assert_eq!(
                events.last().unwrap()["choices"][0]["finish_reason"],
                "tool_calls"
            );
        }
        assert_eq!(text, "initial tail");
        assert_eq!(ids, ["one", "two", "three"]);
        assert_eq!(args, [r#"{"x":1}"#, "{}", r#"{"x":3}"#]);
    }
    task.abort();
}

#[tokio::test]
async fn responses_final_snapshots_fill_missing_stream_parts_once() {
    use axum::{Json, Router};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let upstream=Router::new().fallback(|Json(v):Json<Value>|async move{
 assert_eq!(v["model"],"actual");let msg=json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"你好"},{"type":"output_text","text":"world"}]});let call=json!({"type":"function_call","name":"lookup","call_id":"call_1","arguments":"{\"n\":2}"});
 let mut events=vec![json!({"type":"response.created","response":{"id":"resp_demo"}})];
 if v["input"][0]["content"]=="partial"{events.extend([json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"你"}),json!({"type":"response.output_text.done","output_index":0,"content_index":0,"text":"你好"}),json!({"type":"response.output_item.done","output_index":0,"item":msg}),json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","name":"lookup","call_id":"call_1","arguments":""}}),json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{"}),json!({"type":"response.function_call_arguments.done","output_index":1,"arguments":call["arguments"]})])}
 events.push(json!({"type":"response.completed","response":{"output":[msg,call],"usage":{"input_tokens":4,"output_tokens":6}}}));
 ([("content-type","text/event-stream")],events.iter().map(|v|format!("data: {v}\n\n")).collect::<String>())});
    let task = tokio::spawn(async move { axum::serve(l, upstream).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
    ));
    for endpoint in ["chat/completions", "messages"] {
        for mode in ["partial", "final"] {
            let raw=s.http.post(format!("{}/v1/{endpoint}",s.base)).bearer_auth("client").json(&json!({"model":"Demo","stream":true,"max_tokens":16,"messages":[{"role":"user","content":mode}]})).send().await.unwrap().text().await.unwrap();
            let events = raw
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter(|x| *x != "[DONE]")
                .map(|s| serde_json::from_str::<Value>(s).unwrap())
                .collect::<Vec<_>>();
            let mut text = String::new();
            let mut args = String::new();
            let mut ids = vec![];
            for e in &events {
                let d = &e["choices"][0]["delta"];
                let t = &d["tool_calls"][0];
                if let Some(id) = t["id"]
                    .as_str()
                    .or_else(|| e["content_block"]["id"].as_str())
                {
                    ids.push(id)
                }
                text.push_str(
                    d["content"]
                        .as_str()
                        .or_else(|| e["delta"]["text"].as_str())
                        .unwrap_or_default(),
                );
                args.push_str(
                    t["function"]["arguments"]
                        .as_str()
                        .or_else(|| e["delta"]["partial_json"].as_str())
                        .unwrap_or_default(),
                );
            }
            assert_eq!(text, "你好world", "{raw}");
            assert_eq!(ids, ["call_1"]);
            assert_eq!(args, r#"{"n":2}"#);
            if endpoint == "messages" {
                assert_eq!(events.last().unwrap()["type"], "message_stop");
                assert_eq!(events[events.len() - 2]["delta"]["stop_reason"], "tool_use")
            } else {
                assert!(raw.ends_with("data: [DONE]\n\n"));
                assert_eq!(events.last().unwrap()["usage"]["total_tokens"], 10)
            }
        }
    }
    task.abort();
}

#[tokio::test]
async fn refusal_parts_reconcile_deltas_and_final_snapshots() {
    use axum::{Json, Router, http::Uri, response::IntoResponse};
    static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let router=Router::new().fallback(|uri:Uri,Json(v):Json<Value>|async move {
        CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let chat=uri.path().ends_with("/chat/completions");
        let part=json!({"type":"refusal","refusal":"不能回答"});
        let item=json!({"type":"message","role":"assistant","content":[part]});
        let reply=json!({"id":"r","status":"completed","output":[item]});
        if v["stream"]!=true {
            return Json(if chat {json!({"id":"c","choices":[{"message":{"refusal":"不能回答","content":null},"finish_reason":"stop"}]})}else{reply}).into_response();
        }
        let events=if chat {vec![json!({"id":"c","choices":[{"delta":{"refusal":"不能"}}]}),json!({"choices":[{"delta":{"refusal":"回答"},"finish_reason":"stop"}]})]} else {
            vec![json!({"type":"response.refusal.delta","delta":"不能"}),json!({"type":"response.refusal.done","refusal":"不能回"}),json!({"type":"response.content_part.done","part":part}),json!({"type":"response.output_item.done","item":item}),json!({"type":"response.completed","response":reply})]
        };
        let mut raw=events.iter().map(|e|format!("data: {e}\n\n")).collect::<String>();
        raw.push_str("data: [DONE]\n\n");
        ([("content-type","text/event-stream")],raw).into_response()
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    for (wire, target) in [
        ("responses", "chat/completions"),
        ("responses", "messages"),
        ("chat", "responses"),
        ("chat", "messages"),
    ] {
        let s = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/{wire}}}\n"
        ));
        for stream in [false, true] {
            CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
            let mut body = json!({"model":"Demo","stream":stream});
            if target == "responses" {
                body["input"] = "hi".into()
            } else {
                body["messages"] = json!([{"role":"user","content":"hi"}]);
                if target == "messages" {
                    body["max_tokens"] = 16.into();
                }
            }
            let response = s
                .http
                .post(format!("{}/v1/{target}", s.base))
                .bearer_auth("client")
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = response.status();
            let raw = response.text().await.unwrap();
            if !stream {
                let reply: Value = serde_json::from_str(&raw).unwrap();
                if wire == "chat" && target == "responses" {
                    // The upstream response is refusal-only.  The original
                    // payload predicate does not count a `refusal` field as
                    // visible text, so this bridge treats it as an empty answer,
                    // retries once with the compatibility note, then returns
                    // the original 503 instead of passing the refusal through.
                    assert_eq!(status, 503, "{raw}");
                    assert_eq!(reply["error"]["code"], "upstream_empty_response");
                    assert_eq!(
                        CALLS.load(std::sync::atomic::Ordering::SeqCst),
                        2,
                        "the empty bridge response should be retried exactly once"
                    );
                    assert!(
                        reply["error"]["message"]
                            .as_str()
                            .unwrap()
                            .contains("after retry")
                    );
                    continue;
                }
                let field = match target {
                    "responses" => "/output/0/content/0/refusal",
                    "messages" => "/content/0/text",
                    _ => "/choices/0/message/refusal",
                };
                assert_eq!(
                    reply.pointer(field).and_then(Value::as_str),
                    Some("不能回答"),
                    "{raw}"
                );
                continue;
            }
            let events = raw
                .lines()
                .filter_map(|l| l.strip_prefix("data: "))
                .filter(|s| *s != "[DONE]")
                .map(|s| serde_json::from_str::<Value>(s).unwrap())
                .collect::<Vec<_>>();
            let text = events
                .iter()
                .filter_map(|e| match target {
                    "responses" if e["type"] == "response.refusal.delta" => e["delta"].as_str(),
                    "messages" => e["delta"]["text"].as_str(),
                    _ => e["choices"][0]["delta"]["refusal"].as_str(),
                })
                .collect::<String>();
            assert_eq!(text, "不能回答", "{raw}");
            match target {
                "responses" => {
                    assert!(!raw.contains("response.output_text.done"));
                    assert!(events.iter().any(
                        |e| e["type"] == "response.refusal.done" && e["refusal"] == "不能回答"
                    ));
                    assert_eq!(
                        events.last().unwrap()["response"]["output"][0]["content"][0]["refusal"],
                        "不能回答"
                    );
                }
                "messages" => assert_eq!(events.last().unwrap()["type"], "message_stop"),
                _ => assert!(raw.ends_with("data: [DONE]\n\n")),
            }
        }
    }
    task.abort();
}

#[tokio::test]
async fn image_bridge_preserves_signed_links_and_first_choice_order() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream=Router::new().fallback(|uri:Uri,Json(body):Json<Value>|async move {
        match uri.path(){
            "/v1/images/generations"=>StatusCode::METHOD_NOT_ALLOWED.into_response(),
            "/v1/chat/completions"=>{
                assert_eq!(body["model"],"gpt-image-1");
                let first=if body["messages"][0]["content"]=="empty"{json!({"content":"no result"})}else{
                    json!({"images":["https://fixture.invalid/download?item=one&version=2",{"image_url":{"url":"data:image/webp;base64,YWJj"}}],"content":[{"type":"text","text":"![preview](https://fixture.invalid/preview.png)"},{"type":"image_url","image_url":"https://fixture.invalid/download?item=two"}]})
                };
                Json(json!({"choices":[{"message":first},{"message":{"images":["https://fixture.invalid/other.png"]}}]})).into_response()
            },_=>panic!("unexpected endpoint")
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Paint\n   litellm_params: {{model: openai/gpt-image-1, api_key: fixture, api_base: http://{addr}}}\n"
    ));
    for prompt in ["draw", "empty"] {
        let reply = s
            .http
            .post(format!("{}/v1/images/generations", s.base))
            .bearer_auth("client")
            .json(&json!({"model":"Paint","prompt":prompt}))
            .send()
            .await
            .unwrap();
        let status = reply.status();
        let answer = reply.json::<Value>().await.unwrap();
        assert!(!answer.to_string().contains("other.png"));
        if prompt == "empty" {
            assert_eq!(status, 400);
            assert!(answer["error"].is_object());
        } else {
            assert_eq!(status, 200);
            assert_eq!(
                answer["data"],
                json!([{"url":"https://fixture.invalid/download?item=one&version=2"},{"b64_json":"YWJj"},{"url":"https://fixture.invalid/download?item=two"},{"url":"https://fixture.invalid/preview.png"}])
            );
        }
    }
    task.abort();
}
#[tokio::test]
async fn images_capability_refusal_bridges_once_on_the_same_deployment() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    let router=Router::new().fallback(move|uri:Uri,h:HeaderMap,body:axum::body::Bytes|{let observed=observed.clone();async move{
        assert_eq!(h["authorization"],"Bearer fixture");observed.lock().unwrap().push(uri.path().to_owned());
        if uri.path()=="/v1/images/edits"{return StatusCode::NOT_FOUND.into_response();}
        let v:Value=serde_json::from_slice(&body).unwrap();assert_eq!(v["model"],"gpt-image-1");
        match uri.path(){
            "/v1/images/generations"=>match v["prompt"].as_str().unwrap(){
                "busy"=>StatusCode::TOO_MANY_REQUESTS.into_response(),"invalid"=>(StatusCode::BAD_REQUEST,"invalid size").into_response(),
                _=>(StatusCode::UNPROCESSABLE_ENTITY,"Images API unavailable").into_response()},
            "/v1/responses"=>{assert_eq!(v["tool_choice"]["type"],"image_generation");assert_eq!(v["input"][0]["content"][0]["text"],"draw");Json(json!({"output":[{"type":"image_generation_call","result":"YWJj"}]})).into_response()},
            "/v1/chat/completions"=>{let content=&v["messages"][0]["content"];assert_eq!(content[0]["text"],"edit");assert_eq!(content[1]["image_url"]["url"],"data:image/png;base64,YWJj");assert_eq!(content[2]["image_url"]["url"],"data:image/png;base64,ZGVm");Json(json!({"choices":[{"message":{"images":[{"image_url":{"url":"data:image/png;base64,eHl6"}}]}}]})).into_response()},
            _=>panic!("unexpected request")
        }
    }});
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    for (surface, prompt, status) in [
        ("openai/responses", "draw", 200),
        ("openai/chat", "edit", 200),
        ("openai/chat", "invalid", 400),
        ("openai/responses", "busy", 429),
    ] {
        calls.lock().unwrap().clear();
        let s = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Paint\n   litellm_params: {{model: openai/gpt-image-1, api_key: fixture, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: {surface}}}\n"
        ));
        let req = if prompt == "edit" {
            s.http
                .post(format!("{}/v1/images/edits", s.base))
                .multipart(
                    reqwest::multipart::Form::new()
                        .text("model", "Paint")
                        .text("prompt", "edit")
                        .part(
                            "image",
                            reqwest::multipart::Part::bytes(b"abc".to_vec()).file_name("a.png"),
                        )
                        .part(
                            "image",
                            reqwest::multipart::Part::bytes(b"def".to_vec()).file_name("b.png"),
                        ),
                )
        } else {
            s.http
                .post(format!("{}/v1/images/generations", s.base))
                .json(&json!({"model":"Paint","prompt":prompt}))
        };
        let reply = req.bearer_auth("client").send().await.unwrap();
        let code = reply.status();
        let raw = reply.text().await.unwrap();
        assert_eq!(code, status, "{prompt} {raw}");
        let log = calls.lock().unwrap();
        assert_eq!(log.len(), if status == 200 { 2 } else { 1 });
        if status == 200 {
            let data: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                data["data"][0]["b64_json"],
                if prompt == "draw" { "YWJj" } else { "eHl6" }
            );
            assert!(data["created"].is_number());
        }
    }
    task.abort();
}
#[tokio::test]
async fn cancelled_responses_close_bridges_and_preserve_explicit_errors() {
    use axum::{Json, Router, body::Body, response::IntoResponse};
    use std::time::Duration;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router=Router::new().fallback(|Json(v):Json<Value>|async move{
        let failed=v["temperature"]==1;
        let kind=if failed{"response.failed"}else{"response.cancelled"};
        let mut reply=json!({"status":if failed{"failed"}else{"cancelled"},"id":"r","output":[],"metadata":{"private":"not-for-error"}});
        if failed {reply["error"]=json!({"type":"api_error","code":"station_error","message":"station ended response"});}
        if v["stream"]!=true{return Json(reply).into_response();}
        let data=json!({"response":reply});
        let stream=async_stream::stream! {
            yield Ok::<_,std::io::Error>(format!("event: {kind}\ndata: {data}\n\n"));
            std::future::pending::<()>().await;
        };
        ([("content-type","text/event-stream")],Body::from_stream(stream)).into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{max_concurrency: 1, upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
    ));
    s.apply_runtime_setting("YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES", "0")
        .await;
    for target in ["chat/completions", "messages"] {
        for stream in [false, true] {
            for failed in [false, true] {
                let raw=s.http.post(format!("{}/v1/{target}",s.base)).timeout(Duration::from_secs(2)).bearer_auth("client").json(&json!({"model":"Demo","stream":stream,"temperature":if failed{1}else{0},"max_tokens":16,"messages":[{"role":"user","content":"hi"}]})).send().await.unwrap().text().await.unwrap();
                assert!(
                    !raw.contains("not-for-error")
                        && !raw.contains("message_stop")
                        && !raw.contains("\"finish_reason\":\"stop\""),
                    "{raw}"
                );
                let answer: Value = if stream {
                    let events = raw
                        .lines()
                        .filter_map(|s| s.strip_prefix("data: "))
                        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
                        .filter(|e| e["error"].is_object())
                        .collect::<Vec<_>>();
                    assert_eq!(events.len(), 1, "{raw}");
                    events[0].clone()
                } else {
                    serde_json::from_str(&raw).unwrap()
                };
                assert_eq!(
                    answer["error"]["code"],
                    if failed {
                        "station_error"
                    } else {
                        "response_cancelled"
                    },
                    "{raw}"
                );
            }
        }
    }
    task.abort();
}
#[tokio::test]
async fn native_stream_closes_on_split_terminal_and_keeps_wire_bytes() {
    use axum::{Router, body::Body, http::Uri, response::IntoResponse};
    use std::time::Duration;
    const PREFIX: &str = ": keepalive\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"[DONE]\"},\"finish_reason\":\"stop\"}]}\r\n\r\n";
    fn ending(path: &str) -> &'static str {
        match path {
            "/v1/responses" => {
                "event: response.incomplete\r\ndata: {\"response\":{\"status\":\"incomplete\"}}\r\n\r\n"
            }
            "/v1/messages" => "data: {\"type\":\"message_stop\"}\r\n\r\n",
            "/v1/chat/completions" => {
                "data: {\"choices\":[],\"usage\":{\"total_tokens\":9}}\r\n\r\ndata: [DONE]\r\n\r\n"
            }
            _ => panic!("unexpected path"),
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().fallback(|uri: Uri| async move {
        let tail = ending(uri.path());
        let stream = async_stream::stream! {
            yield Ok::<_,std::io::Error>(PREFIX);
            for chunk in tail.as_bytes()[..tail.len()-1].chunks(3) {yield Ok(std::str::from_utf8(chunk).unwrap());tokio::task::yield_now().await;}
            tokio::time::sleep(Duration::from_millis(15)).await;
            yield Ok("\n: after completion\r\n\r\n");
            std::future::pending::<()>().await;
        };
        (
            [("content-type", "text/event-stream")],
            Body::from_stream(stream),
        )
            .into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for (wire, path) in [
        ("openai/responses", "/v1/responses"),
        ("anthropic", "/v1/messages"),
        ("openai/chat", "/v1/chat/completions"),
    ] {
        let s = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{max_concurrency: 1, upstream_protocol_mode: fixed, upstream_url_surface: {wire}}}\n"
        ));
        let body = if wire == "openai/responses" {
            json!({"model":"Demo","stream":true,"input":"hi"})
        } else {
            json!({"model":"Demo","stream":true,"max_tokens":16,"messages":[{"role":"user","content":"hi"}]})
        };
        for _ in 0..2 {
            let raw = s
                .http
                .post(format!("{}{path}", s.base))
                .timeout(Duration::from_secs(2))
                .bearer_auth("client")
                .json(&body)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap();
            if wire == "openai/responses" {
                let text = String::from_utf8(raw.to_vec()).unwrap();
                assert!(text.starts_with("event: response.created\n"), "{text}");
                assert!(text.find(PREFIX).is_some(), "{text}");
                assert!(text.contains("event: response.failed"), "{text}");
                assert!(
                    text.contains("\"code\":\"upstream_stream_incomplete\""),
                    "{text}"
                );
                assert!(!text.contains("response.incomplete"), "{text}");
            } else {
                assert_eq!(
                    raw.as_ref(),
                    format!("{PREFIX}{}", ending(path)).as_bytes(),
                    "{wire}"
                );
            }
        }
    }
    task.abort();
}
#[tokio::test]
async fn terminal_event_releases_bridge_without_waiting_for_http_eof() {
    use axum::{Router, body::Body, http::Uri, response::IntoResponse};
    use std::time::Duration;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = gate.clone();
    let observed = entered.clone();
    let router=Router::new().fallback(move |uri:Uri|{let release=release.clone();let observed=observed.clone();async move {
        let payload=match uri.path(){
            "/v1/responses"=>"event: response.completed\ndata: {\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n",
            "/v1/messages"=>"event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"}}\n\nevent: message_stop\ndata: {}\n\n",
            "/v1/chat/completions"=>"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n",
            _=>panic!("unexpected endpoint")
        };
        let stream=async_stream::stream! {
            observed.notify_one();release.notified().await;
            yield Ok::<_,std::io::Error>(payload);
            std::future::pending::<()>().await;
        };
        ([("content-type","text/event-stream")],Body::from_stream(stream)).into_response()}});
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for wire in ["openai/responses", "anthropic", "openai/chat"] {
        let s = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{max_concurrency: 1, upstream_protocol_mode: fixed, upstream_url_surface: {wire}}}\n"
        ));
        let (target, body) = if wire == "openai/chat" {
            (
                "responses",
                json!({"model":"Demo","stream":true,"input":"hi"}),
            )
        } else {
            (
                "chat/completions",
                json!({"model":"Demo","stream":true,"messages":[{"role":"user","content":"hi"}]}),
            )
        };
        let request = || {
            s.http
                .post(format!("{}/v1/{target}", s.base))
                .bearer_auth("client")
                .json(&body)
                .send()
        };
        let first = request();
        tokio::pin!(first);
        tokio::select! {
            result=&mut first=>panic!("request finished before first frame: {result:?}"),
            _=entered.notified()=>(),
            _=tokio::time::sleep(Duration::from_secs(2))=>panic!("upstream did not receive request"),
        }
        let mut second = Box::pin(request());
        let blocked = tokio::time::timeout(Duration::from_millis(100), &mut second).await;
        if let Ok(reply) = blocked {
            assert!(!reply.unwrap().status().is_success());
        }
        drop(second);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), entered.notified())
                .await
                .is_err(),
            "second request reached a busy deployment"
        );
        gate.notify_one();
        let raw = tokio::time::timeout(Duration::from_secs(2), async {
            first
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap()
        })
        .await
        .unwrap();
        assert!(raw.contains("[DONE]") || raw.contains("response.completed"));
        gate.notify_one();
        {
            let raw = tokio::time::timeout(Duration::from_secs(2), async {
                s.http
                    .post(format!("{}/v1/{target}", s.base))
                    .bearer_auth("client")
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .text()
                    .await
                    .unwrap()
            })
            .await
            .expect("bridge waited for transport EOF");
            if target == "responses" {
                assert_eq!(raw.matches("event: response.completed").count(), 1, "{raw}");
                assert!(raw.contains("\"total_tokens\":5"), "{raw}");
            } else {
                assert_eq!(raw.matches("data: [DONE]").count(), 1, "{raw}");
                assert!(raw.contains("\"finish_reason\":\"stop\""), "{raw}");
            }
        }
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .unwrap();
    }
    task.abort();
}
#[tokio::test]
async fn sse_envelope_names_drive_deltas_terminals_and_failures() {
    use axum::{Json, Router, http::Uri};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router=Router::new().fallback(|uri:Uri,Json(v):Json<Value>|async move{
        let fail=v["temperature"]==1;
        let mut frames=String::new();
        let mut emit=|name:&str,data:Value|frames.push_str(&format!(": heartbeat\r\nevent: {name}\r\ndata: {data}\r\n\r\n"));
        match uri.path(){
            "/v1/responses"=>{
                emit("response.created",json!({"response":{"id":"r"}}));
                emit("response.output_text.delta",json!({"output_index":0,"content_index":0,"delta":"hello"}));
                if fail {emit("response.failed",json!({"response":{"error":{"type":"api_error","message":"station failure"}}}));}
                else {emit("response.completed",json!({"response":{"status":"completed","output":[],"usage":{"input_tokens":3,"output_tokens":2}}}));}
            },
            "/v1/messages"=>{
                emit("message_start",json!({"message":{"id":"m","usage":{"input_tokens":3}}}));
                emit("content_block_start",json!({"index":0,"content_block":{"type":"text","text":""}}));
                emit("content_block_delta",json!({"index":0,"delta":{"type":"text_delta","text":"hello"}}));
                if fail {emit("error",json!({"message":"station failure"}));}
                else {emit("content_block_stop",json!({"index":0}));emit("message_delta",json!({"delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}));emit("message_stop",json!({}));}
            },_=>panic!("unexpected upstream")
        }
        ([("content-type","text/event-stream")],frames)
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for wire in ["openai/responses", "anthropic"] {
        let s = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: {wire}}}\n"
        ));
        for fail in [false, true] {
            let raw=s.http.post(format!("{}/v1/chat/completions",s.base)).bearer_auth("client").json(&json!({"model":"Demo","messages":[{"role":"user","content":"hi"}],"stream":true,"temperature":if fail{1}else{0}})).send().await.unwrap().text().await.unwrap();
            let events = raw
                .lines()
                .filter_map(|l| l.strip_prefix("data: "))
                .filter(|s| *s != "[DONE]")
                .map(|s| serde_json::from_str::<Value>(s).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                events
                    .iter()
                    .filter_map(|e| e["choices"][0]["delta"]["content"].as_str())
                    .collect::<String>(),
                "hello",
                "{raw}"
            );
            if fail {
                assert!(
                    events
                        .iter()
                        .any(|e| e["error"]["message"] == "station failure"),
                    "{raw}"
                );
                assert!(
                    !events
                        .iter()
                        .any(|e| e["choices"][0]["finish_reason"] == "stop")
                );
            } else {
                assert_eq!(
                    events.last().unwrap()["choices"][0]["finish_reason"],
                    "stop",
                    "{raw}"
                );
                assert_eq!(events.last().unwrap()["usage"]["total_tokens"], 5);
                assert!(raw.ends_with("data: [DONE]\n\n"));
            }
        }
    }
    task.abort();
}
#[tokio::test]
async fn usage_details_survive_protocol_and_stream_conversion() {
    use axum::{Json, Router, http::Uri, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router=Router::new().fallback(|uri:Uri,Json(v):Json<Value>|async move{
        if uri.path()!="/v1/chat/completions" || v["stream"]!=true { assert!(v.get("stream_options").is_none(),"{v}"); }
        let (reply,events)=match uri.path(){
            "/v1/messages"=>{
                let initial=json!({"input_tokens":4,"cache_read_input_tokens":7,"cache_creation_input_tokens":2,"output_tokens":0});
                let mut full=initial.clone();full["output_tokens"]=5.into();
                (json!({"type":"message","id":"m","content":[],"stop_reason":"end_turn","usage":full}),vec![json!({"type":"message_start","message":{"id":"m","content":[],"usage":initial}}),json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),json!({"type":"message_stop"})])
            },
            "/v1/chat/completions"=>{
                if v["stream"]==true {assert_eq!(v["stream_options"]["include_usage"],true,"{v}");}
                let usage=json!({"prompt_tokens":13,"completion_tokens":5,"total_tokens":18,"prompt_tokens_details":{"cache_read_tokens":7,"cache_creation_tokens":2},"completion_tokens_details":{"reasoning_tokens":3}});
                (json!({"id":"c","choices":[{"message":{"content":"yes"},"finish_reason":"stop"}],"usage":usage}),vec![json!({"id":"c","choices":[{"delta":{"content":"yes"},"finish_reason":"stop"}]}),json!({"choices":[],"usage":{"prompt_tokens":13,"prompt_tokens_details":{"cached_tokens":7},"completion_tokens_details":{"reasoning_tokens":1}}}),json!({"choices":[],"usage":{"completion_tokens":5,"total_tokens":18,"prompt_tokens_details":{"cache_creation_tokens":2},"completion_tokens_details":{"reasoning_tokens":3}}})])
            },
            "/v1/responses"=>{
                let response=json!({"id":"r","status":"completed","output":[],"usage":{"input_tokens":13,"output_tokens":5,"total_tokens":18,"input_tokens_details":{"cache_read_tokens":7,"cache_write_tokens":2},"output_tokens_details":{"reasoning_tokens":3}}});
                let first=json!({"type":"response.created","response":{"id":"r","usage":{"input_tokens":13,"input_tokens_details":{"cache_read_tokens":7},"output_tokens_details":{"reasoning_tokens":1}}}});
                let mut last=response.clone();
                last["usage"]["input_tokens_details"]["cache_read_tokens"]=Value::Null;
                (response,vec![first,json!({"type":"response.completed","response":last})])
            },_=>panic!("unexpected upstream")
        };
        if v["stream"]!=true{return Json(reply).into_response();}
        let mut body=events.iter().map(|e|format!("data: {e}\n\n")).collect::<String>();body.push_str("data: [DONE]\n\n");
        ([("content-type","text/event-stream")],body).into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for (wire, target) in [
        ("openai/chat", "responses"),
        ("openai/responses", "chat/completions"),
        ("openai/chat", "messages"),
        ("openai/responses", "messages"),
        ("anthropic", "responses"),
        ("anthropic", "chat/completions"),
    ] {
        let server = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: {wire}}}\n"
        ));
        for (stream, include) in [(false, false), (true, true), (true, false)] {
            if stream && !include && target != "chat/completions" {
                continue;
            }
            let mut body = json!({"model":"Demo","stream":stream});
            if target == "responses" {
                body["input"] = "hi".into()
            } else {
                if target == "chat/completions" && stream {
                    body["stream_options"] = json!({"include_usage":include});
                }
                body["messages"] = json!([{"role":"user","content":"hi"}]);
                if target == "messages" {
                    body["max_tokens"] = 16.into();
                }
            }
            let raw = server
                .http
                .post(format!("{}/v1/{target}", server.base))
                .bearer_auth("client")
                .json(&body)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            let usage = if stream {
                let events = raw
                    .lines()
                    .filter_map(|l| l.strip_prefix("data: "))
                    .filter(|s| *s != "[DONE]")
                    .map(|s| serde_json::from_str::<Value>(s).unwrap())
                    .collect::<Vec<_>>();
                if target == "chat/completions" {
                    assert!(raw.ends_with("data: [DONE]\n\n"));
                    if !include {
                        assert!(events.iter().all(|e| e.get("usage").is_none()));
                        assert_eq!(
                            events.last().unwrap()["choices"][0]["finish_reason"],
                            "stop"
                        );
                        continue;
                    }
                    assert_eq!(events.last().unwrap()["choices"], json!([]), "{raw}");
                    assert_eq!(
                        events[events.len() - 2]["choices"][0]["finish_reason"],
                        "stop"
                    );
                    assert!(
                        events[..events.len() - 1]
                            .iter()
                            .all(|e| e.get("usage") == Some(&Value::Null))
                    );
                }
                match target {
                    "responses" => events.last().unwrap()["response"]["usage"].clone(),
                    "messages" => {
                        if wire == "openai/chat" {
                            let first = &events[0]["message"]["usage"];
                            assert_eq!(first["input_tokens"], 0);
                            assert_eq!(first["output_tokens"], 0);
                            assert!(first.get("cache_creation_input_tokens").is_none());
                        }
                        events[events.len() - 2]["usage"].clone()
                    }
                    _ => events.last().unwrap()["usage"].clone(),
                }
            } else {
                serde_json::from_str::<Value>(&raw).unwrap()["usage"].clone()
            };
            if target == "messages" {
                assert_eq!(usage["cache_creation_input_tokens"], 2);
                assert_eq!(usage["input_tokens"], 4, "{wire} {raw}");
                assert_eq!(usage["cache_read_input_tokens"], 7);
                assert_eq!(usage["output_tokens"], 5);
            } else {
                let (i, o) = if target == "responses" {
                    ("input_tokens", "output_tokens")
                } else {
                    ("prompt_tokens", "completion_tokens")
                };
                assert_eq!(usage[i], 13, "{wire} {raw}");
                assert_eq!(usage[o], 5);
                assert_eq!(usage["total_tokens"], 18);
                assert_eq!(usage[format!("{i}_details")]["cached_tokens"], 7);
                assert_eq!(usage[format!("{i}_details")]["cache_write_tokens"], 2);
                if wire != "anthropic" {
                    assert_eq!(usage[format!("{o}_details")]["reasoning_tokens"], 3);
                }
            }
        }
    }
    task.abort();
}
#[tokio::test]
async fn bridge_preserves_filtered_and_truncated_terminals() {
    use axum::{Json, Router, http::Uri, response::IntoResponse};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let upstream=Router::new().fallback(|uri:Uri,Json(v):Json<Value>|async move{
        let filtered=v["temperature"]==1;
        let chat=uri.path().ends_with("/chat/completions");
        let finish=if filtered{"content_filter"}else{"length"};
        let reason=if filtered{"content_filter"}else{"max_messages"};
        let response=json!({"id":"r","status":"incomplete","incomplete_details":{"reason":reason},"output":[{"type":"message","content":[{"type":"output_text","text":"partial"}]}]});
        if v["stream"]!=true {return Json(if chat{json!({"id":"c","choices":[{"message":{"content":"partial"},"finish_reason":finish}]})}else{response}).into_response();}
        let event=if chat{json!({"id":"c","choices":[{"delta":{"content":"partial"},"finish_reason":finish}]})}else{json!({"type":"response.incomplete","response":response})};
        ([("content-type","text/event-stream")],format!("data: {event}\n\ndata: [DONE]\n\n")).into_response()
    });
    let task = tokio::spawn(async move { axum::serve(l, upstream).await.unwrap() });
    for (wire, target) in [
        ("responses", "chat/completions"),
        ("responses", "messages"),
        ("chat", "responses"),
    ] {
        let s = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/{wire}}}\n"
        ));
        for stream in [false, true] {
            for filtered in [false, true] {
                let mut body =
                    json!({"model":"Demo","stream":stream,"temperature":if filtered{1}else{0}});
                if target == "responses" {
                    body["input"] = "hi".into()
                } else {
                    body["messages"] = json!([{"role":"user","content":"hi"}]);
                    if target == "messages" {
                        body["max_tokens"] = 16.into();
                    }
                }
                let raw = s
                    .http
                    .post(format!("{}/v1/{target}", s.base))
                    .bearer_auth("client")
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                assert!(raw.contains("partial"), "{raw}");
                let result: Value = if stream {
                    let events = raw
                        .lines()
                        .filter_map(|l| l.strip_prefix("data: "))
                        .filter(|l| *l != "[DONE]")
                        .map(|v| serde_json::from_str::<Value>(v).unwrap())
                        .collect::<Vec<_>>();
                    match target {
                        "messages" => {
                            assert_eq!(events.last().unwrap()["type"], "message_stop");
                            events[events.len() - 2]["delta"].clone()
                        }
                        "responses" => {
                            assert_eq!(events.last().unwrap()["type"], "response.incomplete");
                            events.last().unwrap()["response"].clone()
                        }
                        _ => {
                            assert!(raw.ends_with("data: [DONE]\n\n"));
                            events.last().unwrap().clone()
                        }
                    }
                } else {
                    serde_json::from_str(&raw).unwrap()
                };
                match target {
                    "chat/completions" => assert_eq!(
                        result["choices"][0]["finish_reason"],
                        if filtered { "content_filter" } else { "length" },
                        "{raw}"
                    ),
                    "messages" => assert_eq!(
                        result["stop_reason"],
                        if filtered { "refusal" } else { "max_tokens" },
                        "{raw}"
                    ),
                    _ => {
                        assert_eq!(result["status"], "incomplete");
                        assert_eq!(
                            result["incomplete_details"]["reason"],
                            if filtered {
                                "content_filter"
                            } else {
                                "max_output_tokens"
                            },
                            "{raw}"
                        );
                    }
                }
            }
        }
    }
    task.abort();
}
#[tokio::test]
async fn tools_stream_and_interrupt() {
    use axum::{Json, Router, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream=Router::new().route("/v1/chat/completions",axum::routing::post(|Json(v):Json<Value>|async move{assert_eq!(v["tools"][0]["function"]["name"],"city");assert_eq!(v["messages"][1]["tool_call_id"],"old");let call=json!({"index":0,"type":"function","id":"c1","function":{"name":"city","arguments":"{\"x\":3}"}});if v["stream"]!=true{return Json(json!({"id":"id","choices":[{"message":{"tool_calls":[call]},"finish_reason":"tool_calls"}]})).into_response()}let mut body=format!("data: {}\r\n\r\n",json!({"id":"id","choices":[{"delta":{"tool_calls":[call]}}]}));if v["temperature"]!=0{body+=&format!("data: {}\n\ndata: [DONE]\n\n",json!({"choices":[{"delta":{},"finish_reason":if v["temperature"]==1{"length"}else{"tool_calls"}}],"usage":{"prompt_tokens":3,"completion_tokens":5}}))}([("content-type","text/event-stream")],body).into_response()}));
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Test\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
    ));
    for t in 0..4 {
        let r=s.http.post(format!("{}/v1/responses",s.base)).bearer_auth("client").json(&json!({"model":"Test","temperature":t,"stream":t!=3,"tools":[{"type":"function","name":"city","parameters":{"type":"object"}}],"input":[{"type":"function_call","call_id":"old","name":"city","arguments":"{}"},{"type":"function_call_output","call_id":"old","output":"done"}]})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let body = r.text().await.unwrap();
        if t == 3 {
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["output"][0]["call_id"], "c1");
            continue;
        }
        let frames: Vec<Value> = body
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|d| serde_json::from_str(d).unwrap())
            .collect();
        assert_eq!(frames[0]["type"], "response.created");
        let end = frames.last().unwrap();
        assert_eq!(
            end["type"],
            [
                "response.failed",
                "response.incomplete",
                "response.completed"
            ][t]
        );
        if t != 0 {
            assert_eq!(end["response"]["usage"]["total_tokens"], 8);
            assert_eq!(end["response"]["output"][0]["arguments"], "{\"x\":3}");
        }
    }
}

#[tokio::test]
async fn webdav_probe_uses_propfind_and_head_without_writing() {
    use axum::{
        Router,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};
    for (privilege, writable) in [("", false), ("<d:privilege><d:write/></d:privilege>", true)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let router = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let seen = seen.clone();
            let privilege = privilege.to_owned();
            async move {
                seen.lock().unwrap().push(method.to_string());
                match method {
                    Method::HEAD => {
                        assert_eq!(uri.path(), "/folder/config.json");
                        (StatusCode::OK, [("content-length", "123")]).into_response()
                    }
                    _ => {
                        assert_eq!(method.as_str(), "PROPFIND");
                        assert_eq!(headers["depth"], "0");
                        assert_eq!(uri.path(), "/folder/");
                        (
                            StatusCode::MULTI_STATUS,
                            format!(
                                r#"<d:multistatus xmlns:d="DAV:"><d:response><d:propstat><d:prop><d:current-user-privilege-set><d:privilege><d:read/></d:privilege>{privilege}</d:current-user-privilege-set></d:prop></d:propstat></d:response></d:multistatus>"#
                            ),
                        )
                            .into_response()
                    }
                }
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("webdav-sync.json");
        fs::write(
            &settings,
            json!({
                "url": format!(
                    "http://{}/folder/config.json?x-vercel-protection-bypass:secret-value",
                        address
                )
            })
            .to_string(),
        )
        .unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_young-router"));
        cmd.env_remove("LITELLM_WEBDAV_URL")
            .env_remove("LITELLM_WEBDAV_USERNAME")
            .env_remove("LITELLM_WEBDAV_PASSWORD")
            .env("LITELLM_WEBDAV_SYNC_SETTINGS", settings)
            .arg("webdav-probe")
            .arg("--runtime-root")
            .arg(dir.path());
        let out = tokio::task::spawn_blocking(move || cmd.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("configured remote file"), "{stdout}");
        assert!(
            stdout.contains("x-vercel-protection-bypass=***"),
            "{stdout}"
        );
        assert!(!stdout.contains("secret-value"), "{stdout}");
        assert!(!stdout.contains(".young-router-probe"), "{stdout}");
        assert_eq!(*calls.lock().unwrap(), ["PROPFIND", "HEAD"]);
        assert!(
            !dir.path()
                .join(".litellm-runtime/webdav-probe-cleanup.json")
                .exists()
        );
        if writable {
            assert!(stdout.contains("Collection: writable"), "{stdout}");
        } else {
            assert!(stdout.contains("Collection is read-only"), "{stdout}");
        }
        task.abort();
    }
}
#[tokio::test]
async fn webdav_probe_falls_back_to_get_when_head_is_refused() {
    use axum::{
        Router,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let shared = calls.clone();
    let router = Router::new().fallback(
        move |method: Method, uri: Uri, h: HeaderMap| {
            let shared = shared.clone();
            async move {
                shared.lock().unwrap().push(method.to_string());
                match method {
                    method if method.as_str() == "PROPFIND" => {
                        assert_eq!(uri.path(), "/folder/");
                        assert_eq!(h["depth"], "0");
                        (
                            StatusCode::MULTI_STATUS,
                            r#"<d:multistatus xmlns:d="DAV:"><d:response><d:propstat><d:prop><d:current-user-privilege-set><d:privilege><d:read/></d:privilege></d:current-user-privilege-set></d:prop></d:propstat></d:response></d:multistatus>"#,
                        )
                            .into_response()
                    }
                    Method::HEAD => {
                        assert_eq!(uri.path(), "/folder/config.json");
                        StatusCode::METHOD_NOT_ALLOWED.into_response()
                    }
                    Method::GET => {
                        assert_eq!(uri.path(), "/folder/config.json");
                        (StatusCode::OK, "bundle").into_response()
                    }
                    _ => panic!("probe must not write: {method}"),
                }
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("webdav-sync.json");
    fs::write(
        &settings,
        json!({"url":format!("http://{address}/folder/config.json")}).to_string(),
    )
    .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_young-router"));
    cmd.env_remove("LITELLM_WEBDAV_URL")
        .env_remove("LITELLM_WEBDAV_USERNAME")
        .env_remove("LITELLM_WEBDAV_PASSWORD")
        .env("LITELLM_WEBDAV_SYNC_SETTINGS", &settings)
        .arg("webdav-probe")
        .arg("--runtime-root")
        .arg(dir.path());
    let out = tokio::task::spawn_blocking(move || cmd.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("configured remote file"), "{stdout}");
    assert!(stdout.contains("verified with GET instead"), "{stdout}");
    assert_eq!(*calls.lock().unwrap(), ["PROPFIND", "HEAD", "GET"]);
    task.abort();
}
#[tokio::test]
async fn webdav_backoff_survives_server_restart_and_bounds_retry_windows() {
    use axum::{Router, http::StatusCode, response::IntoResponse};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    for mode in ["body", "seconds", "date"] {
        let started = chrono::Utc::now().timestamp();
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/config.json?fixture=redact&token=fixture-secret",
            listener.local_addr().unwrap()
        );
        let deadline = chrono::Utc::now() + chrono::Duration::hours(2);
        let router = Router::new().fallback(move || {
            calls.fetch_add(1, SeqCst);
            async move {
                match mode {
                    "body" => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "<error><code>BlockedTemporarily</code></error>",
                    )
                        .into_response(),
                    "seconds" => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [("retry-after", "43200")],
                        "<error><code>BlockedTemporarily</code></error>",
                    )
                        .into_response(),
                    _ => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(
                            "retry-after",
                            deadline.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
                        )],
                        "<error><code>BlockedTemporarily</code></error>",
                    )
                        .into_response(),
                }
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("router.yaml"),
            include_str!("../config.example.yaml"),
        )
        .unwrap();
        fs::create_dir_all(dir.path().join(".litellm-runtime")).unwrap();
        fs::write(
            dir.path().join(".litellm-runtime/webdav-sync.enabled"),
            "1\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("webdav-sync.json"),
            json!({"url":url}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.path().join(".litellm-runtime/webdav-sync-state.json"),
            json!({"updated_at":"2026-01-01T00:00:00Z"}).to_string(),
        )
        .unwrap();
        let mut s = Server::launch(dir);
        let status = s
            .dir
            .path()
            .join(".litellm-runtime")
            .join("webdav-sync-status.json");
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while !status.is_file() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "mode={mode} requests={} files={:?}",
                count.load(SeqCst),
                fs::read_dir(s.dir.path())
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect::<Vec<_>>()
            )
        });
        let raw = fs::read_to_string(&status).unwrap();
        assert!(raw.contains("fixture=redact"), "{raw}");
        assert!(raw.contains("token=***"), "{raw}");
        assert!(!raw.contains("fixture-secret"), "{raw}");
        let saved: Value = serde_json::from_str(&raw).unwrap();
        let until = saved["blocked_until"].as_i64().unwrap();
        let now = chrono::Utc::now().timestamp();
        assert!(until >= started + 21600 - 5, "{mode}: {until}");
        assert!(until <= now + 21600 + 5, "{mode}: {until}");
        s.child.kill().unwrap();
        s.child.wait().unwrap();
        let dir = std::mem::replace(&mut s.dir, tempfile::tempdir().unwrap());
        drop(s);
        // A fresh CLI process reads the same state file and must refuse the probe
        // synchronously, before issuing a second request to the server.
        let output = Command::new(env!("CARGO_BIN_EXE_young-router"))
            .env_remove("LITELLM_WEBDAV_URL")
            .env_remove("LITELLM_WEBDAV_USERNAME")
            .env_remove("LITELLM_WEBDAV_PASSWORD")
            .env(
                "LITELLM_WEBDAV_SYNC_SETTINGS",
                dir.path().join("webdav-sync.json"),
            )
            .arg("webdav-probe")
            .arg("--runtime-root")
            .arg(dir.path())
            .arg("--config")
            .arg(dir.path().join("router.yaml"))
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("temporarily blocked"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(count.load(SeqCst), 1, "{mode}");
        task.abort();
    }
}
#[tokio::test]
async fn webdav_ipc_probe_uses_unsaved_candidate_without_committing() {
    use axum::{
        Router,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    let router=Router::new().fallback(move|method:Method,uri:Uri,h:HeaderMap|{let observed=observed.clone();async move{
        assert!(!h.contains_key("authorization"));observed.lock().unwrap().push(method.to_string());
        let mode=uri.path().split('/').nth(1).unwrap();
        if method==Method::HEAD {assert!(uri.path().ends_with("/young-router-config.json"));return match mode {"denied"=>StatusCode::UNAUTHORIZED,"refused"=>StatusCode::METHOD_NOT_ALLOWED,_=>StatusCode::NOT_FOUND}.into_response();}
        assert_eq!(method.as_str(),"PROPFIND");assert_eq!(h["depth"],"0");assert_eq!(uri.path(),format!("/{mode}/"));
        if mode=="missing"{return StatusCode::NOT_FOUND.into_response();}
        let privilege=if mode=="write"{"<d:privilege><d:write/></d:privilege>"}else{""};
        (StatusCode::MULTI_STATUS,format!(r#"<d:multistatus xmlns:d="DAV:"><d:response><d:propstat><d:prop><d:current-user-privilege-set><d:privilege><d:read/></d:privilege>{privilege}</d:current-user-privilege-set></d:prop></d:propstat></d:response></d:multistatus>"#)).into_response()
    }});
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(include_str!("../config.example.yaml"));
    let cookie = s.login_cookie().await;
    fs::write(
        s.dir.path().join(".litellm-runtime/webdav-sync-state.json"),
        json!({"action":"pull","updated_at":"2026-01-02T00:00:00Z"}).to_string(),
    )
    .unwrap();
    let file = s.dir.path().join("webdav-sync.json");
    let saved=json!({"url":"https://saved.invalid/","username":"demo","password":"fixture-private","sync_interval_minutes":0}).to_string();
    fs::write(&file, &saved).unwrap();
    let status = s
        .dir
        .path()
        .join(".litellm-runtime/webdav-sync-status.json");
    for mode in ["read", "write", "missing", "refused", "denied"] {
        let reply = s
            .ipc(
                &cookie,
                "probe",
                json!({"domain":"webdav","values":{"url":format!("{base}/{mode}/")}}),
            )
            .await;
        assert_eq!(reply["result"]["ok"], mode != "denied", "{reply}");
        assert_eq!(reply["result"]["protocols"], json!(["webdav"]));
        if mode != "denied" {
            assert_eq!(
                reply["result"]["writable"],
                !matches!(mode, "read" | "refused")
            );
        }
        if mode == "missing" {
            assert_eq!(
                reply["result"]["detail"],
                "WebDAV collection does not exist yet"
            );
        }
        if mode == "refused" {
            assert_eq!(reply["result"]["detail"], "WebDAV collection is read-only");
        }
        assert!(!status.exists());
    }
    let staged=s.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"webdav","type":"patch","payload":{"url":format!("{base}/read/")}}})).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let staged_snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        staged_snapshot["result"]["snapshot"]["domains"]["webdav"]["password_configured"],
        false
    );
    let reply = s.ipc(&cookie, "probe", json!({"domain":"webdav"})).await;
    assert_eq!(reply["result"]["writable"], false);
    assert_eq!(fs::read_to_string(file).unwrap(), saved);
    let record: Value = serde_json::from_slice(&fs::read(status).unwrap()).unwrap();
    assert_eq!(record["ok"], true);
    assert_eq!(*calls.lock().unwrap(), ["PROPFIND", "HEAD"].repeat(6));
    let snap = s.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snap["result"]["snapshot"]["domains"]["webdav"]["last_sync"]["action"],
        "pull"
    );
    assert_eq!(snap["result"]["snapshot"]["webdav"]["last_probe"], "ok");
    task.abort();
}
#[tokio::test]
async fn webdav_settings_apply_reload_and_conflicts() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let file = s.dir.path().join("webdav-sync.json");
    let marker = s.dir.path().join(".litellm-runtime/webdav-sync.enabled");
    fs::write(
        &file,
        json!({"password":"private-fixture","sync_interval_minutes":0}).to_string(),
    )
    .unwrap();
    let stage=s.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"webdav","type":"patch","payload":{"values":{"enabled":true,"url":"https://fixture.invalid/","timeout":7}}}})).await;
    assert_eq!(stage["ok"], true, "{stage}");
    let staged_snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        staged_snapshot["result"]["snapshot"]["drafts"]["webdav"]["dirty"],
        true
    );
    assert!(!stage.to_string().contains("private-fixture"));
    assert!(!marker.exists());
    assert!(
        !fs::read_to_string(&file)
            .unwrap()
            .contains("fixture.invalid")
    );
    let applied = s
        .ipc(&cookie, "apply", json!({"revision":1,"domains":["webdav"]}))
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let applied_snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        applied_snapshot["result"]["snapshot"]["drafts"]["webdav"]["dirty"],
        false
    );
    assert!(marker.exists());
    let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved["password"], "private-fixture");
    assert_eq!(saved["timeout_seconds"], 7);
    let edit = s
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":2,"action":{"domain":"webdav","type":"disable"}}),
        )
        .await;
    assert_eq!(edit["result"]["revision"], 3);
    fs::write(
        &file,
        r#"{"username":"external","sync_interval_minutes":0}"#,
    )
    .unwrap();
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let view = &snapshot["result"]["snapshot"];
    assert_eq!(view["drafts"]["webdav"]["dirty"], true, "{snapshot}");
    assert_eq!(view["drafts"]["webdav"]["base_revision"], 2);
    assert_eq!(view["drafts"]["webdav"]["validation"]["valid"], true);
    assert_eq!(view["drafts"]["providers_models"]["dirty"], false);
    assert_eq!(view["disk"]["webdav"]["changed"], true);
    assert_eq!(view["domains"]["webdav"]["enabled"], false);
    assert!(!snapshot.to_string().contains("private-fixture"));
    let conflict = s
        .ipc(&cookie, "apply", json!({"revision":3,"domains":["webdav"]}))
        .await;
    assert_eq!(conflict["error"]["code"], "revision_conflict", "{conflict}");
    assert!(marker.exists());
    let reload = s
        .ipc(&cookie, "reload", json!({"revision":3,"domain":"webdav"}))
        .await;
    assert_eq!(reload["ok"], true, "{reload}");
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let view = &snapshot["result"]["snapshot"];
    assert_eq!(view["drafts"]["webdav"]["dirty"], false);
    assert_eq!(view["disk"]["webdav"]["changed"], false);
    assert_eq!(view["domains"]["webdav"]["username"], "external");
    assert_eq!(view["domains"]["webdav"]["enabled"], true);
}
#[tokio::test]
async fn webdav_snapshot_reports_committed_settings_without_password() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let root = s.dir.path();
    let runtime = root.join(".litellm-runtime");
    fs::create_dir_all(&runtime).unwrap();
    let settings = root.join("webdav-sync.json");
    fs::write(&settings,json!({"url":"https://fixture.invalid/","username":"demo","password":"fixture-private-password","sync_interval_minutes":0,"timeout_seconds":12}).to_string()).unwrap();
    let first = s.ipc(&cookie, "snapshot", json!({})).await;
    assert!(!first.to_string().contains("fixture-private-password"));
    let snap = &first["result"]["snapshot"]["domains"]["webdav"];
    assert_eq!(snap["enabled"], false, "{first}");
    assert_eq!(snap["configured"], true);
    assert_eq!(snap["password_configured"], true);
    assert_eq!(snap["timeout_seconds"].as_f64(), Some(12.));
    fs::write(runtime.join("webdav-sync.enabled"), "1").unwrap();
    fs::write(runtime.join("webdav-sync-status.json"),json!({"updated_at":"2026-01-02T00:00:00Z","action":"merge","remote_url":"fixture-private-url"}).to_string()).unwrap();
    let next = s.ipc(&cookie, "snapshot", json!({})).await;
    assert!(!next.to_string().contains("fixture-private"));
    let view = &next["result"]["snapshot"]["domains"]["webdav"];
    assert_eq!(view["enabled"], true);
    assert_eq!(view["last_sync"]["action"], "merge");
    fs::write(&settings, "{").unwrap();
    let invalid = s.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        invalid["result"]["snapshot"]["domains"]["webdav"]["error"],
        "invalid_settings"
    );
    assert!(invalid["result"]["snapshot"]["providers_models"].is_object());
}
#[tokio::test]
async fn scheduled_relay_only_download_advances_live_revision() {
    use axum::{Json, Router, routing::get};
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let config = include_str!("../config.example.yaml");
    fs::write(dir.path().join("router.yaml"), config).unwrap();
    let path = relay_fixture(dir.path());
    let mut account = json!({"version":3,"stations":[{"id":"s","type":"newapi","origin":"https://fixture.test"}],"accounts":[{"id":"a","station_id":"s","label":"Fixture","username":"fixture","type":"newapi","user_id":7,"login_status":"expired","session_issued_at":"2026-01-01T08:00:00Z","login_observed_at":"2026-01-01T13:00:00Z","session":{"access_token":"old-fixture"}}],"pending_credential_cleanups":[]});
    fs::write(&path, account.to_string()).unwrap();
    let a = &mut account["accounts"][0];
    a["user_id"] = "7".into();
    a["session_issued_at"] = "2026-01-01T10:00:00Z".into();
    a["login_observed_at"] = "2026-01-01T10:00:00Z".into();
    a["login_status"] = "signed_in".into();
    a["session"]["access_token"] = "rotated-fixture".into();
    let stamp = "2099-01-01T00:00:00Z";
    let entry = |name: &str, s: &str| json!({"path":name,"present":true,"bytes":s.len(),"mode":384,"modified_at":stamp,"sha256":format!("{:x}",Sha256::digest(s.as_bytes())),"content":s});
    let bundle = json!({"app":"young-router","version":1,"format":"json","created_at":stamp,"summary":{"providers":1,"active_models":1,"disabled_models":0},"files":[entry("config.yaml",config),{"path":"config.disabled-models.yaml","present":false},entry("relay-accounts.json",&account.to_string())]});
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    fs::create_dir_all(dir.path().join(".litellm-runtime")).unwrap();
    fs::write(
        dir.path().join(".litellm-runtime/webdav-sync.enabled"),
        "1\n",
    )
    .unwrap();
    fs::write(dir.path().join("webdav-sync.json"),json!({"url":format!("http://{}/config.json",listener.local_addr().unwrap()),"sync_interval_minutes":1}).to_string()).unwrap();
    fs::write(
        dir.path().join(".litellm-runtime/webdav-sync-state.json"),
        json!({"updated_at":"2026-01-01T00:00:00Z"}).to_string(),
    )
    .unwrap();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = gate.clone();
    let router = Router::new().route(
        "/config.json",
        get(move || {
            let gate = gate.clone();
            let bundle = bundle.clone();
            async move {
                gate.notified().await;
                Json(bundle)
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let before = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(before["result"]["snapshot"]["revision"], 0);
    assert_eq!(
        before["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["login_status"],
        "expired"
    );
    release.notify_one();
    let after = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let result = server.ipc(&cookie, "snapshot", json!({})).await;
            if result["result"]["snapshot"]["revision"] == 1 {
                break result;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        after["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["login_status"],
        "signed_in"
    );
    assert!(!after.to_string().contains("rotated-fixture"));
    assert_eq!(fs::read_to_string(path).unwrap(), account.to_string());
    assert_eq!(
        fs::read_to_string(server.dir.path().join("router.yaml")).unwrap(),
        config
    );
    let stale=server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"relay_accounts","type":"account.update","payload":{"id":"a","label":"stale"}}})).await;
    assert_eq!(stale["error"]["code"], "revision_conflict");
    task.abort();
}
#[tokio::test]
async fn scheduled_sync_respects_editor_and_publishes() {
    use axum::{Json, Router, routing::get};
    use sha2::{Digest, Sha256};
    use std::sync::Arc;
    use tokio::sync::Notify;
    for edit in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (seen, go) = (started.clone(), release.clone());
        let local = include_str!("../config.example.yaml");
        let peer = local.replace("default-chat", "FromRemote");
        let stamp = "2099-01-01T00:00:00Z";
        let bundle = json!({"app":"young-router","format":"json","version":1,"created_at":stamp,"summary":{"providers":1,"active_models":1,"disabled_models":0},"files":[{"path":"config.yaml","present":true,"mode":384,"modified_at":stamp,"content":peer,"bytes":peer.len(),"sha256":format!("{:x}",Sha256::digest(&peer))},{"path":"config.disabled-models.yaml","present":false},{"path":"relay-accounts.json","present":false}]});
        let dav = Router::new().route(
            "/young-router-config.json",
            get(move || async move {
                seen.notify_one();
                go.notified().await;
                Json(bundle)
            }),
        );
        let handle = tokio::spawn(async move { axum::serve(listener, dav).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("router.yaml"), local).unwrap();
        fs::create_dir_all(dir.path().join(".litellm-runtime")).unwrap();
        fs::write(
            dir.path().join(".litellm-runtime/webdav-sync.enabled"),
            "1\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("webdav-sync.json"),
            json!({"url":format!("http://{addr}/"),"sync_interval_minutes":1}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.path().join(".litellm-runtime/webdav-sync-state.json"),
            json!({"updated_at":"2026-01-01T00:00:00Z"}).to_string(),
        )
        .unwrap();
        let s = Server::launch(dir);
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let login = s
            .http
            .post(format!("{}/ipc/web/login", s.base))
            .json(&json!({"password":"test-pass"}))
            .send()
            .await
            .unwrap();
        let cookie = login.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert_eq!(s.catalog().await["data"][0]["id"], "default-chat");
        if edit {
            let result=s.ipc(cookie,"dispatch",json!({"revision":0,"action":{"type":"public.model_patch","domain":"providers_models","payload":{"public_model":"default-chat","new_name":"Draft"}}})).await;
            assert_eq!(result["ok"], true);
        }
        release.notify_one();
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let v = s
                    .ipc(cookie, "logs", json!({"tab":"scheduled-tasks"}))
                    .await;
                if let Some(run) = v["result"]["log"]["records"][4]["history"]
                    .as_array()
                    .and_then(|rows| rows.first())
                    && let Some(action) = run["detail"]["action"].as_str()
                {
                    break action.to_owned();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(status, if edit { "webdav_sync_unsaved" } else { "pull" });
        assert_eq!(
            s.catalog().await["data"][0]["id"],
            if edit { "default-chat" } else { "FromRemote" }
        );
        assert_eq!(
            fs::read_to_string(s.dir.path().join("router.yaml")).unwrap(),
            if edit { local } else { &peer }
        );
        if edit {
            assert_eq!(
                s.ipc(
                    cookie,
                    "apply",
                    json!({"domain":"providers_models","revision":1})
                )
                .await["ok"],
                true
            );
            assert_eq!(s.catalog().await["data"][0]["id"], "Draft");
        }
        handle.abort();
    }
}
#[tokio::test]
async fn codex_sibling_editors_share_revision_but_not_tokens() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let c = s.login_cookie().await;
    let open = |document: &str| s.ipc(&c, "editor", json!({"domain":"codex","document":document}));
    let config = open("config").await;
    let auth = open("auth").await;
    let stage = |doc: &Value, text: &str| {
        s.ipc(
            &c,
            "editor",
            json!({"editor_token":doc["result"]["editor_token"],"text":text}),
        )
    };
    let next = stage(&config, "model='first'").await;
    assert_eq!(next["ok"], true);
    assert_eq!(stage(&config, "model='replay'").await["ok"], false);
    let auth_text = r#"{"mode":"test"}"#;
    let staged = stage(&auth, auth_text).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let final_config = stage(&next, "model='last'").await;
    let applied = s
        .ipc(
            &c,
            "apply",
            json!({"domain":"codex","revision":final_config["result"]["revision"]}),
        )
        .await;
    assert_eq!(applied["result"]["completed_operations"], 2, "{applied}");
    assert_eq!(
        fs::read_to_string(s.dir.path().join(".codex/config.toml")).unwrap(),
        "model='last'"
    );
    assert_eq!(
        fs::read_to_string(s.dir.path().join(".codex/auth.json")).unwrap(),
        auth_text
    );
}
#[tokio::test]
async fn isolated_client_editor() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let login = s
        .http
        .post(format!("{}/ipc/web/login", s.base))
        .json(&json!({"password":"test-pass"}))
        .send()
        .await
        .unwrap();
    let c = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let path = s.dir.path().join(".codex/config.toml");
    let open = || s.ipc(c, "editor", json!({"domain":"codex","document":"config"}));
    let initial = open().await;
    let id = &initial["result"]["editor_token"];
    assert!(id.is_string(), "{initial}");
    let bad = s
        .ipc(c, "editor", json!({"editor_token":id,"text":"model = ["}))
        .await;
    assert_eq!(bad["error"]["code"], "invalid_config");
    let text = "model = 'Example'\n";
    let stage = s
        .ipc(c, "editor", json!({"editor_token":id,"text":text}))
        .await;
    assert_eq!(stage["result"]["revision"], 1);
    assert!(!path.exists());
    assert_eq!(
        s.ipc(c, "snapshot", json!({})).await["result"]["snapshot"]["drafts"]["codex"]["dirty"],
        true
    );
    let apply = |rev| s.ipc(c, "apply", json!({"revision":rev,"domain":"codex"}));
    assert_eq!(apply(1).await["ok"], true);
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    let next = open().await;
    let changed = s
        .ipc(
            c,
            "editor",
            json!({"editor_token":next["result"]["editor_token"],"text":"model='Draft'"}),
        )
        .await;
    assert_eq!(changed["ok"], true);
    fs::write(&path, "model='External'").unwrap();
    assert_eq!(apply(3).await["error"]["code"], "revision_conflict");
    assert_eq!(
        s.ipc(c, "reload", json!({"revision":3,"domain":"codex"}))
            .await["ok"],
        true
    );
    assert_eq!(open().await["result"]["text"], "model='External'");
    assert_eq!(s.catalog().await["data"][0]["id"], "default-chat");
}

#[tokio::test]
async fn client_batch_rechecks_all_baselines_before_writing() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let login = s
        .http
        .post(format!("{}/ipc/web/login", s.base))
        .json(&json!({"password":"test-pass"}))
        .send()
        .await
        .unwrap();
    let c = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let home = s.dir.path();
    let codex = home.join(".codex/config.toml");
    let claude = home.join(".claude/settings.json");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    fs::write(&claude, "{}").unwrap();
    for (domain, document, raw) in [
        ("codex", "config", "model = 'Demo'"),
        ("claude", "settings", r#"{"model":"Demo"}"#),
    ] {
        let opened = s
            .ipc(c, "editor", json!({"domain":domain,"document":document}))
            .await;
        let stage = s
            .ipc(
                c,
                "editor",
                json!({"editor_token":opened["result"]["editor_token"],"text":raw}),
            )
            .await;
        assert_eq!(stage["ok"], true, "{stage}");
    }
    let domains = json!(["codex", "claude"]);
    fs::write(&claude, r#"{"model":"Elsewhere"}"#).unwrap();
    let disk = s.ipc(c, "disk_state", json!({"domains":domains})).await;
    assert_eq!(disk["result"]["disk"]["claude"]["changed"], true, "{disk}");
    assert_eq!(disk["result"]["disk"].as_object().unwrap().len(), 2);
    let apply = || s.ipc(c, "apply", json!({"revision":2,"domains":domains}));
    assert_eq!(apply().await["error"]["code"], "revision_conflict");
    assert!(!codex.exists());
    assert_eq!(
        fs::read_to_string(&claude).unwrap(),
        r#"{"model":"Elsewhere"}"#
    );
    fs::write(&claude, "{}").unwrap();
    let res = apply().await;
    assert_eq!(res["result"]["completed_operations"], 2, "{res}");
    assert_eq!(fs::read_to_string(&codex).unwrap(), "model = 'Demo'");
    assert_eq!(fs::read_to_string(&claude).unwrap(), r#"{"model":"Demo"}"#);
    let staged = s.ipc(c, "staged", json!({"domains":domains})).await;
    for d in ["claude", "codex"] {
        assert_eq!(staged["result"]["drafts"][d]["dirty"], false);
    }
}
#[tokio::test]
async fn equal_priority_rotation_and_stalled_first_frame() {
    use axum::{Router, body::Body, http::Uri, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri| {
        let tx = tx.clone();
        async move {
            let route = uri.path().split('/').nth(1).unwrap().to_owned();
            tx.send(route.clone()).unwrap();
            let body = if route == "slow" {
                Body::from_stream(async_stream::stream!{loop{yield Ok::<_,std::io::Error>(axum::body::Bytes::from_static(b": heartbeat\r\n\r\nevent: ping\ndata:   \n\n"));tokio::time::sleep(std::time::Duration::from_millis(40)).await;}})
} else {
                Body::from(format!("data: {route}\r\n\r\ndata: [DONE]\n\n"))
            };
            ([("content-type", "text/event-stream")], body).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut raw = "general_settings: {master_key: client}\nmodel_list:\n".to_owned();
    for (name, route, order) in [
        ("Balanced", "a", 0),
        ("Balanced", "b", 0),
        ("Balanced", "spare", 1),
        ("Timeout", "slow", 0),
        ("Timeout", "fast", 1),
    ] {
        raw += &format!(
            " - model_name: {name}\n   litellm_params: {{model: openai/actual, api_base: http://{addr}/{route}, order: {order}}}\n   model_info: {{upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
        );
    }
    let s = Server::start(&raw);
    for (name, expected) in [
        ("Balanced", "a"),
        ("Balanced", "b"),
        ("Balanced", "a"),
        ("Timeout", "fast"),
    ] {
        let r = s
            .http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("client")
            .json(&json!({"model":name,"stream":true,"messages":[]}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(
            r.text().await.unwrap(),
            format!("data: {expected}\r\n\r\ndata: [DONE]\n\n")
        );
    }
    for route in ["a", "b", "a", "slow", "fast"] {
        assert_eq!(rx.try_recv().unwrap(), route);
    }
    assert!(rx.try_recv().is_err());
    task.abort();
}
#[tokio::test]
async fn binary_media_forwarding() {
    use axum::{
        Router,
        body::Bytes,
        http::{HeaderMap, Uri},
    };
    use reqwest::multipart::{Form, Part};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, h: HeaderMap, body: Bytes| {
        let tx = tx.clone();
        async move {
            tx.send((uri.path().to_owned(), h, body)).unwrap();
            (
                [("content-type", "application/octet-stream")],
                vec![0u8, 255, 1],
            )
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Paint\n   litellm_params: {{model: openai/gpt-image-1, api_key: upstream, api_base: http://{addr}/v1/images/edits}}\n - model_name: Audio\n   litellm_params: {{model: openai/whisper-1, api_key: upstream, api_base: http://{addr}/v1/audio/transcriptions}}\n"
    ));
    for (path, model, actual, field) in [
        ("images/edits", "Paint", "gpt-image-1", "image"),
        ("audio/transcriptions", "Audio", "whisper-1", "file"),
    ] {
        let data = vec![255, 0, 13, 10, 2, 200, 21];
        let make = || {
            Part::bytes(data.clone())
                .file_name("input.bin")
                .mime_str("application/octet-stream")
                .unwrap()
        };
        let form = Form::new()
            .part(field, make())
            .text("model", model)
            .text("prompt", "城市")
            .part(field, make());
        let response = s
            .http
            .post(format!("{}/v1/{path}", s.base))
            .bearer_auth("client")
            .multipart(form)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(&response.bytes().await.unwrap()[..], &[0, 255, 1]);
        let (p, h, b) = rx.try_recv().unwrap();
        assert_eq!(p, format!("/v1/{path}"));
        assert_eq!(h["authorization"], "Bearer upstream");
        let boundary = multer::parse_boundary(h["content-type"].to_str().unwrap()).unwrap();
        let mut multipart = multer::Multipart::new(
            futures_util::stream::once(async move { Ok::<_, std::io::Error>(b) }),
            boundary,
        );
        let mut count = 0;
        while let Some(part) = multipart.next_field().await.unwrap() {
            match part.name().unwrap() {
                "model" => assert_eq!(part.text().await.unwrap(), actual),
                "prompt" => assert_eq!(part.text().await.unwrap(), "城市"),
                _ => {
                    assert_eq!(part.file_name(), Some("input.bin"));
                    assert_eq!(part.bytes().await.unwrap(), data);
                    count += 1;
                }
            }
        }
        assert_eq!(count, 2);
    }
    let r = s
        .http
        .post(format!("{}/v1/audio/speech", s.base))
        .bearer_auth("client")
        .json(&json!({"model":"Audio","voice":"demo","input":"测试"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(&r.bytes().await.unwrap()[..], &[0, 255, 1]);
    let (p, _, body) = rx.try_recv().unwrap();
    assert_eq!(p, "/v1/audio/speech");
    let sent: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        sent,
        json!({"model":"whisper-1","voice":"demo","input":"测试"})
    );
    let duplicate = Form::new().text("model", "Audio").text("model", "Paint");
    let r = s
        .http
        .post(format!("{}/v1/audio/transcriptions", s.base))
        .bearer_auth("client")
        .multipart(duplicate)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert!(rx.try_recv().is_err());
    task.abort();
}
#[tokio::test]
async fn model_disable_enable_across_reload() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let login = s
        .http
        .post(format!("{}/ipc/web/login", s.base))
        .json(&json!({"password":"test-pass"}))
        .send()
        .await
        .unwrap();
    let c = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let side = s.dir.path().join("router.disabled-models.yaml");
    for wanted in [false, true] {
        let snapshot = s.ipc(c, "snapshot", json!({})).await;
        let snap = &snapshot["result"]["snapshot"];
        let provider = &snap["providers_models"]["providers"][0];
        let model = &provider["models"][0];
        assert_eq!(model["enabled"], !wanted, "{snapshot}");
        let r=s.ipc(c,"dispatch",json!({"revision":snap["revision"],"action":{"domain":"providers_models","type":"model.patch","payload":{"provider_id":provider["id"],"model_id":model["id"],"patch":{"enabled":wanted}}}})).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(side.exists(), wanted);
        let applied = s
            .ipc(
                c,
                "apply",
                json!({"revision":r["result"]["revision"],"domain":"providers_models"}),
            )
            .await;
        assert_eq!(applied["ok"], true, "{applied}");
        assert_eq!(side.exists(), !wanted);
        if !wanted {
            assert!(fs::read_to_string(&side).unwrap().contains("a1b2c3d4"));
        }
        assert_eq!(
            s.catalog().await["data"].as_array().unwrap().len(),
            usize::from(wanted)
        );
        assert_eq!(s.ipc(c, "reload", json!({})).await["ok"], true);
    }
}
#[tokio::test]
async fn rename_public_group_and_fallbacks_together() {
    let raw=include_str!("../config.example.yaml").replace("  routing_strategy:","  fallbacks:\n    - default-chat: [Backup]\n    - Other: [default-chat, DEFAULT-CHAT]\n  routing_strategy:");
    let s = Server::start(&raw);
    let login = s
        .http
        .post(format!("{}/ipc/web/login", s.base))
        .json(&json!({"password":"test-pass"}))
        .send()
        .await
        .unwrap();
    let c = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let change=s.ipc(c,"dispatch",json!({"revision":0,"action":{"type":"public.model_patch","domain":"providers_models","payload":{"public_model":"default-chat","new_name":"Default-Chat"}}})).await;
    assert_eq!(change["ok"], true, "{change}");
    assert_eq!(s.catalog().await["data"][0]["id"], "default-chat");
    let applied = s
        .ipc(
            c,
            "apply",
            json!({"domain":"providers_models","revision":1}),
        )
        .await;
    assert_eq!(applied["ok"], true);
    let doc: Value =
        serde_yaml::from_str(&fs::read_to_string(s.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        doc["litellm_settings"]["public_model_groups"],
        json!(["Default-Chat"])
    );
    assert_eq!(doc["router_settings"]["fallbacks"], json!([]));
    assert_eq!(
        doc["model_list"][0]["litellm_params"]["model"],
        "openai/chat-model"
    );
    assert_eq!(s.catalog().await["data"][0]["id"], "Default-Chat");
    let deleted=s.ipc(c,"dispatch",json!({"revision":2,"action":{"type":"public.model_delete","domain":"providers_models","payload":{"public_model":"Default-Chat"}}})).await;
    assert_eq!(deleted["ok"], true, "{deleted}");
    assert_eq!(s.catalog().await["data"][0]["id"], "Default-Chat");
    let applied = s
        .ipc(
            c,
            "apply",
            json!({"domain":"providers_models","revision":3}),
        )
        .await;
    assert_eq!(applied["ok"], true);
    let doc: Value =
        serde_yaml::from_str(&fs::read_to_string(s.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    assert_eq!(doc["litellm_settings"]["public_model_groups"], json!([]));
    assert_eq!(doc["router_settings"]["fallbacks"], json!([]));
    assert_eq!(s.catalog().await["data"], json!([]));
}
#[tokio::test]
async fn cross_model_fallback_order_and_cycle_limit() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |h: HeaderMap, Json(v): Json<Value>| {
        let tx = tx.clone();
        async move {
            let name = v["model"].as_str().unwrap();
            tx.send((
                name.to_owned(),
                h["authorization"].to_str().unwrap().to_owned(),
            ))
            .unwrap();
            match name {
                "backup" => Json(json!({"choices":[{"message":{"content":"backup response"}}]}))
                    .into_response(),
                "bad" => (StatusCode::BAD_REQUEST, "invalid").into_response(),
                _ => (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response(),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut raw = String::from(
        "general_settings: {master_key: client}\nrouter_settings:\n  max_fallbacks: 2\n  fallbacks:\n    - Primary: [primary, Primary, Fail, Fail]\n    - Fail: [Primary, Backup]\n    - Bad: [Backup]\n    - Loop: [Loop2]\n    - Loop2: [Loop]\n    - Limited: [First, Second, Backup]\nmodel_list:\n",
    );
    for (name, model) in [
        ("Primary", "a"),
        ("Primary", "b"),
        ("Fail", "fail"),
        ("Backup", "backup"),
        ("Bad", "bad"),
        ("Loop", "loop"),
        ("Loop2", "loop2"),
        ("Limited", "limited"),
        ("First", "first"),
        ("Second", "second"),
    ] {
        raw += &format!(
            " - model_name: {name}\n   litellm_params: {{model: openai/{model}, api_key: key-{model}, api_base: http://{addr}, order: {}}}\n",
            usize::from(model == "b")
        );
    }
    let s = Server::start(&raw);
    for (name, status, attempts) in [
        ("Primary", 200, vec!["a", "b", "fail", "backup"]),
        ("Bad", 400, vec!["bad"]),
        ("Loop", 503, vec!["loop", "loop2"]),
        ("Limited", 503, vec!["limited", "first", "second"]),
    ] {
        let response = s
            .http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("client")
            .json(&json!({"model":name,"messages":[]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{name}");
        if status == 200 {
            assert_eq!(
                response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
                "backup response"
            );
        }
        for model in attempts {
            assert_eq!(
                rx.try_recv().unwrap(),
                (model.to_owned(), format!("Bearer key-{model}"))
            );
        }
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}
#[tokio::test]
async fn context_error_uses_only_explicit_long_context_route() {
    use axum::{Json, Router, http::StatusCode};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |Json(v): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send(v["model"].clone()).unwrap();
            if v["model"] == "small" {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"code":v["messages"][0]["content"]}})),
                )
            } else {
                (StatusCode::OK, Json(json!({"reply":v["model"]})))
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut raw="general_settings: {master_key: client}\nrouter_settings:\n  fallbacks: [{small: [regular]}]\n  context_window_fallbacks: [{small: [large]}]\nmodel_list:\n".to_string();
    for name in ["small", "large", "regular"] {
        raw += &format!(
            " - model_name: {name}\n   litellm_params: {{model: openai/{name}, api_base: http://{addr}}}\n"
        );
    }
    let s = Server::start(&raw);
    for code in ["invalid_parameter", "context_length_exceeded"] {
        let r = s
            .http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("client")
            .json(&json!({"model":"small","messages":[{"role":"user","content":code}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), "small");
        if code == "invalid_parameter" {
            assert_eq!(r.status(), 400);
            assert_eq!(r.json::<Value>().await.unwrap()["error"]["code"], code);
        } else {
            assert_eq!(r.status(), 200);
            assert_eq!(r.json::<Value>().await.unwrap()["reply"], "large");
            assert_eq!(rx.try_recv().unwrap(), "large");
        }
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}
#[tokio::test]
async fn embeddings_and_legacy_completions() {
    use axum::{Json, Router, http::Uri, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router=Router::new().fallback(|uri:Uri,Json(v):Json<Value>|async move{assert_eq!(v["model"],"actual");if uri.path()=="/v1/embeddings"{assert_eq!(v["input"],"hi");return Json(json!({"data":[{"embedding":[0.25]}]})).into_response()}assert_eq!(uri.path(),"/v1/chat/completions");assert_eq!(v["messages"][0]["content"],"hi");assert!(v.get("prompt").is_none());if v["stream"]==true{return ([("content-type","text/event-stream")],"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n").into_response()}Json(json!({"choices":[{"message":{"content":"hi"}}]})).into_response()});
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/actual, api_base: http://{addr}/v1/embeddings}}\n"
    ));
    for (path, body) in [
        ("embeddings", json!({"model":"Demo","input":"hi"})),
        ("completions", json!({"model":"Demo","prompt":"hi"})),
        (
            "completions",
            json!({"model":"Demo","prompt":"hi","stream":true}),
        ),
    ] {
        let r = s
            .http
            .post(format!("{}/v1/{path}", s.base))
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        if body["stream"] == true {
            let text = r.text().await.unwrap();
            assert!(text.contains("\"text\":\"hi\""), "{text}");
            assert!(text.ends_with("data: [DONE]\n\n"));
        } else {
            let v: Value = r.json().await.unwrap();
            if path == "embeddings" {
                assert_eq!(v["data"][0]["embedding"][0], 0.25)
            } else {
                assert_eq!(v["choices"][0]["text"], "hi");
            }
        }
    }
    task.abort();
}
#[tokio::test]
async fn agent_catalog_and_effort_aliases() {
    use axum::{Json, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().fallback(|Json(v): Json<Value>| async move { Json(v) });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo:V1\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{max_input_tokens: 12000, supports_vision: true, supported_reasoning_levels: [high, low, ultra]}}\n - model_name: Demo:V1:max\n   litellm_params: {{model: openai/exact, api_base: http://{addr}}}\n"
    ));
    for query in ["format=Antigravity", "client_version=0.154.0"] {
        let v: Value = s
            .http
            .get(format!("{}/v1/models?{query}", s.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if query.starts_with("format") {
            assert_eq!(v["list"][0]["modelId"], "Demo:V1:low", "{v}");
            assert_eq!(v["list"][1]["maxOutputTokens"], 12000);
            assert_eq!(v["list"][1]["supportsImages"], true)
        } else {
            assert_eq!(v["models"][0]["slug"], "Demo:V1");
        }
    }
    for (model, effort, expected) in [
        ("Demo:V1:high", None, Some("high")),
        ("Demo:V1:high", Some("low"), Some("low")),
        ("Demo:V1:max", None, None),
    ] {
        let v: Value = s
            .http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("client")
            .json(&json!({"model":model,"reasoning_effort":effort,"messages":[]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            v["model"],
            if expected.is_none() {
                "exact"
            } else {
                "actual"
            }
        );
        assert_eq!(v["reasoning_effort"], json!(expected));
    }
    for (path, field) in [("responses", "reasoning"), ("messages", "output_config")] {
        for explicit in [None, Some("low")] {
            let mut body = json!({"model":"Demo:V1:high","input":"hello","messages":[]});
            if path == "messages" {
                body["max_tokens"] = 16.into();
            }
            if let Some(level) = explicit {
                body[field] = json!({"effort":level});
            }
            let response = s
                .http
                .post(format!("{}/v1/{path}", s.base))
                .bearer_auth("client")
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let seen: Value = response.json().await.unwrap();
            assert_eq!(seen["model"], "actual");
            assert_eq!(seen[field]["effort"], explicit.unwrap_or("high"));
            assert!(seen.get("reasoning_effort").is_none());
        }
    }
    task.abort();
}

#[tokio::test]
async fn video_create_status_and_content() {
    use axum::{Router, body::Body, http::Method, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().fallback(|req: axum::extract::Request| async move {
        let path = req.uri().path().to_owned();
        assert_eq!(req.headers()["authorization"], "Bearer second");
        assert!(path.starts_with("/second/v1/videos"));
        if req.method() == Method::POST {
            return (
                [("content-type", "application/json")],
                Body::from(r#"{"id":"vid_1","status":"queued"}"#),
            )
                .into_response();
        }
        if path.ends_with("/content") {
            return (
                [("content-type", "video/mp4")],
                Body::from(vec![1, 2, 3, 4]),
            )
                .into_response();
        }
        (
            [("content-type", "application/json")],
            Body::from(r#"{"id":"vid_1","status":"completed"}"#),
        )
            .into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: OtherVideo\n   litellm_params: {{model: openai/video-model, api_base: http://{addr}/first, api_key: first}}\n - model_name: Video\n   litellm_params: {{model: openai/video-model, api_base: http://{addr}/second, api_key: second}}\n   model_info: {{mode: video_generation}}\n"
    ));
    let create = s
        .http
        .post(format!("{}/v1/videos", s.base))
        .bearer_auth("client")
        .json(&json!({"model":"Video","prompt":"demo","seconds":5}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), 200);
    assert_eq!(create.json::<Value>().await.unwrap()["status"], "queued");
    assert_eq!(
        s.http
            .get(format!("{}/v1/videos/unknown", s.base))
            .bearer_auth("client")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    for path in ["/v1/videos/vid_1", "/v1/videos/vid_1/content"] {
        let r = s
            .http
            .get(format!("{}{path}", s.base))
            .bearer_auth("client")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        if path.ends_with("content") {
            assert_eq!(&r.bytes().await.unwrap()[..], [1, 2, 3, 4]);
        } else {
            assert_eq!(r.json::<Value>().await.unwrap()["status"], "completed");
        }
    }
    task.abort();
}

#[tokio::test]
async fn alpha_search_remembers_only_missing_endpoints() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send((uri.path().to_owned(), body["id"].clone()))
                .unwrap();
            match uri.path() {
                "/missing/v1/alpha/search" => StatusCode::NOT_FOUND.into_response(),
                "/busy/v1/alpha/search" if body["id"] == "one" => {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
                _ => Json(json!({"id":body["id"],"results":[],"choices":[]})).into_response(),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    for first in ["missing", "busy"] {
        let s = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Search\n   litellm_params: {{model: openai/demo, api_base: http://{addr}/{first}}}\n   model_info: {{order: 0}}\n - model_name: Search\n   litellm_params: {{model: openai/demo, api_base: http://{addr}/available}}\n   model_info: {{order: 1}}\n"
        ));
        for id in ["one", "two"] {
            let response = s
                .http
                .post(format!("{}/v1/alpha/search", s.base))
                .bearer_auth("client")
                .json(&json!({"id":id,"model":"Search","query":"fixture"}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.json::<Value>().await.unwrap()["id"], id);
            let (path, seen) = rx.try_recv().unwrap();
            assert_eq!(seen, id);
            if id == "one" {
                assert_eq!(path, format!("/{first}/v1/alpha/search"));
                assert_eq!(
                    rx.try_recv().unwrap(),
                    ("/available/v1/alpha/search".to_owned(), json!(id))
                );
            } else {
                assert_eq!(
                    path,
                    if first == "busy" {
                        "/busy/v1/alpha/search"
                    } else {
                        "/available/v1/alpha/search"
                    }
                );
            }
            assert!(rx.try_recv().is_err());
        }
        let response = s
            .http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("client")
            .json(&json!({"model":"Search","messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            rx.try_recv().unwrap().0,
            format!("/{first}/v1/chat/completions")
        );
    }
    task.abort();
}
#[tokio::test]
async fn search_fallback_preserves_last_refusal_and_skips_unsupported_routes() {
    use axum::{
        Router,
        http::{StatusCode, Uri},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri| {
        let tx = tx.clone();
        async move {
            tx.send(uri.path().to_owned()).unwrap();
            let status = if uri.path().starts_with("/a/") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::NOT_IMPLEMENTED
            };
            (
                status,
                [
                    ("content-type", "application/problem+json"),
                    ("x-request-id", "fixture"),
                ],
                r#"{"message":"no such endpoint"}"#,
            )
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Search\n   litellm_params: {{model: openai/demo, api_base: http://{addr}/a}}\n   model_info: {{order: 0}}\n - model_name: Search\n   litellm_params: {{model: openai/demo, api_base: http://{addr}/b}}\n   model_info: {{order: 1}}\n"
    ));
    let search = || {
        s.http
            .post(format!("{}/alpha/search", s.base))
            .bearer_auth("client")
            .json(&json!({"model":"Search","query":"fixture"}))
            .send()
    };
    let reply = search().await.unwrap();
    assert_eq!(reply.status(), 501);
    assert_eq!(reply.headers()["content-type"], "application/problem+json");
    assert_eq!(reply.headers()["x-request-id"], "fixture");
    assert_eq!(
        reply.json::<Value>().await.unwrap()["message"],
        "no such endpoint"
    );
    assert_eq!(rx.try_recv().unwrap(), "/a/v1/alpha/search");
    assert_eq!(rx.try_recv().unwrap(), "/b/v1/alpha/search");
    assert_eq!(search().await.unwrap().status(), 503);
    assert!(rx.try_recv().is_err());
    task.abort();
}
#[tokio::test]
async fn search_method_rejection_does_not_disable_the_endpoint() {
    use axum::{Router, http::StatusCode};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move || {
        let tx = tx.clone();
        async move {
            tx.send(()).unwrap();
            StatusCode::METHOD_NOT_ALLOWED
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Search\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n"
    ));
    for _ in 0..2 {
        let response = s
            .http
            .post(format!("{}/v1/alpha/search", s.base))
            .bearer_auth("client")
            .json(&json!({"model":"Search","query":"fixture"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 405);
        rx.try_recv().unwrap();
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}
#[tokio::test]
async fn repeated_search_outages_do_not_cool_down_chat() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, Json(v): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send(uri.path().to_owned()).unwrap();
            if uri.path().ends_with("/alpha/search") {
                if v["stream"] == true {
                    std::future::pending::<()>().await;
                }
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Json(json!({"choices":[{"message":{"content":"ready"}}]})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    for stream in [false, true] {
        let s = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Search\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n"
        ));
        for _ in 0..2 {
            let response = s
                .http
                .post(format!("{}/v1/alpha/search", s.base))
                .bearer_auth("client")
                .json(&json!({"model":"Search","stream":stream,"query":"fixture"}))
                .send()
                .await
                .unwrap();
            assert!(response.status().is_server_error());
            assert_eq!(rx.try_recv().unwrap(), "/v1/alpha/search");
        }
        let reply = s
            .http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("client")
            .json(&json!({"model":"Search","messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 200);
        assert_eq!(
            reply.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
            "ready"
        );
        assert_eq!(rx.try_recv().unwrap(), "/v1/chat/completions");
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}
#[tokio::test]
async fn search_heartbeat_timeout_leaves_chat_available() {
    use axum::{Json, Router, body::Body, http::Uri, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri| {
        let tx = tx.clone();
        async move {
            tx.send(uri.path().to_string()).unwrap();
            if uri.path().ends_with("/alpha/search") {
                let stream = async_stream::stream! {
                    yield Ok::<_,std::io::Error>(": heartbeat\n\n");
                    std::future::pending::<()>().await;
                };
                return (
                    [("content-type", "text/event-stream")],
                    Body::from_stream(stream),
                )
                    .into_response();
            }
            Json(json!({"choices":[{"message":{"content":"ready"}}]})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Search\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n"
    ));
    for _ in 0..2 {
        let response = s
            .http
            .post(format!("{}/v1/alpha/search", s.base))
            .bearer_auth("client")
            .json(&json!({"model":"Search","stream":true,"query":"fixture"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 504);
        assert_eq!(rx.try_recv().unwrap(), "/v1/alpha/search");
    }
    let reply = s
        .http
        .post(format!("{}/v1/chat/completions", s.base))
        .bearer_auth("client")
        .json(&json!({"model":"Search","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(
        reply.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "ready"
    );
    assert_eq!(rx.try_recv().unwrap(), "/v1/chat/completions");
    assert!(rx.try_recv().is_err());
    task.abort();
}
#[tokio::test]
async fn search_expiry_rechecks_the_deployment_and_zero_disables_memory() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    for ttl in ["0", "0.4"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let upstream = Router::new().fallback(move |Json(data): Json<Value>| {
            let count = count.clone();
            async move {
                if count.fetch_add(1, SeqCst) == 0 {
                    return StatusCode::NOT_FOUND.into_response();
                }
                Json(json!({"id":data["id"],"output":"available"})).into_response()
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("router.yaml"),format!("general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Search\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n")).unwrap();
        let s = Server::launch_search_ttl(dir, ttl);
        let request = || {
            s.http
                .post(format!("{}/v1/alpha/search", s.base))
                .bearer_auth("client")
                .json(&json!({"model":"Search","query":"demo","id":"caller-id"}))
                .send()
        };
        assert_eq!(request().await.unwrap().status(), 404);
        if ttl != "0" {
            assert_eq!(request().await.unwrap().status(), 503);
            assert_eq!(calls.load(SeqCst), 1);
            tokio::time::sleep(std::time::Duration::from_millis(450)).await;
        }
        let result = request().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(result["output"], "available");
        assert_eq!(result["id"], "caller-id");
        assert_eq!(calls.load(SeqCst), 2);
        task.abort();
    }
}
#[tokio::test]
async fn search_cache_is_shared_by_endpoint_and_account_only() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, h: HeaderMap, Json(v): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send((uri.path().to_owned(), h["authorization"].clone()))
                .unwrap();
            if v["model"] == "first" {
                return StatusCode::NOT_FOUND.into_response();
            }
            Json(json!({"output":"found"})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let mut config = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for (name, model, path, key) in [
        ("First", "first", "a", "one"),
        ("Sibling", "second", "a/v1", "one"),
        ("OtherKey", "second", "a", "two"),
        ("OtherBase", "second", "b", "one"),
    ] {
        config += &format!(
            " - model_name: {name}\n   litellm_params: {{model: openai/{model}, api_base: http://{addr}/{path}, api_key: {key}}}\n"
        );
    }
    let s = Server::start(&config);
    for (name, status) in [
        ("First", 404),
        ("Sibling", 503),
        ("OtherKey", 200),
        ("OtherBase", 200),
        ("Sibling", 503),
    ] {
        let reply = s
            .http
            .post(format!("{}/v1/alpha/search", s.base))
            .bearer_auth("client")
            .json(&json!({"model":name,"query":"fixture"}))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), status, "{name}");
    }
    for (path, key) in [("a", "one"), ("a", "two"), ("b", "one")] {
        let (uri, h) = rx.try_recv().unwrap();
        assert_eq!(uri, format!("/{path}/v1/alpha/search"));
        assert_eq!(h, format!("Bearer {key}"));
    }
    assert!(rx.try_recv().is_err());
    task.abort();
}
#[tokio::test]
async fn search_does_not_repeat_missing_endpoint_in_same_request() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |h: HeaderMap, Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send(body["model"].clone()).unwrap();
            if h["authorization"] == "Bearer first" {
                return StatusCode::NOT_FOUND.into_response();
            }
            Json(json!({"output":"found"})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut config = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for (order, key) in [(0, "first"), (1, "first"), (2, "second")] {
        config += &format!(
            " - model_name: Search\n   litellm_params: {{model: openai/model-{order}, api_base: http://{addr}, api_key: {key}}}\n   model_info: {{order: {order}}}\n"
        );
    }
    let s = Server::start(&config);
    for _ in 0..2 {
        let reply = s
            .http
            .post(format!("{}/v1/alpha/search", s.base))
            .bearer_auth("client")
            .json(&json!({"model":"Search","query":"fixture"}))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.json::<Value>().await.unwrap()["output"], "found");
    }
    for expected in ["model-0", "model-2", "model-2"] {
        assert_eq!(rx.try_recv().unwrap(), expected);
    }
    assert!(rx.try_recv().is_err());
    task.abort();
}
#[tokio::test]
async fn standalone_search_reports_unserved_commands_and_actionable_fallback() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send(body.clone()).unwrap();
            if body["id"] == "ok" {
                return Json(json!({"output":"found","results":[{"title":"result"}]}))
                    .into_response();
            }
            StatusCode::NOT_FOUND.into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Search\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n"
    ));
    let call = |body: Value| {
        s.http
            .post(format!("{}/v1/alpha/search", s.base))
            .bearer_auth("client")
            .json(&body)
            .send()
    };
    let payload = json!({"model":"Search","id":"ok","commands":{"search_query":[{"q":"rust"}],"weather":[{"location":"A"}]}});
    let result = call(payload).await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(result["results"][0]["title"], "result");
    assert_eq!(result["output"], "found\n\nweather");
    assert_eq!(rx.try_recv().unwrap()["model"], "demo");
    for _ in 0..2 {
        let reply=call(json!({"model":"Search","input":"ignored","commands":{"search_query":[{"q":"  中文 + rust  "}]}})).await.unwrap();
        assert_eq!(reply.status(), 200);
        let result = reply.json::<Value>().await.unwrap();
        assert_eq!(result["results"], json!([]));
        assert_eq!(result.get("encrypted_output"), Some(&Value::Null));
        let output = result["output"].as_str().unwrap();
        assert!(
            output.contains("浏览器")
                && output.contains("%E4%B8%AD%E6%96%87%20%2B%20rust")
                && !output.contains("ignored")
        );
    }
    assert!(
        rx.try_recv().unwrap()["id"]
            .as_str()
            .unwrap()
            .starts_with("search-")
    );
    let empty = call(json!({"model":"Search","commands":{}}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(
        empty["output"]
            .as_str()
            .unwrap()
            .contains("没有可执行的指令")
    );
    assert!(rx.try_recv().is_err());
    task.abort();
}
#[tokio::test]
async fn alpha_search_passthrough() {
    use axum::{Json, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().fallback(|Json(v): Json<Value>| async move {
        assert_eq!(v["model"], "search-model");
        assert!(v["id"].as_str().unwrap().starts_with("search-"));
        assert_eq!(v["query"], "rust");
        Json(json!({"results":[{"title":"ok"}]}))
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Search\n   litellm_params: {{model: openai/search-model, api_base: http://{addr}}}\n"
    ));
    let r = s
        .http
        .post(format!("{}/v1/alpha/search", s.base))
        .bearer_auth("client")
        .json(&json!({"model":"Search","query":"rust"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<Value>().await.unwrap()["results"][0]["title"],
        "ok"
    );
    task.abort();
}
#[tokio::test]
async fn consistent_persistent_declarations() {
    let mut raw = "general_settings: {master_key: client}\nmodel_list:\n".to_string();
    for (name, flag, secs) in [
        ("All", true, 90),
        ("All", true, 90),
        ("Mixed", true, 90),
        ("Mixed", false, 90),
        ("Different", true, 120),
        ("Different", true, 90),
    ] {
        raw += &format!(
            " - model_name: {name}\n   litellm_params: {{model: openai/gpt-test, api_base: https://example.test}}\n   model_info: {{max_input_tokens: 8192, supports_codex_persistent_mode: {flag}, codex_persistent_turn_budget: {{budget_seconds: {secs}, instructions: work, deadline_template: time}}}}\n"
        );
    }
    let s = Server::start(&raw);
    for ver in ["0.153.0", "0.154.0"] {
        let v: Value = s
            .http
            .get(format!("{}/v1/models?client_version={ver}", s.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        for row in v["models"].as_array().unwrap() {
            let on = ver == "0.154.0" && row["slug"] != "Mixed";
            assert_eq!(
                row["supported_reasoning_levels"][0]["effort"] == "persistent",
                on
            );
            assert_eq!(
                row["model_messages"]["persistent_turn_budget"]["budget_seconds"] == 90,
                on && row["slug"] == "All"
            );
            assert!(
                row["base_instructions"]
                    .as_str()
                    .is_some_and(|instructions| !instructions.is_empty())
            );
        }
    }
    let v: Value = s
        .http
        .get(format!("{}/models?format=antigravity", s.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["list"].as_array().unwrap().len(), 3);
    assert_eq!(v["list"][0]["modelId"], "All");
}
#[tokio::test]
async fn relay_drafts_and_tombstones() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let login = s
        .http
        .post(format!("{}/ipc/web/login", s.base))
        .json(&json!({"password":"test-pass"}))
        .send()
        .await
        .unwrap();
    let c = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let file = relay_fixture(s.dir.path());
    let action = |rev, kind: &str, payload: Value| {
        s.ipc(c,"dispatch",json!({"revision":rev,"action":{"domain":"relay_accounts","type":kind,"payload":payload}}))
    };
    let apply = |rev| {
        s.ipc(
            c,
            "apply",
            json!({"revision":rev,"domain":"relay_accounts"}),
        )
    };
    let station = action(
        0,
        "station.add",
        json!({"name":"Site","origin":"https://example.test/v1","type":"newapi"}),
    )
    .await;
    assert_eq!(station["result"], json!({"revision":1}), "{station}");
    let snapshot = s.ipc(c, "snapshot", json!({})).await;
    let id =
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["stations"][0]["id"].clone();
    assert!(id.is_string(), "{snapshot}");
    let account = action(
        1,
        "account.add",
        json!({"station_id":id,"type":"newapi","label":"Local","username":"Demo"}),
    )
    .await;
    assert_eq!(account["result"], json!({"revision":2}), "{account}");
    let snapshot = s.ipc(c, "snapshot", json!({})).await;
    let aid =
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["id"].clone();
    assert!(aid.is_string());
    assert!(!file.exists());
    assert_eq!(apply(2).await["ok"], true);
    let mut v: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(v["stations"][0]["origin"], "https://example.test");
    assert!(v["accounts"][0].get("origin").is_none());
    v["accounts"][0]["password"] = "private-example".into();
    v["accounts"][0]["remember_password"] = true.into();
    v["accounts"][0]["session"] = json!({"cookie":"private-example"});
    fs::write(&file, v.to_string()).unwrap();
    let snapshot = s.ipc(c, "snapshot", json!({})).await;
    assert!(!snapshot.to_string().contains("private-example"));
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    assert_eq!(
        snapshot["result"]["snapshot"]["disk"]["relay_accounts"],
        json!({"changed":false,"generation":1,"keep_draft":false}),
        "{snapshot}"
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["password_saved"],
        true
    );
    let updated = action(
        revision,
        "station.update",
        json!({"id":id,"origin":"https://changed.test"}),
    )
    .await;
    assert_eq!(updated["ok"], true, "{updated}");
    let revision = updated["result"]["revision"].as_u64().unwrap();
    fs::write(&file, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    assert_eq!(apply(revision).await["error"]["code"], "revision_conflict");
    fs::write(&file, v.to_string()).unwrap();
    let applied = apply(revision).await;
    assert_eq!(applied["ok"], true, "{applied}");
    let revision = applied["result"]["revision"].as_u64().unwrap();
    assert!(
        !fs::read_to_string(&file)
            .unwrap()
            .contains("private-example")
    );
    let removed = action(revision, "account.remove", json!({"id":aid})).await;
    assert_eq!(removed["ok"], true, "{removed}");
    let revision = removed["result"]["revision"].as_u64().unwrap();
    let applied = apply(revision).await;
    assert_eq!(applied["ok"], true, "{applied}");
    let v: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(v["stations"], json!([]));
    assert_eq!(v["accounts"], json!([]));
    assert_eq!(v["removed_stations"][0]["id"], id);
    assert_eq!(v["removed_accounts"][0]["id"], aid);
}

#[tokio::test]
async fn anthropic_token_count_uses_native_endpoint() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Uri},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(
        |uri: Uri, headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(uri.path(), "/v1/messages/count_tokens");
            assert_eq!(headers["x-api-key"], "station");
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            assert_eq!(body["model"], "claude-demo");
            assert_eq!(body["messages"][0]["content"], "hello");
            Json(json!({"input_tokens": 17}))
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: anthropic/claude-demo, api_base: http://{addr}/v1/messages, api_key: station}}\n   model_info: {{upstream_url_surface: anthropic, upstream_protocol_mode: fixed}}\n"
    ));
    let response = s
        .http
        .post(format!("{}/v1/messages/count_tokens", s.base))
        .header("x-api-key", "client")
        .json(&json!({"model":"Demo", "messages":[{"role":"user", "content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"input_tokens":17})
    );
    task.abort();
}

#[tokio::test]
async fn responses_compaction_selects_native_eligible_routes() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Uri},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(|uri:Uri, headers:HeaderMap,Json(v):Json<Value>|async move{
        assert_eq!(uri.path(), "/v1/responses/compact");
        assert_eq!(headers["authorization"], "Bearer upstream");
        assert_eq!(v["model"], "gpt-demo");
        assert_eq!(v["input"], "previous conversation");
        Json(json!({"object":"response.compaction","output":[{"type":"compaction","encrypted_content":"test fixture"}]}))
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/unavailable, api_base: http://{addr}/wrong, order: 0}}\n   model_info: {{upstream_url_surface: openai/responses, supports_responses_compaction: false}}\n - model_name: Demo\n   litellm_params: {{model: openai/gpt-demo, api_base: http://{addr}/v1/responses/compact, api_key: upstream, order: 1}}\n   model_info: {{upstream_url_surface: openai/responses, supports_responses_compaction: true}}\n"
    ));
    let response = s
        .http
        .post(format!("{}/v1/responses/compact", s.base))
        .bearer_auth("client")
        .json(&json!({"model":"Demo","input":"previous conversation"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["output"][0]["encrypted_content"],
        "test fixture"
    );
    task.abort();
}

#[tokio::test]
async fn auxiliary_failures_do_not_cool_down_conversation_routes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for native in ["responses/compact", "messages/count_tokens"] {
        for disconnect in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let endpoint = native.to_owned();
            let task = tokio::spawn(async move {
                for _ in 0..3 {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut data = Vec::new();
                    loop {
                        let mut chunk = [0; 4096];
                        let n = socket.read(&mut chunk).await.unwrap();
                        assert!(n > 0);
                        data.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = data.windows(4).position(|v| v == b"\r\n\r\n") {
                            let head = std::str::from_utf8(&data[..pos]).unwrap();
                            let length = head
                                .lines()
                                .find_map(|line| {
                                    line.to_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|s| s.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            if data.len() >= pos + 4 + length {
                                break;
                            }
                        }
                    }
                    let head = String::from_utf8_lossy(&data);
                    let auxiliary = head.starts_with(&format!("POST /v1/{endpoint} "));
                    if auxiliary && disconnect {
                        continue;
                    }
                    let (status, body) = if auxiliary {
                        ("503 Service Unavailable", r#"{"error":{"message":"busy"}}"#)
                    } else {
                        (
                            "200 OK",
                            r#"{"id":"ok","content":[{"type":"text","text":"healthy"}],"choices":[{"message":{"content":"healthy"}}]}"#,
                        )
                    };
                    socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
                }
            });
            let surface = if native.starts_with("responses") {
                "openai/responses"
            } else {
                "anthropic"
            };
            let s = Server::start(&format!(
                "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/actual, api_base: http://{address}}}\n   model_info: {{upstream_url_surface: {surface}, upstream_protocol_mode: fixed}}\n"
            ));
            for _ in 0..2 {
                let response = s
                    .http
                    .post(format!("{}/v1/{native}", s.base))
                    .bearer_auth("client")
                    .json(&json!({"model":"Demo","messages":[{"role":"user","content":"hi"}],"input":"hello"}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    response.status().as_u16(),
                    if disconnect { 502 } else { 503 }
                );
            }
            let conversation = if native.starts_with("responses") {
                "responses"
            } else {
                "messages"
            };
            let mut conversation_body =
                json!({"model":"Demo","input":"hello","messages":[{"role":"user","content":"hi"}]});
            if native == "messages/count_tokens" {
                conversation_body["max_tokens"] = 16.into();
            }
            let response = s
                .http
                .post(format!("{}/v1/{conversation}", s.base))
                .bearer_auth("client")
                .json(&conversation_body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{native}, disconnect={disconnect}");
            assert_eq!(response.json::<Value>().await.unwrap()["id"], "ok");
            tokio::time::timeout(std::time::Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap();
        }
    }
}

#[tokio::test]
async fn resource_selection_never_sends_uploads_to_an_ambiguous_account() {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, Uri},
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, h: HeaderMap, b: Bytes| {
        let tx = tx.clone();
        async move {
            tx.send((uri, h, b)).unwrap();
            Json(json!({"id":"file-one"}))
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let mut raw = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for (name, key) in [("First", "a"), ("Second", "b"), ("Second", "b")] {
        raw += &format!(
            " - model_name: {name}\n   litellm_params: {{model: openai/demo, api_base: http://{addr}/{key}, api_key: {key}}}\n"
        )
    }
    let s = Server::start(&raw);
    let post = |path: &str| {
        s.http
            .post(format!("{}/v1/{path}", s.base))
            .bearer_auth("client")
            .header("cookie", "private=only")
            .header("x-litellm-core-session", "private")
            .body("upload")
            .send()
    };
    for (path, status) in [
        ("files", 422),
        ("files?model=missing", 400),
        ("files?model=First&model=Second", 400),
        ("batches", 500),
    ] {
        assert_eq!(post(path).await.unwrap().status(), status)
    }
    assert_eq!(
        post("files/file-one/content?model=First")
            .await
            .unwrap()
            .status(),
        405
    );
    assert!(rx.try_recv().is_err());
    assert_eq!(
        post("files?model=Second&purpose=batch")
            .await
            .unwrap()
            .status(),
        200
    );
    let (uri, h, b) = rx.try_recv().unwrap();
    assert_eq!(
        uri.path_and_query().unwrap().as_str(),
        "/b/v1/files?purpose=batch"
    );
    assert_eq!(h["authorization"], "Bearer b");
    assert!(!h.contains_key("cookie") && !h.contains_key("x-litellm-core-session"));
    assert_eq!(b, "upload");
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn managed_file_inputs_stay_with_the_upload_account() {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, Uri},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, h: HeaderMap, body: Bytes| {
        let tx = tx.clone();
        async move {
            if uri.path().ends_with("/files") {
                return Json(json!({"id":"file-shared"}));
            }
            tx.send((uri, h, serde_json::from_slice::<Value>(&body).unwrap()))
                .unwrap();
            Json(json!({"id":"reply","output":[],"choices":[]}))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut config = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for (name, account) in [
        ("First", "a"),
        ("Second", "b"),
        ("Shared", "a"),
        ("Shared", "b"),
    ] {
        config += &format!(
            " - model_name: {name}\n   litellm_params: {{model: openai/demo, api_base: http://{addr}/{account}, api_key: {account}}}\n"
        );
    }
    let server = Server::start(&config);
    let post = |path: &str| {
        server
            .http
            .post(format!("{}/v1/{path}", server.base))
            .bearer_auth("client")
    };
    let mut files = vec![];
    for name in ["First", "Second"] {
        let reply = post(&format!("files?model={name}"))
            .body("payload")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        files.push(reply["id"].clone());
    }
    for (i, account) in ["a", "b"].into_iter().enumerate() {
        for endpoint in ["responses", "chat/completions"] {
            let mut body = json!({"model":"Shared","metadata":{"file_id":files[i]}});
            if endpoint == "responses" {
                body["input"] =
                    json!([{"role":"user","content":[{"type":"input_file","file_id":files[i]}]}]);
            } else {
                body["messages"] = json!([{"role":"user","content":[{"type":"file","file":{"file_id":files[i]}}]}]);
            }
            let reply = post(endpoint).json(&body).send().await.unwrap();
            assert_eq!(reply.status(), 200);
            let (uri, headers, data) = rx.try_recv().unwrap();
            assert_eq!(uri.path(), format!("/{account}/v1/{endpoint}"));
            assert_eq!(headers["authorization"], format!("Bearer {account}"));
            assert!(data.get("litellm_metadata").is_none());
            assert!(data.get("metadata").is_none());
            let path = if endpoint == "responses" {
                "/input/0/content/0/file_id"
            } else {
                "/messages/0/content/0/file/file_id"
            };
            assert_eq!(data.pointer(path).unwrap(), "file-shared");
        }
    }
    for ids in [files, vec![json!("file-yr-unknown")]] {
        let parts = ids
            .into_iter()
            .map(|id| json!({"type":"input_image","file_id":id}))
            .collect::<Vec<_>>();
        let reply = post("responses")
            .json(&json!({"model":"Shared","input":[{"role":"user","content":parts}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 400);
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}
#[tokio::test]
async fn removing_account_keeps_survivor_ids_in_unfiltered_lists() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Method, Uri},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router=Router::new().fallback(move|uri:Uri,method:Method,h:HeaderMap|{let tx=tx.clone();async move{
        tx.send((uri.path().to_owned(),h["authorization"].clone())).unwrap();
        if method==Method::GET && uri.path().ends_with("/files") {Json(json!({"data":[{"id":"file-common"}],"first_id":"file-common","last_id":"file-common"}))}else{Json(json!({"id":"file-common"}))}
    }});
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = |names: &str| {
        let mut raw = String::from("general_settings: {master_key: client}\nmodel_list:\n");
        for name in names.chars() {
            raw += &format!(
                " - model_name: {name}\n   litellm_params: {{model: openai/demo, api_base: http://{addr}/{name}, api_key: fixture-{name}}}\n"
            );
        }
        raw
    };
    let mut s = Server::start(&config("AB"));
    let mut ids = vec![];
    for name in ["A", "B"] {
        let result = s
            .http
            .post(format!("{}/v1/files?model={name}", s.base))
            .bearer_auth("client")
            .body("payload")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        ids.push(result["id"].as_str().unwrap().to_owned());
        rx.try_recv().unwrap();
    }
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    let dir = std::mem::replace(&mut s.dir, tempfile::tempdir().unwrap());
    fs::write(dir.path().join("router.yaml"), config("B")).unwrap();
    let s = Server::launch(dir);
    let get = |path: &str| {
        s.http
            .get(format!("{}/v1/files{path}", s.base))
            .bearer_auth("client")
            .send()
    };
    assert_eq!(get(&format!("/{}", ids[0])).await.unwrap().status(), 404);
    assert!(rx.try_recv().is_err());
    let page = get("").await.unwrap().json::<Value>().await.unwrap();
    for id in [&page["data"][0]["id"], &page["first_id"], &page["last_id"]] {
        assert_eq!(id, &ids[1]);
    }
    let item = get(&format!("/{}", ids[1]))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(item["id"], ids[1]);
    for expected in ["/B/v1/files", "/B/v1/files/file-common"] {
        let (path, auth) = rx.try_recv().unwrap();
        assert_eq!(path, expected);
        assert_eq!(auth, "Bearer fixture-B");
    }
    assert!(rx.try_recv().is_err());
    task.abort();
}
#[tokio::test]
async fn managed_files_and_batches_keep_account_on_id_collisions() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::IntoResponse,
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router=Router::new().fallback(move|method:Method,uri:Uri,h:HeaderMap,body:String|{let tx=tx.clone();async move{
        let account=uri.path().split('/').nth(1).unwrap();
        assert_eq!(h["authorization"],format!("Bearer {account}"));
        tx.send(uri.to_string()).unwrap();
        let path=uri.path().split_once("/v1/").unwrap().1;
        match path {
            "files" if method==Method::POST=>Json(json!({"id":"file-common"})).into_response(),
            "files"=>Json(json!({"data":[{"id":"file-common"}],"first_id":"file-common","last_id":"file-common"})).into_response(),
            "batches"|"batches/batch-common"|"batches/batch-common/cancel"=>{
                if path=="batches"{let data:Value=serde_json::from_str(&body).unwrap();assert_eq!(data["input_file_id"],"file-common");assert_eq!(data["metadata"]["note"],"intact");}
                Json(json!({"id":"batch-common","input_file_id":"file-common","output_file_id":"file-result","error_file_id":"file-error"})).into_response()
            },
            "files/file-result/content"|"files/file-error/content"=>format!("{account}:{path}").into_response(),
            "files/file-common" if method==Method::DELETE=>StatusCode::NO_CONTENT.into_response(),
            _=>panic!("unexpected request {uri}")
        }
    }});
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let mut s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: A\n   litellm_params: {{model: openai/demo, api_base: http://{addr}/a, api_key: a}}\n - model_name: B\n   litellm_params: {{model: openai/demo, api_base: http://{addr}/b, api_key: b}}\n"
    ));
    let request = |method: Method, path: &str| {
        s.http
            .request(method, format!("{}/v1/{path}", s.base))
            .bearer_auth("client")
    };
    let mut files = vec![];
    let mut batches = vec![];
    for model in ["A", "B"] {
        let file = request(Method::POST, &format!("files?model={model}"))
            .body("payload")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let id = file["id"].as_str().unwrap().to_owned();
        assert!(id.starts_with("file-yr-"));
        let batch = request(Method::POST, "batches")
            .json(&json!({"input_file_id":id,"metadata":{"note":"intact"}}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(batch["input_file_id"], id);
        files.push(id);
        batches.push(batch);
    }
    let path = s.dir.path().join(".litellm-runtime/resource-bindings.json");
    let store = fs::read_to_string(&path).unwrap();
    assert!(store.contains(&files[0]));
    assert!(!store.contains("\"key\""));
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    let dir = std::mem::replace(&mut s.dir, tempfile::tempdir().unwrap());
    let mut s = Server::launch(dir);
    let request = |method: Method, path: &str| {
        s.http
            .request(method, format!("{}/v1/{path}", s.base))
            .bearer_auth("client")
    };
    assert_ne!(files[0], files[1]);
    assert_ne!(batches[0]["id"], batches[1]["id"]);
    for (i, account) in ["a", "b"].into_iter().enumerate() {
        let id = &files[i];
        let batch = batches[i]["id"].as_str().unwrap();
        let page = request(Method::GET, &format!("files?after={id}"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(page["first_id"], *id);
        assert_eq!(page["data"][0]["id"], *id);
        for (method, path) in [
            (Method::GET, format!("batches/{batch}")),
            (Method::POST, format!("batches/{batch}/cancel")),
        ] {
            let answer = request(method, &path)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            assert_eq!(answer, batches[i]);
        }
        for (field, suffix) in [("output_file_id", "result"), ("error_file_id", "error")] {
            let file = batches[i][field].as_str().unwrap();
            let content = request(Method::GET, &format!("files/{file}/content"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert_eq!(content, format!("{account}:files/file-{suffix}/content"));
        }
        let other = if i == 0 { "B" } else { "A" };
        assert_eq!(
            request(Method::GET, &format!("files/{id}?model={other}"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
        assert_eq!(
            request(Method::DELETE, &format!("files/{id}"))
                .send()
                .await
                .unwrap()
                .status(),
            204
        );
        assert_eq!(
            request(Method::GET, &format!("files/{id}"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }
    let saved = fs::read_to_string(path).unwrap();
    assert!(files.iter().all(|id| !saved.contains(id)));
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    let dir = std::mem::replace(&mut s.dir, tempfile::tempdir().unwrap());
    let config = dir.path().join("router.yaml");
    let raw = fs::read_to_string(&config)
        .unwrap()
        .replace("api_key: a", "api_key: rotated");
    fs::write(config, raw).unwrap();
    let s = Server::launch(dir);
    let batch = batches[0]["id"].as_str().unwrap();
    assert_eq!(
        s.http
            .get(format!("{}/v1/batches/{batch}", s.base))
            .bearer_auth("client")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let mut requests = Vec::new();
    while let Ok(uri) = rx.try_recv() {
        requests.push(uri);
    }
    assert_eq!(requests.len(), 16, "{requests:?}");
    assert!(requests.iter().all(|s| !s.contains("-yr-")));
    assert!(requests.contains(&"/a/v1/files?after=file-common".to_owned()));
    task.abort();
}
#[tokio::test]
async fn batch_files_resolve_attachments_and_reject_wrong_owner_before_upload() {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, Uri},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, h: HeaderMap, body: Bytes| {
        let tx = tx.clone();
        async move {
            tx.send((uri, h, body)).unwrap();
            Json(json!({"id":"file-original"}))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut config = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for name in ["A", "B"] {
        config += &format!(
            " - model_name: {name}\n   litellm_params: {{model: openai/demo, api_base: http://{addr}/{name}, api_key: {name}}}\n"
        );
    }
    for name in ["A", "B"] {
        config += &format!(
            " - model_name: Shared\n   litellm_params: {{model: openai/actual-{name}, api_base: http://{addr}/{name}, api_key: {name}}}\n"
        );
    }
    let server = Server::start(&config);
    let post = |suffix: &str| {
        server
            .http
            .post(format!("{}/v1/files{suffix}", server.base))
            .bearer_auth("client")
    };
    let mut ids = vec![];
    for name in ["A", "B"] {
        let reply = post(&format!("?model={name}"))
            .body("fixture")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        ids.push(reply["id"].clone());
        rx.try_recv().unwrap();
    }
    for second in [ids[1].clone(), json!("file-yr-unknown"), ids[0].clone()] {
        let first = json!({"custom_id":"one","method":"POST","url":"/v1/chat/completions","body":{"model":"A","messages":[{"role":"user","content":[{"type":"file","file":{"file_id":ids[0]}}]}]}});
        let last = json!({"custom_id":"two","method":"POST","url":"/v1/responses","body":{"model":"A","metadata":{"file_id":ids[0]},"input":[{"role":"user","content":[{"type":"input_file","file_id":second}]}]}});
        let form = reqwest::multipart::Form::new()
            .text("purpose", "batch")
            .part(
                "file",
                reqwest::multipart::Part::text(format!("{first}\n{last}\n"))
                    .file_name("input.jsonl"),
            );
        let reply = post("").multipart(form).send().await.unwrap();
        if second != ids[0] {
            assert_eq!(reply.status(), 400);
            assert!(rx.try_recv().is_err());
            continue;
        }
        assert_eq!(reply.status(), 200);
        let (uri, h, body) = rx.try_recv().unwrap();
        assert_eq!(uri.path(), "/A/v1/files");
        assert_eq!(h["authorization"], "Bearer A");
        let boundary = multer::parse_boundary(h["content-type"].to_str().unwrap()).unwrap();
        let mut parts = multer::Multipart::new(
            futures_util::stream::once(async move { Ok::<_, std::io::Error>(body) }),
            boundary,
        );
        assert_eq!(
            parts
                .next_field()
                .await
                .unwrap()
                .unwrap()
                .text()
                .await
                .unwrap(),
            "batch"
        );
        let file = parts
            .next_field()
            .await
            .unwrap()
            .unwrap()
            .text()
            .await
            .unwrap();
        let rows = file
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            rows[0]["body"]["messages"][0]["content"][0]["file"]["file_id"],
            "file-original"
        );
        assert_eq!(
            rows[1]["body"]["input"][0]["content"][0]["file_id"],
            "file-original"
        );
        assert_eq!(rows[1]["body"]["metadata"]["file_id"], ids[0]);
    }
    for (input, status) in [
        ("[]".to_owned(), 400),
        ("42".to_owned(), 400),
        (json!({"body":{"model":"Shared"}}).to_string(), 400),
        (
            format!(
                "{}\n{}",
                json!({"body":{"model":"Shared","input":"hello"}}),
                json!({"body":{"model":"Shared","input":[{"role":"user","content":[{"type":"input_file","file_id":ids[1]}]}]}})
            ),
            200,
        ),
    ] {
        let form = reqwest::multipart::Form::new()
            .text("purpose", "batch")
            .part(
                "file",
                reqwest::multipart::Part::text(input).file_name("batch.jsonl"),
            );
        let reply = post("").multipart(form).send().await.unwrap();
        assert_eq!(reply.status(), status);
        if status == 400 {
            assert!(rx.try_recv().is_err());
            continue;
        }
        let (uri, h, body) = rx.try_recv().unwrap();
        assert_eq!(uri.path(), "/B/v1/files");
        assert_eq!(h["authorization"], "Bearer B");
        let contents = std::str::from_utf8(&body).unwrap();
        assert_eq!(contents.matches("actual-B").count(), 2);
        assert!(contents.contains("file-original"));
        assert!(!contents.contains("file-yr-"));
    }
    task.abort();
}
#[tokio::test]
async fn batch_jsonl_resolves_public_models_before_upload() {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, Uri},
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, h: HeaderMap, body: Bytes| {
        let tx = tx.clone();
        async move {
            tx.send((uri, h, body)).unwrap();
            Json(json!({"id":"file-1"}))
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Public\n   litellm_params: {{model: openai/actual, api_key: first, api_base: http://{addr}/a}}\n - model_name: Other\n   litellm_params: {{model: openai/other, api_key: second, api_base: http://{addr}/b}}\n"
    ));
    for second in ["Public", "Other", "Unknown"] {
        let file=["Public",second].map(|name|json!({"custom_id":name,"method":"POST","url":"/v1/chat/completions","body":{"model":name,"messages":[{"role":"user","content":"Public"}]}}).to_string()).join("\r\n");
        let form = reqwest::multipart::Form::new()
            .part(
                "file",
                reqwest::multipart::Part::bytes(file.into_bytes()).file_name("requests.jsonl"),
            )
            .text("purpose", "batch");
        let response = s
            .http
            .post(format!("{}/v1/files", s.base))
            .bearer_auth("client")
            .multipart(form)
            .send()
            .await
            .unwrap();
        if second != "Public" {
            assert_eq!(response.status(), 400);
            assert!(rx.try_recv().is_err());
            continue;
        }
        assert_eq!(response.status(), 200);
        let (uri, h, body) = rx.recv().await.unwrap();
        assert_eq!(uri.path(), "/a/v1/files");
        assert_eq!(h["authorization"], "Bearer first");
        let boundary = multer::parse_boundary(h["content-type"].to_str().unwrap()).unwrap();
        let mut parts = multer::Multipart::new(
            futures_util::stream::once(async move { Ok::<_, std::io::Error>(body) }),
            boundary,
        );
        let field = parts.next_field().await.unwrap().unwrap();
        assert_eq!(field.file_name(), Some("requests.jsonl"));
        let data = field.text().await.unwrap();
        assert_eq!(data.lines().count(), 2);
        for line in data.lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["body"]["model"], "actual");
            assert_eq!(v["body"]["messages"][0]["content"], "Public");
            assert_eq!(v["custom_id"], "Public");
        }
        assert_eq!(
            parts
                .next_field()
                .await
                .unwrap()
                .unwrap()
                .text()
                .await
                .unwrap(),
            "batch"
        );
    }
    task.abort();
}
#[tokio::test]
async fn files_and_batches_resources_are_forwarded_without_model_selection() {
    use axum::{
        body::{Body, to_bytes},
        extract::Request,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let upstream = axum::Router::new().fallback(move |request: Request<Body>| {
        let tx = tx.clone();
        async move {
            let method = request.method().clone();
            let path = request.uri().path().to_owned();
            let headers: HeaderMap = request.headers().clone();
            let body = to_bytes(request.into_body(), 1024 * 1024).await.unwrap();
            tx.send((method, path.clone(), headers, body.to_vec()))
                .unwrap();
            let (status, content_type, body) = if path == "/v1/files" {
                (
                    StatusCode::OK,
                    "application/json",
                    br#"{"id":"file-1"}"#.to_vec(),
                )
            } else if path.ends_with("/content") {
                (
                    StatusCode::OK,
                    "application/octet-stream",
                    b"file-content".to_vec(),
                )
            } else if path.starts_with("/v1/batches") {
                (
                    StatusCode::OK,
                    "application/json",
                    br#"{"id":"batch-1"}"#.to_vec(),
                )
            } else {
                (StatusCode::NO_CONTENT, "application/json", Vec::new())
            };
            (status, [("content-type", content_type)], body).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_base: http://{address}/v1, api_key: upstream}}\n   model_info: {{upstream_url_surface: openai/chat}}\n"
    ));
    let create = server
        .http
        .post(format!("{}/v1/files", server.base))
        .bearer_auth("client")
        .header("content-type", "application/octet-stream")
        .body("payload")
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), 200);
    assert_eq!(create.json::<Value>().await.unwrap()["id"], "file-1");
    let content = server
        .http
        .get(format!("{}/v1/files/file-1/content", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(content.status(), 200);
    assert_eq!(content.bytes().await.unwrap().as_ref(), b"file-content");
    let batch = server
        .http
        .post(format!("{}/v1/batches", server.base))
        .bearer_auth("client")
        .json(&json!({"input_file_id":"file-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(batch.status(), 200);
    assert_eq!(batch.json::<Value>().await.unwrap()["id"], "batch-1");
    let delete = server
        .http
        .delete(format!("{}/v1/files/file-1", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 204);
    for expected in [
        ("POST", "/v1/files"),
        ("GET", "/v1/files/file-1/content"),
        ("POST", "/v1/batches"),
        ("DELETE", "/v1/files/file-1"),
    ] {
        let (method, path, headers, _) = rx.try_recv().unwrap();
        assert_eq!(method.as_str(), expected.0);
        assert_eq!(path, expected.1);
        assert_eq!(headers["authorization"], "Bearer upstream");
    }
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn structured_output_and_system_blocks_cross_protocols() {
    use axum::{Json, Router, http::Uri};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router=Router::new().fallback(move|uri:Uri,Json(v):Json<Value>|{let tx=tx.clone();async move{tx.send((uri.path().to_string(),v)).unwrap();Json(match uri.path(){"/v1/chat/completions"=>json!({"choices":[{"message":{"content":"{}"},"finish_reason":"stop"}]}),"/v1/messages"=>json!({"content":[{"type":"text","text":"{}"}]}),"/v1/responses"=>json!({"output":[{"type":"message","content":[{"type":"output_text","text":"{}"}]}]}),_=>panic!("wrong path")})}});
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let mut raw = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for (name, surface) in [
        ("Chat", "openai/chat"),
        ("Messages", "anthropic"),
        ("Responses", "openai/responses"),
    ] {
        raw += &format!(
            " - model_name: {name}\n   litellm_params: {{model: openai/actual, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: {surface}}}\n"
        )
    }
    let s = Server::start(&raw);
    let schema =
        json!({"type":"object","properties":{},"additionalProperties":false,"required":[]});
    let flat = json!({"type":"json_schema","name":"answer","strict":true,"schema":schema});
    let nested =
        json!({"type":"json_schema","json_schema":{"name":"answer","strict":true,"schema":schema}});
    let blocks = json!([{"type":"text","text":"first"},{"type":"text","text":"second"}]);
    for (src, dst) in [
        ("responses", "Chat"),
        ("chat/completions", "Responses"),
        ("responses", "Messages"),
        ("messages", "Responses"),
        ("messages", "Chat"),
        ("chat/completions", "Messages"),
    ] {
        let mut body = match src {
            "responses" => {
                json!({"instructions":"first","input":"hi","text":{"format":flat},"reasoning":{"effort":"low"}})
            }
            "messages" => {
                json!({"system":blocks,"max_tokens":16,"messages":[{"role":"user","content":"hi"}],"output_config":{"effort":"low","format":{"type":"json_schema","schema":schema}}})
            }
            _ => {
                json!({"messages":[{"role":"system","content":blocks},{"role":"user","content":"hi"}],"response_format":nested,"reasoning_effort":"low"})
            }
        };
        body["model"] = dst.into();
        let response = s
            .http
            .post(format!("{}/v1/{src}", s.base))
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let answer = response.json::<Value>().await.unwrap();
        assert_eq!(
            match src {
                "responses" => &answer["output"][0]["content"][0]["text"],
                "messages" => &answer["content"][0]["text"],
                _ => &answer["choices"][0]["message"]["content"],
            },
            "{}"
        );
        let (path, up) = rx.try_recv().unwrap();
        match dst {
            "Chat" => {
                assert_eq!(path, "/v1/chat/completions");
                assert_eq!(up["response_format"]["json_schema"]["schema"], schema);
                if src == "responses" {
                    assert_eq!(up["response_format"], nested)
                } else {
                    assert_eq!(up["messages"][0]["content"], blocks)
                }
                assert_eq!(up["reasoning_effort"], "low");
                assert!(up.get("text").is_none() && up.get("output_config").is_none())
            }
            "Responses" => {
                assert_eq!(path, "/v1/responses");
                assert_eq!(up["instructions"], "first\nsecond");
                assert_eq!(up["text"]["format"]["schema"], schema);
                if src == "chat/completions" {
                    assert_eq!(up["text"]["format"], flat)
                }
                assert_eq!(up["reasoning"]["effort"], "low");
                assert!(up.get("response_format").is_none())
            }
            _ => {
                assert_eq!(path, "/v1/messages");
                assert_eq!(
                    up["output_config"],
                    json!({"effort":"low","format":{"type":"json_schema","schema":schema}})
                );
                if src == "chat/completions" {
                    assert_eq!(up["system"], blocks)
                }
                assert!(up.get("response_format").is_none())
            }
        }
    }
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn probe_selects_deployment_and_checks_actual_inference() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Uri},
        response::IntoResponse,
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, h: HeaderMap, Json(v): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send((uri.path().to_string(), h, v)).unwrap();
            match uri.path() {
                "/a/v1/chat/completions" => {
                    Json(json!({"choices":[{"message":{"content":"OK"}}]})).into_response()
                }
                "/b/v1/messages" => {
                    Json(json!({"content":[{"type":"text","text":"OK"}]})).into_response()
                }
                "/c/v1/responses" => {
                    Json(json!({"error":{"message":"private-error"}})).into_response()
                }
                _ => axum::http::StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let mut raw = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for (name, surface) in [
        ("a", "openai/chat"),
        ("b", "anthropic"),
        ("c", "openai/responses"),
    ] {
        raw += &format!(
            " - model_name: Same\n   litellm_params: {{model: openai/target-{name}, api_base: http://{addr}/{name}, api_key: key-{name}}}\n   model_info: {{provider: {name}, id: {name}1234567, upstream_url_surface: {surface}}}\n"
        )
    }
    let s = Server::start(&raw);
    let login = s
        .http
        .post(format!("{}/ipc/web/login", s.base))
        .json(&json!({"password":"test-pass"}))
        .send()
        .await
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let probe = |provider: &str, id: &str| {
        s.ipc(
            cookie,
            "probe",
            json!({"kind":"reachability","provider_id":provider,"model_id":id}),
        )
    };
    assert_eq!(probe("a", "b1234567").await["result"]["ok"], false);
    assert!(rx.try_recv().is_err());
    for name in ["b", "a", "c"] {
        let reply = probe(name, &format!("{name}1234567")).await;
        assert_eq!(reply["result"]["available"], name != "c", "{reply}");
        assert!(!reply.to_string().contains("private-error"));
        for _ in 0..3 {
            let (path, h, v) = rx.try_recv().unwrap();
            assert!(path.starts_with(&format!("/{name}/v1/")));
            assert_eq!(v["model"], format!("target-{name}"));
            if path.ends_with("/messages") {
                assert_eq!(h["x-api-key"], format!("key-{name}"));
                assert!(!h.contains_key("authorization"));
            } else {
                assert_eq!(h["authorization"], format!("Bearer key-{name}"));
            }
        }
    }
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn ipc_web_launch_grants_a_browser_session() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream =
        axum::Router::new().fallback(|| async { axum::Json(json!({"data":[{"id":"demo"}]})) });
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nproviders:\n  default: {{api_base: http://{address}}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_base: http://{address}}}\n   model_info: {{provider: default}}\n"
    ));
    let login = server
        .http
        .post(format!("{}/ipc/web/login", server.base))
        .json(&json!({"password":"test-pass"}))
        .send()
        .await
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let launch = server.ipc(&cookie, "web_launch_url", json!({})).await;
    let url = reqwest::Url::parse(launch["result"]["url"].as_str().unwrap()).unwrap();
    assert_eq!(url.path(), "/ui/");
    let credential = url.fragment().unwrap().strip_prefix("launch=").unwrap();
    let enter = |secret: &str| {
        server
            .http
            .post(format!("{}/ipc/web/launch", server.base))
            .json(&json!({"launch":secret}))
            .send()
    };
    assert_eq!(enter("wrong").await.unwrap().status(), 401);
    let response = enter(credential).await.unwrap();
    assert_eq!(response.status(), 200);
    let launched_cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    assert_eq!(
        server.ipc(launched_cookie, "snapshot", json!({})).await["ok"],
        true
    );
    let probe = server
        .ipc(&cookie, "probe", json!({"provider_id":"default"}))
        .await;
    assert_eq!(probe["result"]["ok"], true, "{probe}");
    upstream_task.abort();
}

#[tokio::test]
async fn relay_failed_manual_read_keeps_only_valid_observations() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router=Router::new().fallback(move|uri:Uri|{let tx=tx.clone();async move{match uri.path(){
 "/api/v1/keys"=>Json(json!({"data":(1..=4).map(|id|json!({"id":id,"status":"active","key":"fixture","group_id":1})).collect::<Vec<_>>()})).into_response(),
 "/v1/models"=>{tx.send(()).unwrap();StatusCode::SERVICE_UNAVAILABLE.into_response()},
 _=>StatusCode::NOT_FOUND.into_response()}}});
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let s = Server::start(include_str!("../config.example.yaml"));
    let file = relay_fixture(s.dir.path());
    let stamp = (chrono::Utc::now() - chrono::Duration::minutes(5))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let expired = (chrono::Utc::now() - chrono::Duration::minutes(35))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let previous=(1..=4).map(|id|json!({"id":format!("sub2api-{id}"),"group_id":"1","models_group_id":if id==3{"2"}else{"1"},"models_observed_at":if id==2{&expired}else{&stamp},"enabled":true,"models":if id==4{json!([])}else{json!(["Stored"])}})).collect::<Vec<_>>();
    fs::write(&file,json!({"version":3,"stations":[{"id":"site","type":"sub2api","origin":format!("http://{addr}")}],"accounts":[{"id":"demo","station_id":"site","label":"Demo","type":"sub2api","session":{"cookie":"test=session"},"resources":previous}]}).to_string()).unwrap();
    let login = s
        .http
        .post(format!("{}/ipc/web/login", s.base))
        .json(&json!({"password":"test-pass"}))
        .send()
        .await
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let response = s
        .http
        .post(format!("{}/ipc/host/relay/resources", s.base))
        .header("cookie", cookie)
        .json(&json!({"account_id":"demo","revision":0,"force":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    for _ in 0..4 {
        rx.try_recv().unwrap()
    }
    assert!(rx.try_recv().is_err());
    let doc: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    let r = &doc["accounts"][0]["resources"];
    assert_eq!(r[0]["models"], json!(["Stored"]));
    assert_eq!(r[0]["models_observed_at"], stamp);
    assert_eq!(r[3]["models_observed_at"], stamp);
    for i in [1, 2] {
        assert_eq!(r[i]["models"], json!([]));
        assert_eq!(r[i]["models_observed_at"], "");
    }
    task.abort();
}

#[tokio::test]
async fn relay_explicit_refresh_reads_every_enabled_key_and_tracks_group_changes() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Uri},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let round = calls.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router=Router::new().fallback(move|uri:Uri,h:HeaderMap|{let round=round.clone();let tx=tx.clone();async move{
 let data=match uri.path(){
 "/api/v1/keys"=>{let n=round.fetch_add(1,Ordering::SeqCst);json!([{"id":1,"key":"first","status":"active","group_id":if n>=3{2}else{1}},{"id":2,"key":"second","status":"active","group_id":1},{"id":3,"key":"disabled","status":"disabled","group_id":1}])},
 "/v1/models"=>{assert!(!h.contains_key("cookie"));let key=h["authorization"].to_str().unwrap().strip_prefix("Bearer ").unwrap();tx.send(key.to_string()).unwrap();json!([{"id":format!("{key}-{}",round.load(Ordering::SeqCst))}])},
 "/api/v1/user/profile"=>json!({"balance":3}),"/api/v1/groups/available"=>json!([]),"/api/v1/groups/rates"=>json!({}),_=>panic!("unexpected endpoint")};Json(json!({"data":data}))}});
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let s = Server::start(include_str!("../config.example.yaml"));
    let file = relay_fixture(s.dir.path());
    fs::write(&file,json!({"version":3,"stations":[{"id":"site","type":"sub2api","origin":format!("http://{addr}")}],"accounts":[{"id":"demo","station_id":"site","label":"Demo","type":"sub2api","session":{"cookie":"test=session"}}]}).to_string()).unwrap();
    let login = s
        .http
        .post(format!("{}/ipc/web/login", s.base))
        .json(&json!({"password":"test-pass"}))
        .send()
        .await
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    for (rev, expected) in [
        (0, vec!["first", "second"]),
        (1, vec![]),
        (2, vec!["first", "second"]),
        (3, vec!["first"]),
    ] {
        let mut body = json!({"account_id":"demo","revision":rev});
        if rev == 2 {
            body["force"] = true.into()
        }
        let response = s
            .http
            .post(format!("{}/ipc/host/relay/resources", s.base))
            .header("cookie", cookie)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut seen = Vec::new();
        while let Ok(k) = rx.try_recv() {
            seen.push(k)
        }
        seen.sort();
        assert_eq!(seen, expected);
        let doc: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let keys = &doc["accounts"][0]["resources"];
        assert_eq!(
            keys[0]["models"][0],
            if rev == 3 {
                "first-4"
            } else if rev == 2 {
                "first-3"
            } else {
                "first-1"
            }
        );
        assert_eq!(
            keys[1]["models"][0],
            if rev >= 2 { "second-3" } else { "second-1" }
        );
        assert_eq!(keys[2]["models"], json!([]));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    task.abort();
}

#[tokio::test]
async fn failed_group_refresh_retains_last_verified_groups_for_alignment() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", l.local_addr().unwrap());
    let router = Router::new().fallback(|uri: Uri| async move {
        match uri.path() {
            "/api/v1/keys" => {
                Json(json!({"data":[{"id":1,"name":"New group","status":"inactive","group_id":9}]}))
                    .into_response()
            }
            _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let s = Server::start(include_str!("../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let file = relay_fixture(s.dir.path());
    fs::write(&file,json!({"version":3,"stations":[{"id":"s","type":"sub2api","origin":origin}],"accounts":[{"id":"a","station_id":"s","label":"Fixture","type":"sub2api","session":{"cookie":"fixture=session"},"groups":[{"id":"7","name":"Old group"}]}]}).to_string()).unwrap();
    let reply = s
        .http
        .post(format!("{}/ipc/host/relay/resources", s.base))
        .header("cookie", &cookie)
        .json(&json!({"revision":0,"account_id":"a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    let result=s.ipc(&cookie,"dispatch",json!({"revision":1,"action":{"domain":"relay_accounts","type":"api_key.set_auto_grouping","payload":{"account_id":"a","enabled":true}}})).await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["revision"], 2, "{result}");
    let snap = s.ipc(&cookie, "snapshot", json!({})).await;
    let a = &snap["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(a["pending_operation_count"], 2, "{a}");
    assert!(
        a["accounts"][0]["resources"]
            .as_array()
            .is_some_and(|rows| {
                rows.len() == 2
                    && rows[0]["id"] == "sub2api-1"
                    && rows[0]["name"] == "New group"
                    && rows[0]["pending_delete"] == true
                    && rows[1]["name"] == "Old group"
                    && rows[1]["group_id"] == "7"
                    && rows[1]["enabled"] == true
            }),
        "{a}"
    );
    assert_eq!(a["accounts"][0]["groups"][0]["name"], "Old group", "{a}");
    task.abort();
}
#[tokio::test]
async fn relay_group_alignment_preserves_identity_and_isolates_account_drafts() {
    let s = Server::start(include_str!("../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let file = relay_fixture(s.dir.path());
    let resources = json!([
        {"id":"sub2api-1","group_id":"7","name":"Old","enabled":false},
        {"id":"sub2api-2","group_id":"7","name":"Duplicate","enabled":true},
        {"id":"sub2api-3","group_id":"gone","name":"Alpha","enabled":true,"models":["Stale"]},
        {"id":"sub2api-4","group_id":"","name":"Unrelated","enabled":true}
    ]);
    let raw=json!({"version":3,"stations":[{"id":"s","type":"sub2api","origin":"https://example.test"}],"accounts":[
        {"id":"a","station_id":"s","label":"A","type":"sub2api","login_status":"signed_in","session":{"cookie":"session=a"},"groups":[{"id":"7","name":"Main"},{"id":"8","name":"Alpha Plus"},{"id":"9","name":"Beta"}],"resources":resources},
        {"id":"b","station_id":"s","label":"B","type":"sub2api","login_status":"signed_in","session":{"cookie":"session=b"},"groups":[],"resources":resources}
    ]}).to_string();
    fs::write(&file, &raw).unwrap();
    let dispatch = |revision, kind, payload| {
        s.ipc(&cookie,"dispatch",json!({"revision":revision,"action":{"domain":"relay_accounts","type":kind,"payload":payload}}))
    };
    let toggle = |rev, id, enabled| {
        dispatch(
            rev,
            "api_key.set_auto_grouping",
            json!({"account_id":id,"enabled":enabled}),
        )
    };
    let first = toggle(0, "a", true).await;
    assert_eq!(first["result"], json!({"revision":1}), "{first}");
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    let rows = &relay["accounts"][0]["resources"];
    assert_eq!(rows.as_array().unwrap().len(), 5);
    assert_eq!(rows[0]["id"], "sub2api-1");
    assert_eq!(rows[0]["name"], "Main");
    assert_eq!(rows[0]["enabled"], true);
    assert_eq!(rows[1]["id"], "sub2api-2");
    assert_eq!(rows[1]["pending_delete"], true);
    assert_eq!(rows[2]["id"], "sub2api-3");
    assert_eq!(rows[2]["group_id"], "8");
    assert_eq!(rows[2]["models"], json!([]));
    assert_eq!(rows[3]["id"], "sub2api-4");
    assert_eq!(rows[3]["pending_delete"], true);
    assert_eq!(rows[4]["name"], "Beta");
    assert!(rows[4]["id"].as_str().unwrap().starts_with("pending-"));
    assert_eq!(
        dispatch(1, "api_key.auto_group_align", json!({"account_id":"a"})).await["ok"],
        true
    );
    assert_eq!(toggle(2, "b", true).await["ok"], true);
    let again = s.ipc(&cookie, "snapshot", json!({})).await;
    let after = &again["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(after["pending_operations"], relay["pending_operations"]);
    assert_eq!(
        after["accounts"][1]["resources"].as_array().unwrap().len(),
        4
    );
    assert_eq!(toggle(3, "b", false).await["ok"], true);
    assert_eq!(
        dispatch(
            4,
            "api_key.update",
            json!({"account_id":"b","resource_id":"sub2api-1","name":"Other draft"})
        )
        .await["ok"],
        true
    );
    assert_eq!(toggle(5, "a", false).await["ok"], true);
    let reverted = s.ipc(&cookie, "snapshot", json!({})).await;
    let final_state = &reverted["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(final_state["pending_operation_count"], 1);
    assert_eq!(
        final_state["accounts"][1]["resources"][0]["name"],
        "Other draft"
    );
    assert_eq!(
        final_state["accounts"][0]["resources"][2]["models"],
        json!(["Stale"])
    );
    assert_eq!(fs::read_to_string(file).unwrap(), raw);
}
#[tokio::test]
async fn relay_key_mutations_apply_to_station_and_read_back() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};
    for family in ["newapi", "sub2api"] {
        let new = family == "newapi";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let row = if new {
            json!({"id":21,"name":"Old","group":"7","status":1,"remain_quota":39,"model_limits":"specific"})
        } else {
            json!({"id":21,"name":"Old","group_id":7,"status":"active"})
        };
        let upstream = Arc::new(Mutex::new((Some(row), Vec::<String>::new())));
        let shared = upstream.clone();
        let router = Router::new().fallback(move |method: Method, uri: Uri, body: String| {
            let shared = shared.clone();
            async move {
                let mut st = shared.lock().unwrap();
                let path = uri.path();
                match (method.as_str(), path) {
                    ("GET", "/api/token/" | "/api/v1/keys") => {
                        Json(json!({"data":{"items":st.0.iter().collect::<Vec<_>>()}}))
                            .into_response()
                    }
                    ("GET", "/api/token/21") => Json(json!({"data":st.0})).into_response(),
                    ("PUT", "/api/token/" | "/api/v1/keys/21") => {
                        let update: Value = serde_json::from_str(&body).unwrap();
                        if new && uri.query() != Some("status_only=true") {
                            assert_eq!(update["remain_quota"], 39);
                            assert_eq!(update["model_limits"], "specific");
                        }
                        st.0.as_mut()
                            .unwrap()
                            .as_object_mut()
                            .unwrap()
                            .extend(update.as_object().unwrap().clone());
                        st.1.push(
                            method.to_string() + " " + uri.path_and_query().unwrap().as_str(),
                        );
                        Json(json!({"success":true})).into_response()
                    }
                    ("DELETE", "/api/token/21" | "/api/v1/keys/21") => {
                        st.0 = None;
                        st.1.push(method.to_string() + " " + path);
                        StatusCode::NO_CONTENT.into_response()
                    }
                    _ => panic!("unexpected {method} {uri}"),
                }
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let s = Server::start(include_str!("../config.example.yaml"));
        let c = s.login_cookie().await;
        let file = relay_fixture(s.dir.path());
        let rid = format!("{family}-21");
        fs::write(&file,json!({"version":3,"stations":[{"id":"s","type":family,"origin":origin}],"accounts":[{"id":"a","label":"Fixture","type":family,"station_id":"s","login_status":"signed_in","session":{"cookie":"local=session"},"groups":[{"id":"8","name":"Group Eight"}],"resources":[{"id":rid,"name":"Old","enabled":true,"group_id":"7"}]}]}).to_string()).unwrap();
        let dispatch = |rev, typ, payload| {
            s.ipc(&c,"dispatch",json!({"revision":rev,"action":{"domain":"relay_accounts","type":typ,"payload":payload}}))
        };
        let apply = |rev| {
            s.ipc(
                &c,
                "apply",
                json!({"revision":rev,"domain":"relay_accounts"}),
            )
        };
        for (rev, typ, payload) in [
            (
                0,
                "api_key.update",
                json!({"account_id":"a","resource_id":rid,"name":"Renamed"}),
            ),
            (
                1,
                "api_key.set_group",
                json!({"account_id":"a","resource_id":rid,"group_id":"8"}),
            ),
            (
                2,
                "api_key.set_enabled",
                json!({"account_id":"a","resource_id":rid,"enabled":false}),
            ),
        ] {
            assert_eq!(dispatch(rev, typ, payload).await["ok"], true);
        }
        assert!(upstream.lock().unwrap().1.is_empty());
        let result = apply(3).await;
        assert_eq!(result["result"]["completed_operations"], 3, "{result}");
        let data: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let r = &data["accounts"][0]["resources"][0];
        assert_eq!(r["group_id"], "8");
        assert_eq!(r["name"], "Renamed");
        assert_eq!(r["enabled"], false);
        assert_eq!(
            dispatch(
                4,
                "api_key.delete",
                json!({"account_id":"a","resource_id":rid})
            )
            .await["ok"],
            true
        );
        let result = apply(5).await;
        assert_eq!(result["result"]["completed_operations"], 1, "{result}");
        let data: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(data["accounts"][0]["resources"], json!([]));
        let st = upstream.lock().unwrap();
        assert!(st.0.is_none());
        assert_eq!(
            st.1,
            if new {
                vec![
                    "PUT /api/token/",
                    "PUT /api/token/",
                    "PUT /api/token/?status_only=true",
                    "DELETE /api/token/21",
                ]
            } else {
                vec![
                    "PUT /api/v1/keys/21",
                    "PUT /api/v1/keys/21",
                    "PUT /api/v1/keys/21",
                    "DELETE /api/v1/keys/21",
                ]
            }
        );
        task.abort();
    }
}
#[tokio::test]
async fn relay_create_reconciles_after_restart_without_repeating_post() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let writes = Arc::new(AtomicUsize::new(0));
    let calls = writes.clone();
    let reads = Arc::new(AtomicUsize::new(0));
    let gets = reads.clone();
    let router=Router::new().fallback(move|method:Method,uri:Uri,body:String|{ let calls=calls.clone(); let gets=gets.clone();async move{
   match (method,uri.path()){
    (Method::POST,"/api/v1/keys")=>{assert_eq!(serde_json::from_str::<Value>(&body).unwrap(),json!({"name":"Created","group_id":7}));calls.fetch_add(1,SeqCst);StatusCode::SERVICE_UNAVAILABLE.into_response()},
    (Method::GET,"/api/v1/keys")=>{let read=gets.fetch_add(1,SeqCst);let rows=if calls.load(SeqCst)>0&&read>0{json!([{"id":21,"name":"Created","status":"active","group_id":7,"key":"local-fixture-secret"}])}else{json!([])};Json(json!({"code":0,"data":{"items":rows}})).into_response()},
    (Method::GET,"/v1/models")=>Json(json!({"data":[{"id":"model-a"}]})).into_response(),
    _=>panic!("unexpected fixture request {uri}")
   }
 }});
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut s = Server::start(include_str!("../config.example.yaml"));
    let c = s.login_cookie().await;
    let path = relay_fixture(s.dir.path());
    let journal = s.dir.path().join("relay-apply-operations.json");
    let raw=json!({"version":3,"stations":[{"id":"s","type":"sub2api","origin":origin}],"accounts":[{"id":"a","station_id":"s","label":"Fixture","type":"sub2api","session":{"cookie":"local=session"},"login_status":"signed_in","groups":[{"id":"7","name":"Group"}],"resources":[]}]}).to_string();
    fs::write(&path, &raw).unwrap();
    let args = json!({"revision":0,"action":{"domain":"relay_accounts","type":"api_key.create","payload":{"account_id":"a","name":"Created","group_id":"7"}}});
    let staged = s.ipc(&c, "dispatch", args).await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(writes.load(SeqCst), 0);
    assert!(!journal.exists());
    let apply = s
        .ipc(&c, "apply", json!({"revision":1,"domain":"relay_accounts"}))
        .await;
    assert_eq!(apply["ok"], true, "{apply}");
    assert_eq!(apply["result"]["status"], "partial", "{apply}");
    assert_eq!(apply["result"]["applied"], false, "{apply}");
    assert_eq!(apply["result"]["completed_operations"], 0, "{apply}");
    assert_eq!(apply["result"]["pending_operations"], 1, "{apply}");
    assert_eq!(
        apply["result"]["issues"],
        json!([{
            "code":"relay_apply",
            "message":"Relay synchronization has work that still needs attention."
        }]),
        "{apply}"
    );
    assert_eq!(apply["result"]["domains"], json!([]), "{apply}");
    assert_eq!(writes.load(SeqCst), 1);
    let log = fs::read_to_string(&journal).unwrap();
    let logged: Value = serde_json::from_str(&log).unwrap();
    assert_eq!(logged["operations"][0]["state"], "local_pending");
    assert_eq!(logged["operations"][0]["reconciles"], 1);
    assert_eq!(logged["operations"][0]["sends"], 1);
    assert_eq!(
        logged["operations"][0]["error"],
        "Created relay API key requires reconciliation"
    );
    assert!(!log.contains("local=session"));
    let after_first: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(after_first["accounts"][0]["resources"], json!([]));
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    let dir = std::mem::replace(&mut s.dir, tempfile::tempdir().unwrap());
    drop(s);
    let s = Server::launch(dir);
    let c = s.login_cookie().await;
    let snap = s.ipc(&c, "snapshot", json!({})).await;
    let resumed_revision = snap["result"]["snapshot"]["revision"].as_u64().unwrap();
    assert_eq!(
        snap["result"]["snapshot"]["domains"]["relay_accounts"]["pending_operation_count"],
        1
    );
    let applied = s
        .ipc(
            &c,
            "apply",
            json!({"revision":resumed_revision,"domain":"relay_accounts"}),
        )
        .await;
    assert_eq!(applied["result"]["status"], "applied", "{applied}");
    assert_eq!(applied["result"]["applied"], true, "{applied}");
    assert_eq!(applied["result"]["completed_operations"], 1, "{applied}");
    assert_eq!(applied["result"]["pending_operations"], 0, "{applied}");
    assert_eq!(applied["result"]["issues"], json!([]), "{applied}");
    assert_eq!(
        applied["result"]["domains"],
        json!(["relay_accounts"]),
        "{applied}"
    );
    assert_eq!(writes.load(SeqCst), 1);
    let disk = fs::read_to_string(&path).unwrap();
    assert!(!disk.contains("local-fixture-secret"));
    let v: Value = serde_json::from_str(&disk).unwrap();
    assert_eq!(v["accounts"][0]["resources"][0]["id"], "sub2api-21");
    assert_eq!(
        v["accounts"][0]["resources"][0]["models"],
        json!(["model-a"])
    );
    let value: Value = serde_json::from_slice(&fs::read(journal).unwrap()).unwrap();
    assert_eq!(value["operations"], json!([]));
    task.abort();
}
#[tokio::test]
async fn relay_disabled_create_reaches_station_and_reconciles_lost_response() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};
    for family in ["newapi", "sub2api"] {
        for lose_response in [false, true] {
            let newapi = family == "newapi";
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let upstream = Arc::new(Mutex::new((Vec::<Value>::new(), Vec::<String>::new())));
            let shared = upstream.clone();
            let router = Router::new().fallback(move |method: Method, uri: Uri, body: String| {
                let shared = shared.clone();
                async move {
                    let path = uri.path();
                    match (method.as_str(), path) {
                        ("GET", "/api/token/" | "/api/v1/keys") => {
                            let state = shared.lock().unwrap();
                            Json(json!({"code":0,"success":true,"data":{"items":state.0}}))
                                .into_response()
                        }
                        ("POST", "/api/token/" | "/api/v1/keys") => {
                            let sent: Value = serde_json::from_str(&body).unwrap();
                            let mut state = shared.lock().unwrap();
                            if newapi {
                                assert_eq!(path, "/api/token/");
                                assert_eq!(
                                    sent,
                                    json!({
                                        "name":"Disabled create",
                                        "unlimited_quota":true,
                                        "group":"7"
                                    })
                                );
                                state.0.push(json!({
                                    "id":31,"name":"Disabled create","group":"7","status":1
                                }));
                            } else {
                                assert_eq!(path, "/api/v1/keys");
                                assert_eq!(sent, json!({"name":"Disabled create","group_id":7}));
                                state.0.push(json!({
                                    "id":31,"name":"Disabled create","group_id":7,"status":"active"
                                }));
                            }
                            state.1.push(format!("POST {path}"));
                            if lose_response {
                                StatusCode::SERVICE_UNAVAILABLE.into_response()
                            } else {
                                Json(json!({
                                    "code":0,"success":true,"data":{"id":31}
                                }))
                                .into_response()
                            }
                        }
                        ("PUT", "/api/token/" | "/api/v1/keys/31") => {
                            let sent: Value = serde_json::from_str(&body).unwrap();
                            let mut state = shared.lock().unwrap();
                            if newapi {
                                assert_eq!(uri.query(), Some("status_only=true"));
                                assert_eq!(sent, json!({"id":31,"status":2}));
                                state.0[0]["status"] = json!(2);
                                state.1.push("PUT /api/token/?status_only=true".into());
                            } else {
                                assert_eq!(path, "/api/v1/keys/31");
                                assert_eq!(sent, json!({"status":"inactive"}));
                                state.0[0]["status"] = json!("inactive");
                                state.1.push("PUT /api/v1/keys/31".into());
                            }
                            Json(json!({"code":0,"success":true,"data":{}})).into_response()
                        }
                        _ => panic!("unexpected fixture request {method} {uri}"),
                    }
                }
            });
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let s = Server::start(include_str!("../config.example.yaml"));
            let cookie = s.login_cookie().await;
            let path = relay_fixture(s.dir.path());
            let journal = s.dir.path().join("relay-apply-operations.json");
            fs::write(
                &path,
                json!({
                    "version":3,
                    "stations":[{"id":"s","type":family,"origin":origin}],
                    "accounts":[{
                        "id":"a","station_id":"s","label":"Fixture","type":family,
                        "session":{"cookie":"local=session"},"login_status":"signed_in",
                        "groups":[{"id":"7","name":"Group"}],"resources":[]
                    }]
                })
                .to_string(),
            )
            .unwrap();
            let staged = s
                .ipc(
                    &cookie,
                    "dispatch",
                    json!({"revision":0,"action":{
                        "domain":"relay_accounts","type":"api_key.create","payload":{
                            "account_id":"a","name":"Disabled create","group_id":"7","enabled":false
                        }
                    }
                    }),
                )
                .await;
            assert_eq!(staged["ok"], true, "{staged}");
            let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
            let account =
                &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
            assert_eq!(account["resources"][0]["enabled"], false, "{snapshot}");
            assert_eq!(account["pending_operation_count"], 1, "{snapshot}");
            assert!(upstream.lock().unwrap().1.is_empty());
            let disk_before = fs::read(&path).unwrap();

            let applied = s
                .ipc(
                    &cookie,
                    "apply",
                    json!({"revision":1,"domain":"relay_accounts"}),
                )
                .await;
            assert_eq!(applied["ok"], true, "{applied}");
            let post = if newapi {
                "POST /api/token/"
            } else {
                "POST /api/v1/keys"
            };
            let put = if newapi {
                "PUT /api/token/?status_only=true"
            } else {
                "PUT /api/v1/keys/31"
            };
            if lose_response {
                assert_eq!(applied["result"]["status"], "partial", "{applied}");
                assert_eq!(applied["result"]["applied"], false, "{applied}");
                assert_eq!(applied["result"]["completed_operations"], 0, "{applied}");
                assert_eq!(applied["result"]["pending_operations"], 1, "{applied}");
                assert_eq!(applied["result"]["domains"], json!([]), "{applied}");
                assert_eq!(
                    applied["result"]["issues"],
                    json!([{
                        "code":"relay_apply",
                        "message":"Relay synchronization has work that still needs attention."
                    }]),
                    "{applied}"
                );
                assert_eq!(applied["result"]["revision"], 2, "{applied}");
                assert_eq!(fs::read(&path).unwrap(), disk_before);
                let writes = upstream.lock().unwrap().1.clone();
                assert_eq!(writes, vec![post.to_owned()], "{family} lose=true");
                let journal: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
                let operation = &journal["operations"][0];
                assert_eq!(operation["state"], "staged", "{journal}");
                assert_eq!(
                    operation["error"], "Relay API key change requires retry",
                    "{journal}"
                );
                assert_eq!(operation["sends"], 1, "{journal}");
                assert_eq!(
                    operation["resource_id"],
                    format!("{family}-31"),
                    "{journal}"
                );
                let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
                let account =
                    &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
                assert_eq!(account["resources"][0]["id"], format!("{family}-31"));
                assert_eq!(account["resources"][0]["enabled"], true, "{snapshot}");

                let retried = s
                    .ipc(
                        &cookie,
                        "apply",
                        json!({"revision":2,"domain":"relay_accounts"}),
                    )
                    .await;
                assert_eq!(retried["ok"], true, "{retried}");
                assert_eq!(retried["result"]["status"], "applied", "{retried}");
                assert_eq!(retried["result"]["applied"], true, "{retried}");
                assert_eq!(retried["result"]["completed_operations"], 1, "{retried}");
                assert_eq!(retried["result"]["pending_operations"], 0, "{retried}");
                assert_eq!(retried["result"]["issues"], json!([]), "{retried}");
                assert_eq!(
                    retried["result"]["domains"],
                    json!(["relay_accounts"]),
                    "{retried}"
                );
                let writes = upstream.lock().unwrap().1.clone();
                assert_eq!(
                    writes,
                    vec![post.to_owned(), put.to_owned()],
                    "{family} lose=true retry"
                );
            } else {
                assert_eq!(applied["result"]["completed_operations"], 1, "{applied}");
                assert_eq!(applied["result"]["pending_operations"], 0, "{applied}");
                assert_eq!(applied["result"]["status"], "applied", "{applied}");
                assert_eq!(applied["result"]["applied"], true, "{applied}");
                assert_eq!(applied["result"]["issues"], json!([]), "{applied}");
                assert_eq!(
                    applied["result"]["domains"],
                    json!(["relay_accounts"]),
                    "{applied}"
                );
                let writes = upstream.lock().unwrap().1.clone();
                assert_eq!(
                    writes,
                    vec![post.to_owned(), put.to_owned()],
                    "{family} lose=false"
                );
            }
            let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let resource = &saved["accounts"][0]["resources"][0];
            assert_eq!(resource["id"], format!("{family}-31"));
            assert_eq!(resource["name"], "Disabled create");
            assert_eq!(resource["enabled"], false);
            let journal: Value = serde_json::from_slice(&fs::read(journal).unwrap()).unwrap();
            assert_eq!(journal["operations"], json!([]));
            task.abort();
        }
    }
}
#[tokio::test]
async fn relay_metadata_write_failures_return_partial_and_retry_without_repeating_post() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};
    for family in ["newapi", "sub2api"] {
        for lose_response in [false, true] {
            let newapi = family == "newapi";
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let state = Arc::new(Mutex::new((
                Vec::<Value>::new(),
                Vec::<String>::new(),
                0usize,
            )));
            let shared = state.clone();
            let router = Router::new().fallback(move |method: Method, uri: Uri, body: String| {
                let state = shared.clone();
                async move {
                    let path = uri.path();
                    match (method.as_str(), path) {
                        ("GET", "/api/token/" | "/api/v1/keys") => {
                            let state = state.lock().unwrap();
                            Json(json!({"code":0,"success":true,"data":{"items":state.0}}))
                                .into_response()
                        }
                        ("POST", "/api/token/" | "/api/v1/keys") => {
                            let sent: Value = serde_json::from_str(&body).unwrap();
                            let mut state = state.lock().unwrap();
                            if newapi {
                                assert_eq!(path, "/api/token/");
                                assert_eq!(
                                    sent,
                                    json!({
                                        "name":"Metadata create",
                                        "unlimited_quota":true,
                                        "group":"7"
                                    })
                                );
                                state.0.push(json!({
                                    "id":31,"name":"Metadata create","group":"7","status":1
                                }));
                            } else {
                                assert_eq!(path, "/api/v1/keys");
                                assert_eq!(sent, json!({"name":"Metadata create","group_id":7}));
                                state.0.push(json!({
                                    "id":31,"name":"Metadata create","group_id":7,"status":"active"
                                }));
                            }
                            state.1.push(format!("POST {path}"));
                            Json(json!({"code":0,"success":true,"data":{"id":31}})).into_response()
                        }
                        ("PUT", "/api/token/" | "/api/v1/keys/31") => {
                            let sent: Value = serde_json::from_str(&body).unwrap();
                            let mut state = state.lock().unwrap();
                            if newapi {
                                assert_eq!(uri.query(), Some("status_only=true"));
                                assert_eq!(sent, json!({"id":31,"status":2}));
                                state.1.push("PUT /api/token/?status_only=true".into());
                            } else {
                                assert_eq!(path, "/api/v1/keys/31");
                                assert_eq!(sent, json!({"status":"inactive"}));
                                state.1.push("PUT /api/v1/keys/31".into());
                            }
                            let attempt = state.2;
                            state.2 += 1;
                            if attempt > 0 || lose_response {
                                state.0[0]["status"] =
                                    if newapi { json!(2) } else { json!("inactive") };
                            }
                            if attempt == 0 {
                                if lose_response || newapi {
                                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                                } else {
                                    (
                                        StatusCode::BAD_REQUEST,
                                        Json(json!({
                                            "success":false,"message":"metadata validation refused"
                                        })),
                                    )
                                        .into_response()
                                }
                            } else {
                                Json(json!({"code":0,"success":true,"data":{}})).into_response()
                            }
                        }
                        _ => panic!("unexpected fixture request {method} {uri}"),
                    }
                }
            });
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let s = Server::start(include_str!("../config.example.yaml"));
            let cookie = s.login_cookie().await;
            let path = relay_fixture(s.dir.path());
            let journal = s.dir.path().join("relay-apply-operations.json");
            fs::write(
                &path,
                json!({
                    "version":3,
                    "stations":[{"id":"s","type":family,"origin":origin}],
                    "accounts":[{
                        "id":"a","station_id":"s","label":"Fixture","type":family,
                        "session":{"cookie":"local=session"},"login_status":"signed_in",
                        "groups":[{"id":"7","name":"Group"}],"resources":[]
                    }]
                })
                .to_string(),
            )
            .unwrap();
            let disk_before = fs::read(&path).unwrap();
            let staged = s
                .ipc(
                    &cookie,
                    "dispatch",
                    json!({"revision":0,"action":{
                        "domain":"relay_accounts","type":"api_key_create","payload":{
                            "account_id":"a","name":"Metadata create","group_id":"7","enabled":false
                        }
                    }
                    }),
                )
                .await;
            assert_eq!(staged["ok"], true, "{staged}");
            let revision = staged["result"]["revision"].as_u64().unwrap();

            let first = s
                .ipc(
                    &cookie,
                    "apply",
                    json!({"revision":revision,"domain":"relay_accounts"}),
                )
                .await;
            assert_eq!(first["ok"], true, "{first}");
            assert_eq!(first["result"]["status"], "partial", "{first}");
            assert_eq!(first["result"]["applied"], false, "{first}");
            assert_eq!(first["result"]["completed_operations"], 0, "{first}");
            assert_eq!(first["result"]["pending_operations"], 1, "{first}");
            assert_eq!(first["result"]["domains"], json!([]), "{first}");
            assert_eq!(
                first["result"]["issues"],
                json!([{
                    "code":"relay_apply",
                    "message":"Relay synchronization has work that still needs attention."
                }]),
                "{first}"
            );
            assert_eq!(first["result"]["revision"], revision + 1, "{first}");
            assert_eq!(
                fs::read(&path).unwrap(),
                disk_before,
                "{family} lose={lose_response}: metadata failure must not commit the account document"
            );
            let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
            let account =
                &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
            assert_eq!(account["pending_operation_count"], 1, "{snapshot}");
            let resource = account["resources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|resource| resource["id"] == format!("{family}-31"))
                .expect("created key remains visible in the failed Apply draft");
            assert_eq!(resource["name"], "Metadata create", "{snapshot}");
            assert_eq!(resource["enabled"], true, "{snapshot}");
            let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            let operation = &saved["operations"][0];
            assert_eq!(operation["kind"], "api_key_create", "{saved}");
            assert_eq!(operation["state"], "staged", "{saved}");
            assert_eq!(
                operation["error"], "Relay API key change requires retry",
                "{saved}"
            );
            assert_eq!(operation["resource_id"], format!("{family}-31"), "{saved}");
            assert_eq!(
                operation["remote_resource_id"],
                format!("{family}-31"),
                "{saved}"
            );
            assert!(operation.get("sends").is_none(), "{saved}");

            let retried = s
                .ipc(
                    &cookie,
                    "apply",
                    json!({"revision":revision + 1,"domain":"relay_accounts"}),
                )
                .await;
            assert_eq!(retried["ok"], true, "{retried}");
            assert_eq!(retried["result"]["status"], "applied", "{retried}");
            assert_eq!(retried["result"]["applied"], true, "{retried}");
            assert_eq!(retried["result"]["completed_operations"], 1, "{retried}");
            assert_eq!(retried["result"]["pending_operations"], 0, "{retried}");
            assert_eq!(retried["result"]["issues"], json!([]), "{retried}");
            assert_eq!(
                retried["result"]["domains"],
                json!(["relay_accounts"]),
                "{retried}"
            );
            let writes = &state.lock().unwrap().1;
            assert_eq!(
                writes
                    .iter()
                    .filter(|write| write.starts_with("POST"))
                    .count(),
                1,
                "{family} lose={lose_response}: {writes:?}"
            );
            assert_eq!(
                writes
                    .iter()
                    .filter(|write| write.starts_with("PUT"))
                    .count(),
                2,
                "{family} lose={lose_response}: {writes:?}"
            );
            let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            assert_eq!(saved["operations"], json!([]));
            let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let resource = &saved["accounts"][0]["resources"][0];
            assert_eq!(resource["id"], format!("{family}-31"));
            assert_eq!(resource["enabled"], false);
            task.abort();
        }
    }
}
#[tokio::test]
async fn relay_logout_during_staged_updates_does_not_interrupt_remote_boundary() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    };
    use tokio::sync::Notify;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let rows = Arc::new(Mutex::new(Vec::<Value>::new()));
    for (id, name) in [(11, "First"), (12, "Second")] {
        rows.lock().unwrap().push(json!({
            "id":id,"name":name,"status":1,"group":"7",
            "allow_ips":"","expired_time":-1,"remain_quota":0,
            "unlimited_quota":true,"model_limits_enabled":false,
            "model_limits":"","cross_group_retry":false
        }));
    }
    let writes = Arc::new(Mutex::new(Vec::<(u64, bool)>::new()));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let logged_out = Arc::new(AtomicBool::new(false));
    let shared_rows = rows.clone();
    let shared_writes = writes.clone();
    let shared_entered = entered.clone();
    let shared_release = release.clone();
    let shared_logged_out = logged_out.clone();
    let router = Router::new().fallback(move |method: Method, uri: Uri, body: String| {
        let rows = shared_rows.clone();
        let writes = shared_writes.clone();
        let entered = shared_entered.clone();
        let release = shared_release.clone();
        let logged_out = shared_logged_out.clone();
        async move {
            match (method.as_str(), uri.path()) {
                ("GET", "/api/token/") => {
                    let rows = rows.lock().unwrap().clone();
                    Json(json!({"code":0,"success":true,"data":{"items":rows}})).into_response()
                }
                ("GET", "/api/token/11" | "/api/token/12") => {
                    let id = uri
                        .path()
                        .rsplit('/')
                        .next()
                        .unwrap()
                        .parse::<u64>()
                        .unwrap();
                    let row = rows
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|row| row["id"] == id)
                        .cloned()
                        .unwrap();
                    Json(json!({"code":0,"success":true,"data":row})).into_response()
                }
                ("PUT", "/api/token/") => {
                    let sent: Value = serde_json::from_str(&body).unwrap();
                    let id = sent["id"].as_u64().unwrap();
                    writes.lock().unwrap().push((id, logged_out.load(SeqCst)));
                    if id == 11 {
                        entered.notify_one();
                        release.notified().await;
                    } else {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    let mut rows = rows.lock().unwrap();
                    let row = rows.iter_mut().find(|row| row["id"] == id).unwrap();
                    row["name"] = sent["name"].clone();
                    Json(json!({"code":0,"success":true,"data":{}})).into_response()
                }
                _ => panic!("unexpected fixture request {method} {uri}"),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(include_str!("../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let path = relay_fixture(s.dir.path());
    let journal = s.dir.path().join("relay-apply-operations.json");
    fs::write(
        &path,
        json!({
            "version":3,
            "stations":[{"id":"s","type":"newapi","origin":origin}],
            "accounts":[{
                "id":"a","station_id":"s","label":"Fixture","type":"newapi",
                "session":{"cookie":"local=session"},"login_status":"signed_in",
                "groups":[{"id":"7","name":"Group"}],
                "resources":[
                    {"id":"newapi-11","name":"First","enabled":true,"group_id":"7"},
                    {"id":"newapi-12","name":"Second","enabled":true,"group_id":"7"}
                ]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let disk_before = fs::read(&path).unwrap();
    let first = s
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":0,"action":{
                "domain":"relay_accounts","type":"api_key_update",
                "payload":{"account_id":"a","resource_id":"newapi-11","name":"Renamed First"}
            }}),
        )
        .await;
    assert_eq!(first["ok"], true, "{first}");
    let second = s
        .ipc(
            &cookie,
            "dispatch",
            json!({"revision":first["result"]["revision"],"action":{
                "domain":"relay_accounts","type":"api_key_update",
                "payload":{"account_id":"a","resource_id":"newapi-12","name":"Renamed Second"}
            }}),
        )
        .await;
    assert_eq!(second["ok"], true, "{second}");
    let revision = second["result"]["revision"].as_u64().unwrap();

    let client = s.http.clone();
    let base = s.base.clone();
    let apply_cookie = cookie.clone();
    let apply = tokio::spawn(async move {
        client
            .post(format!("{base}/ipc"))
            .header("cookie", apply_cookie)
            .json(&json!({
                "protocol_version":1,
                "request_id":uuid::Uuid::new_v4().simple().to_string(),
                "method":"apply",
                "params":{"revision":revision,"domain":"relay_accounts"}
            }))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the first staged update never reached the station");
    let logout = s
        .http
        .post(format!("{}/ipc/web/logout", s.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), reqwest::StatusCode::OK);
    assert_eq!(logout.json::<Value>().await.unwrap(), json!({"ok":true}));
    logged_out.store(true, SeqCst);
    release.notify_one();
    let applied = tokio::time::timeout(std::time::Duration::from_secs(30), apply)
        .await
        .expect("Apply did not finish after logout")
        .unwrap();

    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(applied["result"]["status"], "partial", "{applied}");
    assert_eq!(applied["result"]["applied"], false, "{applied}");
    assert_eq!(applied["result"]["completed_operations"], 0, "{applied}");
    assert_eq!(applied["result"]["pending_operations"], 2, "{applied}");
    assert_eq!(applied["result"]["domains"], json!([]), "{applied}");
    assert_eq!(applied["result"]["revision"], revision + 1, "{applied}");
    assert_eq!(
        applied["result"]["issues"],
        json!([{
            "code":"relay_apply",
            "message":"Relay synchronization has work that still needs attention."
        }]),
        "{applied}"
    );
    assert_eq!(
        *writes.lock().unwrap(),
        vec![(11, false), (12, true)],
        "the second write must continue after logout"
    );
    assert_eq!(rows.lock().unwrap()[0]["name"], "Renamed First");
    assert_eq!(fs::read(&path).unwrap(), disk_before);
    let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    let operations = saved["operations"].as_array().unwrap();
    assert_eq!(operations.len(), 2, "{saved}");
    let first_saved = operations
        .iter()
        .find(|operation| operation["resource_id"] == "newapi-11")
        .expect("the successful first operation must remain journaled");
    assert_eq!(first_saved["state"], "local_pending", "{saved}");
    assert_eq!(first_saved["error"], "", "{saved}");
    let second_saved = operations
        .iter()
        .find(|operation| operation["resource_id"] == "newapi-12")
        .expect("the retryable second operation must remain journaled");
    assert_eq!(second_saved["state"], "staged", "{saved}");
    assert_eq!(
        second_saved["error"], "Relay API key change requires retry",
        "{saved}"
    );
    task.abort();
}

#[tokio::test]
async fn relay_post_boundary_metadata_put_success_then_key_list_failure_returns_partial() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};

    for family in ["newapi", "sub2api"] {
        for mutation in ["create", "update"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let initial = if mutation == "update" {
                if family == "newapi" {
                    vec![json!({
                        "id":31,"name":"Primary","status":1,"group":"7",
                        "allow_ips":"","expired_time":-1,"remain_quota":0,
                        "unlimited_quota":true,"model_limits_enabled":false,
                        "model_limits":"","cross_group_retry":false
                    })]
                } else {
                    vec![json!({
                        "id":31,"name":"Primary","status":"active",
                        "group_id":7,"key":"sk-test"
                    })]
                }
            } else {
                Vec::new()
            };
            let state = Arc::new(Mutex::new((initial, false, Vec::<String>::new())));
            let shared = state.clone();
            let router = Router::new().fallback(move |method: Method, uri: Uri, body: String| {
                let state = shared.clone();
                let family = family;
                async move {
                    let path = uri.path();
                    let list = matches!(
                        (family, path),
                        ("newapi", "/api/token/") | ("sub2api", "/api/v1/keys")
                    );
                    match method.as_str() {
                        "GET" if list => {
                            let state = state.lock().unwrap();
                            if state.1 {
                                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                            }
                            Json(json!({"code":0,"success":true,"data":{"items":state.0}}))
                                .into_response()
                        }
                        "GET" if family == "newapi" && path == "/api/token/31" => {
                            let row = state.lock().unwrap().0[0].clone();
                            Json(json!({"code":0,"success":true,"data":row})).into_response()
                        }
                        "GET" if path == "/v1/models" => {
                            Json(json!({"data":[{"id":"model-a"}]})).into_response()
                        }
                        "POST" if list => {
                            let sent: Value = serde_json::from_str(&body).unwrap();
                            let mut state = state.lock().unwrap();
                            let (group, id) = if family == "newapi" {
                                assert_eq!(sent["name"], "Created");
                                (sent["group"].clone(), 42)
                            } else {
                                assert_eq!(sent, json!({"name":"Created","group_id":7}));
                                (sent["group_id"].clone(), 42)
                            };
                            state.0.push(if family == "newapi" {
                                json!({"id":id,"name":"Created","status":1,"group":group})
                            } else {
                                json!({"id":id,"name":"Created","status":"active","group_id":group,"key":"sk-test"})
                            });
                            state.2.push(format!("POST {path}"));
                            Json(json!({"code":0,"success":true,"data":{"id":id}}))
                                .into_response()
                        }
                        "POST" if family == "newapi" && path.ends_with("/key") => {
                            Json(json!({"code":0,"success":true,"data":{"key":"sk-test"}}))
                                .into_response()
                        }
                        "PUT" if list || path.starts_with("/api/v1/keys/") => {
                            let sent: Value = serde_json::from_str(&body).unwrap();
                            let mut state = state.lock().unwrap();
                            let id = if family == "newapi" {
                                sent["id"].as_u64().unwrap()
                            } else {
                                path.rsplit('/').next().unwrap().parse::<u64>().unwrap()
                            };
                            let row = state.0.iter_mut().find(|row| row["id"] == id).unwrap();
                            if let Some(name) = sent.get("name") {
                                row["name"] = name.clone();
                            }
                            if let Some(status) = sent.get("status") {
                                row["status"] = status.clone();
                            }
                            if let Some(group) = sent.get("group") {
                                row["group"] = group.clone();
                            }
                            if let Some(group) = sent.get("group_id") {
                                row["group_id"] = group.clone();
                            }
                            state.2.push(format!(
                                "PUT {path}{}",
                                uri.query().map(|q| format!("?{q}")).unwrap_or_default()
                            ));
                            state.1 = true;
                            Json(json!({"code":0,"success":true,"data":{}})).into_response()
                        }
                        _ => panic!("unexpected fixture request {method} {uri}"),
                    }
                }
            });
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let s = Server::start(include_str!("../config.example.yaml"));
            let cookie = s.login_cookie().await;
            let path = relay_fixture(s.dir.path());
            let journal = s.dir.path().join("relay-apply-operations.json");
            let resource_id = format!("{family}-31");
            fs::write(
                &path,
                json!({
                    "version":3,
                    "stations":[{"id":"s","type":family,"origin":origin}],
                    "accounts":[{
                        "id":"a","station_id":"s","label":"Fixture","type":family,
                        "session":{"cookie":"local=session"},"login_status":"signed_in",
                        "groups":[{"id":"7","name":"Group"}],
                        "resources":if mutation == "update" {
                            json!([{"id":resource_id,"name":"Primary","enabled":true,"group_id":"7"}])
                        } else {
                            json!([])
                        }
                    }]
                })
                .to_string(),
            )
            .unwrap();
            let disk_before = fs::read(&path).unwrap();
            let staged = s
                .ipc(
                    &cookie,
                    "dispatch",
                    json!({"revision":0,"action":{
                        "domain":"relay_accounts",
                        "type":if mutation == "create" {"api_key_create"} else {"api_key_update"},
                        "payload":if mutation == "create" {
                            json!({"account_id":"a","name":"Created","group_id":"7","enabled":false})
                        } else {
                            json!({"account_id":"a","resource_id":resource_id,"name":"Renamed"})
                        }
                    }}),
                )
                .await;
            assert_eq!(staged["ok"], true, "{staged}");
            let revision = staged["result"]["revision"].as_u64().unwrap();

            let applied = s
                .ipc(
                    &cookie,
                    "apply",
                    json!({"revision":revision,"domain":"relay_accounts"}),
                )
                .await;
            assert_eq!(applied["ok"], true, "{family} {mutation}: {applied}");
            assert_eq!(
                applied["result"]["status"], "partial",
                "{family} {mutation}: {applied}"
            );
            assert_eq!(applied["result"]["applied"], false, "{applied}");
            assert_eq!(applied["result"]["completed_operations"], 0, "{applied}");
            assert_eq!(applied["result"]["pending_operations"], 1, "{applied}");
            assert_eq!(applied["result"]["domains"], json!([]), "{applied}");
            assert_eq!(applied["result"]["revision"], revision + 1, "{applied}");
            assert_eq!(
                applied["result"]["issues"],
                json!([{
                    "code":"relay_apply",
                    "message":"Relay synchronization has work that still needs attention."
                }]),
                "{applied}"
            );
            assert_eq!(fs::read(&path).unwrap(), disk_before, "{family} {mutation}");
            let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            let operation = &saved["operations"][0];
            assert_eq!(operation["state"], "remote_applied", "{saved}");
            assert_eq!(
                operation["error"],
                if mutation == "create" {
                    ""
                } else {
                    "Relay API key operation requires reconciliation"
                },
                "{family} {mutation}: {saved}"
            );
            assert!(operation.get("sends").is_none(), "{saved}");
            let writes_before_retry = state.lock().unwrap().2.clone();

            state.lock().unwrap().1 = false;
            let retried = s
                .ipc(
                    &cookie,
                    "apply",
                    json!({"revision":revision + 1,"domain":"relay_accounts"}),
                )
                .await;
            assert_eq!(retried["ok"], true, "{family} {mutation}: {retried}");
            assert_eq!(
                retried["result"]["status"], "applied",
                "{family} {mutation}: {retried}"
            );
            assert_eq!(retried["result"]["pending_operations"], 0, "{retried}");
            assert_eq!(state.lock().unwrap().2, writes_before_retry);
            task.abort();
        }
    }
}

#[tokio::test]
async fn relay_delete_failures_match_coordinator_partial_and_lost_response_contract() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};
    for family in ["newapi", "sub2api"] {
        for lose_response in [false, true] {
            let newapi = family == "newapi";
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let state = Arc::new(Mutex::new(Vec::<Value>::new()));
            if newapi {
                state.lock().unwrap().push(json!({
                    "id":1,"name":"Delete Me","status":1,"group":"7"
                }));
            } else {
                state.lock().unwrap().push(json!({
                    "id":1,"name":"Delete Me","status":"active","group_id":7
                }));
            }
            let shared = state.clone();
            let router = Router::new().fallback(move |method: Method, uri: Uri, _body: String| {
                let state = shared.clone();
                async move {
                    match (method.as_str(), uri.path()) {
                        ("GET", "/api/token/" | "/api/v1/keys") => {
                            let rows = state.lock().unwrap().clone();
                            Json(json!({"code":0,"success":true,"data":{"items":rows}}))
                                .into_response()
                        }
                        ("DELETE", "/api/token/1" | "/api/v1/keys/1") => {
                            if lose_response {
                                state.lock().unwrap().clear();
                                StatusCode::SERVICE_UNAVAILABLE.into_response()
                            } else if newapi {
                                StatusCode::SERVICE_UNAVAILABLE.into_response()
                            } else {
                                (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({
                                        "success":false,"message":"delete validation refused"
                                    })),
                                )
                                    .into_response()
                            }
                        }
                        _ => panic!("unexpected fixture request {method} {uri}"),
                    }
                }
            });
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let s = Server::start(include_str!("../config.example.yaml"));
            let cookie = s.login_cookie().await;
            let path = relay_fixture(s.dir.path());
            let journal = s.dir.path().join("relay-apply-operations.json");
            fs::write(
                &path,
                json!({
                    "version":3,
                    "stations":[{"id":"s","type":family,"origin":origin}],
                    "accounts":[{
                        "id":"a","station_id":"s","label":"Fixture","type":family,
                        "session":{"cookie":"local=session"},"login_status":"signed_in",
                        "groups":[{"id":"7","name":"Group"}],
                        "resources":[{"id":format!("{family}-1"),"name":"Delete Me","enabled":true}]
                    }]
                })
                .to_string(),
            )
            .unwrap();
            let staged = s
                .ipc(
                    &cookie,
                    "dispatch",
                    json!({"revision":0,"action":{
                        "domain":"relay_accounts","type":"api_key_delete","payload":{
                            "account_id":"a","resource_id":format!("{family}-1")
                        }
                    }
                    }),
                )
                .await;
            assert_eq!(staged["ok"], true, "{staged}");
            let revision = staged["result"]["revision"].as_u64().unwrap();
            let applied = s
                .ipc(
                    &cookie,
                    "apply",
                    json!({"revision":revision,"domain":"relay_accounts"}),
                )
                .await;
            assert_eq!(applied["ok"], true, "{applied}");
            assert_eq!(applied["result"]["revision"], revision + 1, "{applied}");
            assert_eq!(
                applied["result"]["domains"],
                json!(["relay_accounts"]),
                "{applied}"
            );
            if lose_response {
                assert_eq!(applied["result"]["status"], "applied", "{applied}");
                assert_eq!(applied["result"]["applied"], true, "{applied}");
                assert_eq!(applied["result"]["completed_operations"], 1, "{applied}");
                assert_eq!(applied["result"]["pending_operations"], 0, "{applied}");
                assert_eq!(applied["result"]["issues"], json!([]), "{applied}");
                let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
                assert_eq!(saved["operations"], json!([]));
                let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                assert_eq!(saved["accounts"][0]["resources"], json!([]));
            } else {
                assert_eq!(applied["result"]["status"], "partial", "{applied}");
                assert_eq!(applied["result"]["applied"], false, "{applied}");
                assert_eq!(applied["result"]["completed_operations"], 0, "{applied}");
                assert_eq!(applied["result"]["pending_operations"], 1, "{applied}");
                assert_eq!(
                    applied["result"]["issues"],
                    json!([{
                        "code":"relay_apply",
                        "message":"Relay synchronization has work that still needs attention."
                    }]),
                    "{applied}"
                );
                let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
                let operation = &saved["operations"][0];
                assert_eq!(operation["kind"], "api_key_delete", "{saved}");
                assert_eq!(operation["state"], "staged", "{saved}");
                assert_eq!(
                    operation["error"], "Relay API key deletion requires retry",
                    "{saved}"
                );
                assert_eq!(operation["sends"], 1, "{saved}");
                let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                assert_eq!(
                    saved["accounts"][0]["resources"][0]["id"],
                    format!("{family}-1")
                );
            }
            task.abort();
        }
    }
}
#[tokio::test]
async fn relay_post_boundary_delete_accepted_then_checkpoint_failure_returns_partial() {
    use axum::{
        Json, Router,
        http::{Method, Uri},
        response::IntoResponse,
    };
    use std::{
        os::unix::fs::PermissionsExt,
        sync::{Arc, Mutex},
    };

    for family in ["newapi", "sub2api"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let row = if family == "newapi" {
            json!({"id":1,"name":"Delete Me","status":1,"group":"7"})
        } else {
            json!({"id":1,"name":"Delete Me","status":"active","group_id":7})
        };
        let state = Arc::new(Mutex::new((vec![row], 0usize)));
        let s = Server::start(include_str!("../config.example.yaml"));
        let cookie = s.login_cookie().await;
        let path = relay_fixture(s.dir.path());
        let journal = s.dir.path().join("relay-apply-operations.json");
        let runtime_root = s.dir.path().to_path_buf();
        let original_permissions = fs::metadata(&runtime_root).unwrap().permissions();
        let shared = state.clone();
        let route_root = runtime_root.clone();
        let router = Router::new().fallback(move |method: Method, uri: Uri, _body: String| {
            let state = shared.clone();
            let route_root = route_root.clone();
            async move {
                match (method.as_str(), uri.path()) {
                    ("GET", "/api/token/" | "/api/v1/keys") => {
                        let rows = state.lock().unwrap().0.clone();
                        Json(json!({"code":0,"success":true,"data":{"items":rows}})).into_response()
                    }
                    ("DELETE", "/api/token/1" | "/api/v1/keys/1") => {
                        let mut state = state.lock().unwrap();
                        state.0.clear();
                        state.1 += 1;
                        fs::set_permissions(&route_root, fs::Permissions::from_mode(0o555))
                            .unwrap();
                        Json(json!({"code":0,"success":true,"data":{}})).into_response()
                    }
                    _ => panic!("unexpected fixture request {method} {uri}"),
                }
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let resource_id = format!("{family}-1");
        fs::write(
            &path,
            json!({
                "version":3,
                "stations":[{"id":"s","type":family,"origin":origin}],
                "accounts":[{
                    "id":"a","station_id":"s","label":"Fixture","type":family,
                    "session":{"cookie":"local=session"},"login_status":"signed_in",
                    "groups":[{"id":"7","name":"Group"}],
                    "resources":[{"id":resource_id,"name":"Delete Me","enabled":true}]
                }]
            })
            .to_string(),
        )
        .unwrap();
        let staged = s
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision":0,"action":{
                    "domain":"relay_accounts","type":"api_key_delete","payload":{
                        "account_id":"a","resource_id":resource_id
                    }
                }}),
            )
            .await;
        assert_eq!(staged["ok"], true, "{staged}");
        let revision = staged["result"]["revision"].as_u64().unwrap();

        let applied = s
            .ipc(
                &cookie,
                "apply",
                json!({"revision":revision,"domain":"relay_accounts"}),
            )
            .await;
        fs::set_permissions(&runtime_root, original_permissions).unwrap();
        assert_eq!(applied["ok"], true, "{family}: {applied}");
        assert_eq!(
            applied["result"]["status"], "partial",
            "{family}: {applied}"
        );
        assert_eq!(applied["result"]["applied"], false, "{applied}");
        assert_eq!(applied["result"]["completed_operations"], 0, "{applied}");
        assert_eq!(applied["result"]["pending_operations"], 1, "{applied}");
        assert_eq!(
            applied["result"]["domains"],
            json!(["relay_accounts"]),
            "{applied}"
        );
        assert_eq!(applied["result"]["revision"], revision + 1, "{applied}");
        assert_eq!(
            applied["result"]["issues"],
            json!([{
                "code":"relay_apply",
                "message":"Relay synchronization has work that still needs attention."
            }]),
            "{applied}"
        );
        let committed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            committed["accounts"][0]["resources"][0]["id"], resource_id,
            "{family}: {committed}"
        );
        let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        let operation = &saved["operations"][0];
        assert_eq!(operation["state"], "local_pending", "{saved}");
        assert_eq!(
            operation["error"], "Relay API key operation requires reconciliation",
            "{saved}"
        );
        assert!(operation.get("sends").is_none(), "{saved}");
        let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
        let account = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
        assert_eq!(account["pending_operation_count"], 1, "{snapshot}");
        assert_eq!(account["resources"][0]["id"], format!("{family}-1"));

        let retried = s
            .ipc(
                &cookie,
                "apply",
                json!({"revision":revision + 1,"domain":"relay_accounts"}),
            )
            .await;
        assert_eq!(retried["ok"], true, "{family}: {retried}");
        assert_eq!(
            retried["result"]["status"], "applied",
            "{family}: {retried}"
        );
        assert_eq!(retried["result"]["completed_operations"], 1, "{retried}");
        assert_eq!(retried["result"]["pending_operations"], 0, "{retried}");
        assert_eq!(
            retried["result"]["domains"],
            json!(["relay_accounts"]),
            "{retried}"
        );
        assert_eq!(state.lock().unwrap().1, 1, "{family}");
        let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        assert_eq!(saved["operations"], json!([]), "{family}: {saved}");
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["accounts"][0]["resources"], json!([]), "{family}");
        task.abort();
    }
}

#[tokio::test]
async fn relay_offline_mutations_journal_local_pending_and_return_partial() {
    for family in ["newapi", "sub2api"] {
        for mutation in ["create", "update"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);
            let s = Server::start(include_str!("../config.example.yaml"));
            let cookie = s.login_cookie().await;
            let path = relay_fixture(s.dir.path());
            let journal = s.dir.path().join("relay-apply-operations.json");
            let resource = json!({
                "id":format!("{family}-1"),
                "name":"Primary",
                "enabled":true,
                "group_id":"7"
            });
            fs::write(
                &path,
                json!({
                    "version":3,
                    "stations":[{"id":"s","type":family,"origin":origin}],
                    "accounts":[{
                        "id":"a","station_id":"s","label":"Fixture","type":family,
                        "session":{"cookie":"local=session"},"login_status":"signed_in",
                        "groups":[{"id":"7","name":"Group"}],
                        "resources":if mutation == "update" { json!([resource]) } else { json!([]) }
                    }]
                })
                .to_string(),
            )
            .unwrap();
            let staged = s
                .ipc(
                    &cookie,
                    "dispatch",
                    json!({"revision":0,"action":{
                        "domain":"relay_accounts",
                        "type":if mutation == "create" {"api_key_create"} else {"api_key_update"},
                        "payload":if mutation == "create" {
                            json!({"account_id":"a","name":"Offline","group_id":"7"})
                        } else {
                            json!({"account_id":"a","resource_id":format!("{family}-1"),"name":"Renamed"})
                        }
                    }}),
                )
                .await;
            assert_eq!(staged["ok"], true, "{staged}");
            let revision = staged["result"]["revision"].as_u64().unwrap();
            let disk_before = fs::read(&path).unwrap();

            let applied = s
                .ipc(
                    &cookie,
                    "apply",
                    json!({"revision":revision,"domain":"relay_accounts"}),
                )
                .await;
            assert_eq!(applied["ok"], true, "{applied}");
            assert_eq!(applied["result"]["status"], "partial", "{applied}");
            assert_eq!(applied["result"]["applied"], false, "{applied}");
            assert_eq!(applied["result"]["completed_operations"], 0, "{applied}");
            assert_eq!(applied["result"]["pending_operations"], 1, "{applied}");
            assert_eq!(applied["result"]["domains"], json!([]), "{applied}");
            assert_eq!(
                applied["result"]["issues"],
                json!([{
                    "code":"relay_apply",
                    "message":"Relay synchronization has work that still needs attention."
                }]),
                "{applied}"
            );
            assert_eq!(applied["result"]["revision"], revision + 1, "{applied}");
            assert_eq!(fs::read(&path).unwrap(), disk_before);
            let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            let operation = &saved["operations"][0];
            assert_eq!(operation["state"], "local_pending", "{saved}");
            assert_eq!(
                operation["error"], "Relay API key operation requires reconciliation",
                "{saved}"
            );
            assert_eq!(operation["sends"], 1, "{saved}");
            if mutation == "create" {
                assert!(
                    operation["resource_id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("pending-"))
                );
            } else {
                assert_eq!(operation["resource_id"], format!("{family}-1"));
            }
            let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
            let account =
                &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
            assert_eq!(account["pending_operation_count"], 1, "{snapshot}");
            if mutation == "create" {
                assert!(
                    account["resources"][0]["id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("pending-"))
                );
                assert_eq!(account["resources"][0]["name"], "Offline", "{snapshot}");
            } else {
                assert_eq!(account["resources"][0]["name"], "Renamed", "{snapshot}");
            }
        }
    }
}

#[tokio::test]
async fn relay_apply_preflight_rejects_missing_session_resource_and_group_before_writing() {
    for kind in ["session", "resource", "group"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("router.yaml"),
            include_str!("../config.example.yaml"),
        )
        .unwrap();
        let path = relay_fixture(dir.path());
        let session = if kind == "session" {
            json!({})
        } else {
            json!({"cookie":"local=session"})
        };
        let resources = if kind == "resource" {
            json!([])
        } else {
            json!([{"id":"newapi-1","name":"Primary","enabled":true,"group_id":"7"}])
        };
        fs::write(
            &path,
            json!({
                "version":3,
                "stations":[{"id":"s","type":"newapi","origin":origin}],
                "accounts":[{
                    "id":"a","station_id":"s","label":"Fixture","type":"newapi",
                    "session":session,
                    "login_status":if kind == "session" {"signed_out"} else {"signed_in"},
                    "groups":if kind == "group" {json!([])} else {json!([{"id":"7","name":"Group"}])},
                    "resources":resources
                }]
            })
            .to_string(),
        )
        .unwrap();
        let operation = match kind {
            "session" => json!({
                "id":"op-session","account_id":"a","station_id":"s",
                "kind":"api_key_create","state":"staged",
                "resource_id":"pending-session",
                "changes":{"name":"Needs session","group_id":"7"},
                "known_resource_ids":["newapi-1"]
            }),
            "resource" => json!({
                "id":"op-resource","account_id":"a","station_id":"s",
                "kind":"api_key_update","state":"staged",
                "resource_id":"newapi-99","changes":{"name":"Moved"},
                "known_resource_ids":[]
            }),
            _ => json!({
                "id":"op-group","account_id":"a","station_id":"s",
                "kind":"api_key_set_group","state":"staged",
                "resource_id":"newapi-1","changes":{"group_id":"99"},
                "known_resource_ids":[]
            }),
        };
        let journal = dir.path().join("relay-apply-operations.json");
        fs::write(
            &journal,
            json!({"version":1,"operations":[operation]}).to_string(),
        )
        .unwrap();
        let journal_before = fs::read(&journal).unwrap();
        let disk_before = fs::read(&path).unwrap();
        let s = Server::launch(dir);
        let cookie = s.login_cookie().await;
        let applied = s
            .ipc(
                &cookie,
                "apply",
                json!({"revision":0,"domain":"relay_accounts"}),
            )
            .await;
        assert_eq!(applied["ok"], false, "{kind}: {applied}");
        assert_eq!(
            applied["error"]["code"], "relay_preflight_failed",
            "{kind}: {applied}"
        );
        assert_eq!(
            applied["error"]["message"], "Fix the validation errors",
            "{kind}: {applied}"
        );
        assert_eq!(fs::read(&journal).unwrap(), journal_before, "{kind}");
        assert_eq!(fs::read(&path).unwrap(), disk_before, "{kind}");
        let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
        assert_eq!(
            snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["pending_operation_count"],
            1,
            "{kind}: {snapshot}"
        );
    }
}

#[tokio::test]
async fn relay_post_boundary_disk_conflict_and_io_failure_return_partial_envelopes() {
    use axum::{
        Json, Router,
        http::{Method, Uri},
        response::IntoResponse,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    for mode in ["conflict", "io"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let s = Server::start(include_str!("../config.example.yaml"));
        let cookie = s.login_cookie().await;
        let path = relay_fixture(s.dir.path());
        let journal = s.dir.path().join("relay-apply-operations.json");
        let runtime_dir = path.parent().unwrap().to_path_buf();
        let original_permissions = fs::metadata(&runtime_dir).unwrap().permissions();
        fs::write(
            &path,
            json!({
                "version":3,
                "stations":[{"id":"s","type":"newapi","origin":origin}],
                "accounts":[{
                    "id":"a","station_id":"s","label":"Fixture","type":"newapi",
                    "session":{"cookie":"local=session"},"login_status":"signed_in",
                    "groups":[{"id":"7","name":"Group"}],
                    "resources":[{"id":"newapi-7","name":"Primary","enabled":true,"group_id":"7"}]
                }]
            })
            .to_string(),
        )
        .unwrap();
        let disk_before = fs::read(&path).unwrap();
        let sentinel = json!({
            "version":3,"stations":[],"accounts":[],"pending_credential_cleanups":[]
        })
        .to_string();
        let route_sentinel = sentinel.clone();
        let rows = Arc::new(Mutex::new(vec![json!({
            "id":7,"name":"Primary","status":1,"group":"7","key":"key-7"
        })]));
        let shared = rows.clone();
        let route_path = path.clone();
        let route_dir = runtime_dir.clone();
        let router = Router::new().fallback(move |method: Method, uri: Uri, body: String| {
            let shared = shared.clone();
            let route_path = route_path.clone();
            let route_dir = route_dir.clone();
            let sentinel = route_sentinel.clone();
            async move {
                match (method.as_str(), uri.path()) {
                    ("GET", "/api/token/") => {
                        let rows = shared.lock().unwrap().clone();
                        Json(json!({"code":0,"success":true,"data":{"items":rows}})).into_response()
                    }
                    ("GET", "/api/token/7") => {
                        let row = shared.lock().unwrap()[0].clone();
                        Json(json!({"code":0,"success":true,"data":row})).into_response()
                    }
                    ("PUT", "/api/token/") => {
                        let sent: Value = serde_json::from_str(&body).unwrap();
                        {
                            let mut rows = shared.lock().unwrap();
                            rows[0]["name"] = sent["name"].clone();
                            rows[0]["group"] = sent["group"].clone();
                        }
                        if mode == "conflict" {
                            fs::write(&route_path, &sentinel).unwrap();
                        }
                        Json(json!({"code":0,"success":true,"data":{}})).into_response()
                    }
                    ("POST", "/api/token/7/key") => {
                        if mode == "io" {
                            fs::set_permissions(&route_dir, fs::Permissions::from_mode(0o555))
                                .unwrap();
                        }
                        Json(json!({"code":0,"success":true,"data":{"key":"local-key"}}))
                            .into_response()
                    }
                    ("GET", "/v1/models") => {
                        Json(json!({"data":[{"id":"group-model"}]})).into_response()
                    }
                    _ => panic!("unexpected fixture request {method} {uri}"),
                }
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let staged = s
            .ipc(
                &cookie,
                "dispatch",
                json!({"revision":0,"action":{
                    "domain":"relay_accounts","type":"api_key_update",
                    "payload":{"account_id":"a","resource_id":"newapi-7","name":"Renamed"}
                }
                }),
            )
            .await;
        assert_eq!(staged["ok"], true, "{staged}");
        let revision = staged["result"]["revision"].as_u64().unwrap();
        let applied = s
            .ipc(
                &cookie,
                "apply",
                json!({"revision":revision,"domain":"relay_accounts"}),
            )
            .await;
        fs::set_permissions(&runtime_dir, original_permissions).unwrap();
        assert_eq!(applied["ok"], true, "{mode}: {applied}");
        assert_eq!(applied["result"]["status"], "partial", "{mode}: {applied}");
        assert_eq!(applied["result"]["applied"], false, "{mode}: {applied}");
        assert_eq!(
            applied["result"]["completed_operations"], 0,
            "{mode}: {applied}"
        );
        assert_eq!(
            applied["result"]["pending_operations"], 1,
            "{mode}: {applied}"
        );
        assert_eq!(applied["result"]["domains"], json!([]), "{mode}: {applied}");
        assert_eq!(
            applied["result"]["issues"],
            json!([{
                "code":"relay_apply",
                "message":"Relay synchronization has work that still needs attention."
            }]),
            "{mode}: {applied}"
        );
        assert_eq!(
            applied["result"]["revision"],
            revision + 1,
            "{mode}: {applied}"
        );
        let disk = fs::read(&path).unwrap();
        if mode == "conflict" {
            assert_eq!(disk, sentinel.as_bytes());
        } else {
            assert_eq!(disk, disk_before);
        }
        let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        let operation = &saved["operations"][0];
        assert_eq!(operation["state"], "local_pending", "{mode}: {saved}");
        assert!(
            operation
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .is_empty()
        );
        assert!(operation.get("sends").is_none(), "{mode}: {saved}");
        let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
        let account = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
        assert_eq!(account["pending_operation_count"], 1, "{mode}: {snapshot}");
        assert_eq!(
            account["resources"][0]["name"], "Renamed",
            "{mode}: {snapshot}"
        );
        task.abort();
    }
}
#[tokio::test]
async fn relay_linked_import_is_staged_and_binds_only_selected_key() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Uri},
        response::IntoResponse,
    };
    for kind in ["newapi", "sub2api"] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let router=Router::new().fallback(move|uri:Uri,h:HeaderMap,body:String|{let tx=tx.clone();async move{
            if uri.path()=="/v1/chat/completions"{
                tx.send((h,serde_json::from_str::<Value>(&body).unwrap())).unwrap();
                return Json(json!({"id":"test","choices":[{"index":0,"message":{"role":"assistant","content":"linked response"},"finish_reason":"stop"}]})).into_response()
            }
            assert_eq!(h["cookie"],"station=local");
            let data=match uri.path(){
                "/api/token/"=>json!({"items":[{"id":1,"group":"7","status":1},{"id":2,"group":"7","status":1}]}),
                "/api/token/2/key"=>json!({"key":"selected-secret"}),
                "/api/v1/keys"=>json!([{"id":1,"key":"skip-secret","group_id":7,"status":"active"},{"id":2,"key":"sk-selected-secret","group_id":7,"status":"active"}]),
                _=>panic!("unexpected path {uri}")};Json(json!({"data":data})).into_response()
        }});
        let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        let raw = include_str!("../config.example.yaml");
        let rid = format!("{kind}-2");
        let relay = json!({"version":3,"stations":[{"id":"station","type":kind,"origin":origin}],"accounts":[{"id":"a","type":kind,"label":"Example","station_id":"station","session":{"cookie":"station=local"},"resources":[{"id":rid,"name":"Key","enabled":true,"models":["Vendor/TitleCase"],"group_name":"Group","group_id":"7"}]}]});
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("router.yaml"), raw).unwrap();
        fs::write(relay_fixture(dir.path()), relay.to_string()).unwrap();
        let s = Server::launch(dir);
        let c = s.login_cookie().await;
        let import = |revision, resource_ids: Value| {
            s.http
                .post(format!("{}/ipc/host/relay/import", s.base))
                .header("cookie", &c)
                .json(&json!({"account_id":"a","revision":revision,"resource_ids":resource_ids}))
                .send()
        };
        assert_eq!(import(0, json!([rid, rid])).await.unwrap().status(), 400);
        assert_eq!(
            import(0, json!([rid, "missing"])).await.unwrap().status(),
            400
        );
        for rev in 0..2 {
            let reply = import(rev, json!([rid]))
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            assert_eq!(
                reply,
                json!({"protocol_version":1,"revision":rev+1,"imported":true,"import_mode":"linked","resource_count":1,"model_count":1})
            );
            let snap = s.ipc(&c, "snapshot", json!({})).await;
            let p = &snap["result"]["snapshot"]["domains"]["providers_models"]["providers"][1];
            assert_eq!(p["model_count"], 1);
            assert_eq!(p["key_states"][0]["source"]["resource_id"], rid);
            assert_eq!(p["key_states"][0]["name"], "Example / Group / Key");
            assert!(!snap.to_string().contains("selected-secret"));
            assert!(!s.catalog().await.to_string().contains("vendor/titlecase"));
            assert_eq!(
                fs::read_to_string(s.dir.path().join("router.yaml")).unwrap(),
                raw
            );
        }
        let applied = s
            .ipc(
                &c,
                "apply",
                json!({"domain":"providers_models","revision":2}),
            )
            .await;
        assert_eq!(applied["ok"], true, "{applied}");
        assert!(s.catalog().await.to_string().contains("vendor/titlecase"));
        let ans = s
            .http
            .post(format!("{}/v1/chat/completions", s.base))
            .bearer_auth("sk-young-router")
            .json(
                &json!({"model":"vendor/titlecase","messages":[{"role":"user","content":"test"}]}),
            )
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(
            ans["choices"][0]["message"]["content"], "linked response",
            "{ans}"
        );
        let (headers, req) = rx.try_recv().unwrap();
        assert_eq!(headers["authorization"], "Bearer sk-selected-secret");
        assert!(!headers.contains_key("cookie"));
        assert_eq!(req["model"], "Vendor/TitleCase");
        for revision in [3, 4] {
            let independent=s.http.post(format!("{}/ipc/host/relay/import",s.base)).header("cookie",&c).json(&json!({"revision":revision,"mode":"independent","resource_ids":[rid],"account_id":"a"})).send().await.unwrap().json::<Value>().await.unwrap();
            assert_eq!(independent["import_mode"], "independent", "{independent}");
            let snap = s.ipc(&c, "snapshot", json!({})).await;
            let copy = &snap["result"]["snapshot"]["domains"]["providers_models"]["providers"][2];
            assert_eq!(copy["id"], "relay-a");
            assert_eq!(copy["model_count"], 1);
            assert_eq!(
                copy["key_states"][0]["source"],
                json!({"kind":"independent"})
            );
            assert_eq!(
                copy["models"][0]["upstream_url_surface"],
                "openai/responses"
            );
            assert_eq!(copy["models"][0]["model_name"], "vendor/titlecase");
            assert!(!snap.to_string().contains("sk-selected-secret"));
        }
        task.abort();
    }
}
#[tokio::test]
async fn relay_login_and_native_restore_keep_only_authorized_secrets() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    for kind in ["newapi", "sub2api"] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let router=Router::new().fallback(move|uri:Uri,h:HeaderMap,body:String|{let count=count.clone();async move{
            if uri.path().ends_with("/login"){
                count.fetch_add(1,SeqCst);
                let v:Value=serde_json::from_str(&body).unwrap();
                assert_eq!(uri.path(),if kind=="newapi"{"/api/user/login"}else{"/api/v1/auth/login"});
                assert_eq!(v[if kind=="newapi"{"username"}else{"email"}],"fixture@example.test");
                if v["password"]=="limit"{return (StatusCode::CONFLICT,Json(json!({"code":"AUTH_SESSION_LIMIT"}))).into_response()}
                assert_eq!(v["password"],"test-secret");assert!(!h.contains_key("cookie"));assert!(!h.contains_key("authorization"));
                return ([("set-cookie","station=issued; HttpOnly")],Json(json!({"success":true,"data":{"user":{"id":77,"email":"fixture@example.test"},"access_token":"fixture-access"}}))).into_response()
            }
            assert!(matches!(uri.path(),"/api/user/self"|"/api/v1/auth/me"));
            if h["cookie"]=="station=unknown"{return Json(json!({"data":{}})).into_response()}
            assert_eq!(h["cookie"],"station=restored");Json(json!({"data":{"id":77}})).into_response()
        }});
        let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        let s = Server::start(include_str!("../config.example.yaml"));
        let cookie = s.login_cookie().await;
        let file = relay_fixture(s.dir.path());
        let post = |op: &str| s.http.post(format!("{}/ipc/host/relay/{op}", s.base));
        let mut p = json!({"account_id":"a","type":kind,"origin":origin,"label":"Fixture","username":"fixture@example.test","password":"limit","pending_account":true});
        assert_eq!(post("login").json(&p).send().await.unwrap().status(), 401);
        let denied = post("login")
            .header("cookie", &cookie)
            .json(&p)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(denied["error"]["code"], "relay_session_limit");
        assert!(!file.exists());
        p["password"] = "test-secret".into();
        let ok = post("login")
            .header("cookie", &cookie)
            .json(&p)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(
            ok,
            json!({"protocol_version":1,"login_status":"signed_in","username":"fixture@example.test","revision":1})
        );
        let saved = || serde_json::from_str::<Value>(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved()["accounts"][0]["user_id"], "77");
        assert_eq!(
            saved()["accounts"][0]["session"]["cookie"],
            "station=issued"
        );
        assert_eq!(saved()["accounts"][0]["password"], "");
        for keep in [true, false] {
            let r = post("remember")
                .header("cookie", &cookie)
                .json(&json!({"account_id":"a","remember":keep}))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            assert_eq!(r["password_saved"], keep);
            assert_eq!(
                saved()["accounts"][0]["password"],
                if keep { "test-secret" } else { "" }
            );
            assert_eq!(
                saved()["accounts"][0]["session"]["access_token"],
                "fixture-access"
            );
        }
        let mut disk = saved();
        disk["accounts"][0]["resources"] = json!([{
            "id":"key","name":"Existing","api_name":"Existing","api_base":"",
            "key_hint":"","enabled":true,"models":[],"models_observed_at":"",
            "models_group_id":"","group_id":"","group_name":""
        }]);
        disk["accounts"][0]["balance"] = 6.into();
        fs::write(&file, disk.to_string()).unwrap();
        let desc: Value =
            serde_json::from_slice(&fs::read(s.dir.path().join("endpoint.json")).unwrap()).unwrap();
        let native = s
            .http
            .post(format!("{}/ipc/hello", s.base))
            .bearer_auth(desc["bootstrap_token"].as_str().unwrap())
            .send()
            .await
            .unwrap()
            .headers()["x-litellm-core-session"]
            .to_str()
            .unwrap()
            .to_owned();
        let restore = json!({"account_id":"a","type":kind,"origin":origin,"label":"Fixture","login_status":"signed_in","username":"fixture@example.test","cookie":"station=restored","quota":812});
        assert_eq!(
            post("restore")
                .header("cookie", &cookie)
                .json(&restore)
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
        assert_eq!(saved(), disk);
        assert_eq!(
            post("restore")
                .bearer_auth(&native)
                .json(&restore)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        let next = saved();
        assert_eq!(
            next["accounts"][0]["resources"],
            disk["accounts"][0]["resources"]
        );
        assert_eq!(next["accounts"][0]["balance"], 6.0);
        assert_eq!(next["accounts"][0]["session"]["cookie"], "station=restored");
        let unknown = json!({"account_id":"a","type":kind,"origin":origin,"label":"Fixture","login_status":"unknown"});
        let after = post("restore")
            .bearer_auth(&native)
            .json(&unknown)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(after["login_status"], "signed_in");
        assert_eq!(after["revision"], 3);
        // The desktop's Retry sign-in sends the refused stamp with the same
        // restore operation; it must be accepted as a restore, not rejected as
        // an unknown field.
        let mut retry = unknown.clone();
        retry["retry_limit_at"] = "2026-01-01T00:00:00Z".into();
        let retried = post("restore")
            .bearer_auth(&native)
            .json(&retry)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(retried["login_status"], "signed_in");
        let mut unconfirmed = saved();
        unconfirmed["accounts"][0]["login_status"] = "expired".into();
        unconfirmed["accounts"][0]["session"]["cookie"] = "station=unknown".into();
        fs::write(&file, unconfirmed.to_string()).unwrap();
        let answer = post("restore")
            .bearer_auth(&native)
            .json(&unknown)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(answer["login_status"], "expired");
        assert_eq!(answer["revision"], 3);
        assert_eq!(saved(), unconfirmed);
        assert_eq!(
            post("restore")
                .header("cookie", &cookie)
                .header("authorization", "Basic invalid")
                .json(&restore)
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
        let snap = s.ipc(&cookie, "snapshot", json!({})).await.to_string();
        assert!(
            !snap.contains("station=restored")
                && !snap.contains("fixture-access")
                && !snap.contains("test-secret")
        );
        assert_eq!(calls.load(SeqCst), 2);
        task.abort();
    }
}
#[tokio::test]
async fn relay_rotation_is_serialized_and_saved_before_resource_retry() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    for mode in [
        "newapi",
        "sub2api",
        "body",
        "retry_failed",
        "rejected",
        "permission",
        "busy",
        "bad_header",
        "healthy",
    ] {
        let new = mode == "newapi";
        let kind = if new { "newapi" } else { "sub2api" };
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let jar = match mode {
            "newapi" => "new_api_refresh=previous",
            "body" => "",
            _ => "sub2_csrf=csrf; sub2_refresh=previous",
        };
        let router=Router::new().fallback(move|method:Method,uri:Uri,h:HeaderMap,body:String|{
            let calls=observed.clone();async move{
            let path=uri.path();
            if path.ends_with("/refresh"){
                calls.fetch_add(1,SeqCst);
                assert_eq!(method,Method::POST);
                assert!(!h.contains_key("authorization"));
                if new {assert_eq!(path,"/api/user/auth/refresh");assert_eq!(h["new-api-user"],"7");assert!(body.is_empty());}
                else{assert_eq!(path,"/api/v1/auth/refresh");assert_eq!(h["x-user-ui-request"],"1");
                    if mode=="body"{assert_eq!(body,r#"{"refresh_token":"old-refresh"}"#);}
                    else{assert_eq!(body,"{}");assert_eq!(h["x-csrf-token"],"csrf");assert_eq!(h["origin"],format!("http://{addr}"));assert_eq!(h["referer"],format!("http://{addr}/"));}}
                if mode!="body"{assert_eq!(h["cookie"],jar);}
                if mode=="rejected"{return StatusCode::UNAUTHORIZED.into_response()}
                let set=if new{"new_api_refresh=next; HttpOnly"}else{"sub2_refresh=next; Path=/"};
                return ([("set-cookie",set)],Json(json!({"success":true,"data":{"access_token":"next-access","refresh_token":"next-refresh"}}))).into_response()
            }
            if h.get("authorization").is_some_and(|v|v=="Bearer old-access"){
                if path.ends_with("/me"){
                    match mode{
                        "permission"=>return StatusCode::FORBIDDEN.into_response(),
                        "busy"=>return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        "healthy"=>return Json(json!({"id":7})).into_response(),
                        "bad_header"=>return (StatusCode::UNAUTHORIZED,Json(json!({"message":"missing New-Api-User"}))).into_response(),_=>()
                    }
                }
                return StatusCode::UNAUTHORIZED.into_response()
            }
            if path=="/api/status"{return Json(json!({"quota_per_unit":10})).into_response()}
            assert_eq!(h["authorization"],"Bearer next-access");
            assert!(h["cookie"].to_str().unwrap().contains("refresh=next"));
            if mode=="retry_failed"{return StatusCode::SERVICE_UNAVAILABLE.into_response()}
            Json(match path{"/api/user/self"=>json!({"quota":10}),"/api/v1/user/profile"=>json!({"balance":1}),_=>json!([])}).into_response()
        }});
        let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        let s = Server::start(include_str!("../config.example.yaml"));
        let file = relay_fixture(s.dir.path());
        let raw=json!({"version":3,"stations":[{"id":"site","type":kind,"origin":format!("http://{addr}")}],"accounts":[{"id":"test","station_id":"site","label":"Fixture","type":kind,"user_id":"7","session":{"cookie":jar,"access_token":"old-access","refresh_token":"old-refresh"}}]}).to_string();
        fs::write(&file, &raw).unwrap();
        let cookie = s.login_cookie().await;
        let read = |revision| {
            s.http
                .post(format!("{}/ipc/host/relay/resources", s.base))
                .header("cookie", &cookie)
                .json(&json!({"account_id":"test","revision":revision}))
                .send()
        };
        if matches!(mode, "newapi" | "sub2api" | "body") {
            let (a, b) = tokio::join!(read(0), read(0));
            let mut statuses = [a.unwrap().status().as_u16(), b.unwrap().status().as_u16()];
            statuses.sort();
            assert_eq!(statuses, [200, 400], "{mode}");
            assert_eq!(read(1).await.unwrap().status(), 200);
        } else {
            assert_eq!(read(0).await.unwrap().status(), 400);
        }
        let saved = fs::read_to_string(file).unwrap();
        let exchanged = matches!(mode, "newapi" | "sub2api" | "body" | "retry_failed");
        assert_eq!(
            calls.load(SeqCst),
            usize::from(exchanged || mode == "rejected"),
            "{mode}"
        );
        if exchanged {
            let a = &serde_json::from_str::<Value>(&saved).unwrap()["accounts"][0];
            assert_eq!(a["session"]["refresh_token"], "next-refresh");
            assert_eq!(a["session"]["access_token"], "next-access");
            assert!(a["session_issued_at"].is_string());
            let snap = s.ipc(&cookie, "snapshot", json!({})).await.to_string();
            assert!(!snap.contains("next-") && !snap.contains("refresh=next"));
        } else {
            assert_eq!(saved, raw)
        }
        task.abort();
    }
}
#[tokio::test]
async fn unconfirmed_auto_login_is_not_repeated_after_restart() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let posts = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::new(AtomicBool::new(false));
    let hits = posts.clone();
    let active = accepted.clone();
    let router = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let hits = hits.clone();
        let active = active.clone();
        async move {
            if uri.path() == "/api/v1/auth/login" {
                hits.fetch_add(1, SeqCst);
                return Json(
                    json!({"data":{"user":{"id":7,"username":"demo"},"access_token":"fresh"}}),
                )
                .into_response();
            }
            if active.load(SeqCst)
                && headers
                    .get("authorization")
                    .is_some_and(|v| v == "Bearer fresh")
            {
                return Json(match uri.path() {
                    "/api/v1/auth/me" => json!({"id":7}),
                    "/api/v1/user/profile" => json!({"balance":8}),
                    _ => json!([]),
                })
                .into_response();
            }
            StatusCode::UNAUTHORIZED.into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut server = Server::start(include_str!("../config.example.yaml"));
    let file = relay_fixture(server.dir.path());
    let doc = json!({"version":3,"stations":[{"id":"s","origin":origin,"type":"sub2api"}],"accounts":[{"id":"a","station_id":"s","label":"Fixture","type":"sub2api","username":"demo","user_id":7,"remember_password":true,"password":"fixture","session":{"access_token":"expired"}}]});
    fs::write(&file, doc.to_string()).unwrap();
    async fn refresh(s: &Server) -> Value {
        s.http
            .post(format!("{}/ipc/host/relay/resources", s.base))
            .header("cookie", s.login_cookie().await)
            .json(&json!({"account_id":"a","revision":0}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    assert_eq!(
        refresh(&server).await["error"]["code"],
        "relay_session_rejected"
    );
    let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved["accounts"][0]["auto_login_unconfirmed"], true);
    assert_eq!(saved["accounts"][0]["session"]["access_token"], "fresh");
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    let server = Server::launch(dir);
    assert_eq!(
        refresh(&server).await["error"]["code"],
        "relay_session_rejected"
    );
    assert_eq!(posts.load(SeqCst), 1);
    accepted.store(true, SeqCst);
    let result = refresh(&server).await;
    assert_eq!(result["resource_status"], "ready", "{result}");
    assert_eq!(posts.load(SeqCst), 1);
    let saved: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(saved["accounts"][0]["auto_login_unconfirmed"], false);
    assert_eq!(saved["accounts"][0]["session"]["access_token"], "fresh");
    assert_eq!(saved["accounts"][0]["balance"].as_f64(), Some(8.0));
    task.abort();
}
#[tokio::test]
async fn local_relay_session_limit_survives_restart_and_clears_on_success() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let posts = Arc::new(AtomicUsize::new(0));
    let hits = posts.clone();
    let router = Router::new().fallback(move |uri: Uri, headers: axum::http::HeaderMap| {
        let hits = hits.clone();
        async move {
            if uri.path() == "/api/v1/auth/login" {
                let n = hits.fetch_add(1, SeqCst);
                if n == 1 {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                if n == 0 {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({"code":"AUTH_SESSION_LIMIT"})),
                    )
                        .into_response();
                }
                return Json(
                    json!({"data":{"user":{"id":7,"username":"demo"},"access_token":"fresh"}}),
                )
                .into_response();
            }
            if headers
                .get("authorization")
                .is_some_and(|v| v == "Bearer fresh")
            {
                return Json(match uri.path() {
                    "/api/v1/auth/me" => json!({"id":7}),
                    "/api/v1/user/profile" => json!({"balance":8}),
                    _ => json!([]),
                })
                .into_response();
            }
            StatusCode::UNAUTHORIZED.into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut server = Server::start(include_str!("../config.example.yaml"));
    let file = relay_fixture(server.dir.path());
    let doc = json!({"version":3,"stations":[{"id":"s","origin":origin,"type":"sub2api"}],"accounts":[{"id":"a","station_id":"s","label":"Fixture","type":"sub2api","username":"demo","user_id":7,"remember_password":true,"password":"fixture","session":{"access_token":"expired"}}]});
    fs::write(&file, doc.to_string()).unwrap();
    async fn refresh(s: &Server) -> Value {
        let cookie = s.login_cookie().await;
        let snap = s.ipc(&cookie, "snapshot", json!({})).await;
        let revision = &snap["result"]["snapshot"]["revision"];
        s.http
            .post(format!("{}/ipc/host/relay/resources", s.base))
            .header("cookie", cookie)
            .json(&json!({"account_id":"a","revision":revision}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    assert_eq!(
        refresh(&server).await["error"]["code"],
        "relay_session_limit"
    );
    let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert!(saved["accounts"][0]["session_limit_at"].is_string());
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    let server = Server::launch(dir);
    assert_eq!(
        refresh(&server).await["error"]["code"],
        "relay_session_limit"
    );
    assert_eq!(posts.load(SeqCst), 1);
    server
        .apply_runtime_setting("YOUNG_ROUTER_RELAY_SESSION_RECHECK_SECONDS", "12.5")
        .await;
    let snap = server
        .ipc(&server.login_cookie().await, "snapshot", json!({}))
        .await;
    assert_eq!(
        snap["result"]["snapshot"]["domains"]["relay_accounts"]["session_recheck_seconds"],
        12.5
    );
    server
        .apply_runtime_setting("YOUNG_ROUTER_RELAY_SESSION_LIMIT_BACKOFF_SECONDS", "0")
        .await;
    assert_eq!(
        refresh(&server).await["error"]["code"],
        "relay_session_limit"
    );
    assert_eq!(posts.load(SeqCst), 1);
    server
        .apply_runtime_setting("YOUNG_ROUTER_RELAY_LOGIN_BACKOFF_SECONDS", "0")
        .await;
    assert_eq!(
        refresh(&server).await["error"]["code"],
        "relay_login_rejected"
    );
    server
        .apply_runtime_setting("YOUNG_ROUTER_RELAY_LOGIN_BACKOFF_SECONDS", "60")
        .await;
    let mut saved = saved;
    saved["accounts"][0]["session_limit_at"] = "2020-01-01T00:00:00Z".into();
    fs::write(&file, saved.to_string()).unwrap();
    assert_eq!(
        refresh(&server).await["error"]["code"],
        "relay_login_backoff"
    );
    assert_eq!(posts.load(SeqCst), 2);
    server
        .apply_runtime_setting("YOUNG_ROUTER_RELAY_LOGIN_BACKOFF_SECONDS", "0")
        .await;
    let result = refresh(&server).await;
    assert_eq!(result["resource_status"], "ready", "{result}");
    assert_eq!(posts.load(SeqCst), 3);
    let saved: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(saved["accounts"][0]["session_limit_at"], "");
    assert_eq!(saved["accounts"][0]["session"]["access_token"], "fresh");
    task.abort();
}
#[tokio::test]
async fn shared_recovery_serializes_two_cores_and_survives_restart() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct Dav {
        held: bool,
        unsupported: bool,
        claim: String,
        bundle: String,
        refresh: usize,
        passwords: usize,
        releases: usize,
    }
    let state = Arc::new(Mutex::new(Dav::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let entered = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let (shared, start, finish) = (state.clone(), entered.clone(), resume.clone());
    let router = Router::new().fallback(move |m: Method, u: Uri, h: HeaderMap, body: String| {
        let (shared, start, finish) = (shared.clone(), start.clone(), finish.clone());
        async move {
            if u.path() == "/api/v1/auth/login" {
                shared.lock().unwrap().passwords += 1;
                start.notify_one();
                finish.notified().await;
                return Json(
                    json!({"data":{"access_token":"renewed","user":{"id":7,"username":"demo"}}}),
                )
                .into_response();
            }
            let mut d = shared.lock().unwrap();
            if u.path() == "/api/v1/auth/refresh" {
                d.refresh += 1;
                return StatusCode::UNAUTHORIZED.into_response();
            }
            if u.path().starts_with("/api/") {
                if !h
                    .get("authorization")
                    .is_some_and(|s| s == "Bearer renewed")
                {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                return Json(match u.path() {
                    "/api/v1/auth/me" => json!({"id":7}),
                    "/api/v1/user/profile" => json!({"balance":5}),
                    _ => json!([]),
                })
                .into_response();
            }
            if u.path() == "/config.json" {
                if m == Method::PUT {
                    assert_eq!(h["if-none-match"], "*");
                    d.bundle = body;
                    return StatusCode::CREATED.into_response();
                }
                if d.bundle.is_empty() {
                    return StatusCode::NOT_FOUND.into_response();
                }
                return ([("etag", "\"1\"")], d.bundle.clone()).into_response();
            }
            if m.as_str() == "PROPFIND" && u.path() == "/" {
                assert_eq!(h["depth"], "1");
                return (
                    StatusCode::MULTI_STATUS,
                    r#"<d:multistatus xmlns:d="DAV:"/>"#,
                )
                    .into_response();
            }
            if u.path().starts_with("/.young-router-login-probe-") {
                return StatusCode::METHOD_NOT_ALLOWED.into_response();
            }
            assert!(u.path().starts_with("/.young-router-login-"));
            assert_eq!(h["authorization"], "Basic dTpw");
            match m.as_str() {
                "LOCK" if d.unsupported => StatusCode::METHOD_NOT_ALLOWED.into_response(),
                "LOCK" if d.held => StatusCode::LOCKED.into_response(),
                "LOCK" => {
                    d.held = true;
                    assert_eq!(h["depth"], "0");
                    ([("lock-token", "<urn:test>")], "").into_response()
                }
                "UNLOCK" => {
                    assert_eq!(h["lock-token"], "<urn:test>");
                    d.held = false;
                    d.releases += 1;
                    StatusCode::NO_CONTENT.into_response()
                }
                "GET" => d.claim.clone().into_response(),
                "PUT" => {
                    assert_eq!(h["if"], "(<urn:test>)");
                    d.claim = body;
                    StatusCode::NO_CONTENT.into_response()
                }
                "DELETE" => {
                    assert!(!d.bundle.is_empty());
                    assert_eq!(h["if"], "(<urn:test>)");
                    d.claim.clear();
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => panic!("unexpected request"),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let launch = || {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("router.yaml"),
            include_str!("../config.example.yaml"),
        )
        .unwrap();
        fs::create_dir_all(dir.path().join(".litellm-runtime")).unwrap();
        fs::write(
            dir.path().join(".litellm-runtime/webdav-sync.enabled"),
            "1\n",
        )
        .unwrap();
        fs::write(dir.path().join("webdav-sync.json"),json!({"url":format!("{base}/config.json"),"username":"u","password":"p","sync_interval_minutes":0}).to_string()).unwrap();
        fs::write(relay_fixture(dir.path()), json!({"version":3,"stations":[{"id":"s","origin":base,"type":"sub2api"}],"accounts":[{"id":"a","station_id":"s","label":"Fixture","username":"demo","user_id":7,"type":"sub2api","remember_password":true,"password":"fixture-pass","session":{"access_token":"expired","refresh_token":"old"}}],"pending_credential_cleanups":[]}).to_string()).unwrap();
        Server::launch(dir)
    };
    async fn refresh(s: &Server) -> Value {
        s.http
            .post(format!("{}/ipc/host/relay/resources", s.base))
            .header("cookie", s.login_cookie().await)
            .json(&json!({"account_id":"a","revision":0}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    let a = launch();
    let mut b = launch();
    state.lock().unwrap().unsupported = true;
    assert_eq!(
        refresh(&b).await["error"]["code"],
        "relay_login_coordination_unavailable"
    );
    {
        let mut d = state.lock().unwrap();
        d.unsupported = false;
        d.claim=json!({"at":chrono::Utc::now(),"state":"pending","retry_at":chrono::Utc::now().timestamp()+240}).to_string();
    }
    assert_eq!(refresh(&b).await["error"]["code"], "relay_login_waiting");
    b.child.kill().unwrap();
    b.child.wait().unwrap();
    let dir = std::mem::replace(&mut b.dir, tempfile::tempdir().unwrap());
    let b = Server::launch(dir);
    assert_eq!(refresh(&b).await["error"]["code"], "relay_login_waiting");
    {
        let mut d = state.lock().unwrap();
        assert_eq!((d.passwords, d.refresh), (0, 0));
        d.claim = json!({"at":chrono::Utc::now(),"state":"pending","retry_at":1}).to_string();
    }
    let (result, ()) = tokio::join!(
        async {
            let result = refresh(&a).await;
            assert_eq!(result["resource_status"], "ready", "{result}");
            result
        },
        async {
            tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified())
                .await
                .unwrap();
            let claim = state.lock().unwrap().claim.clone();
            assert!(!claim.contains("fixture-pass") && !claim.contains("old"));
            assert_eq!(refresh(&b).await["error"]["code"], "relay_login_waiting");
            resume.notify_one();
        }
    );
    assert_eq!(result["resource_status"], "ready", "{result}");
    let result = refresh(&b).await;
    assert_eq!(result["resource_status"], "ready", "{result}");
    for s in [&a, &b] {
        let saved: Value =
            serde_json::from_slice(&fs::read(relay_fixture(s.dir.path())).unwrap()).unwrap();
        assert_eq!(saved["accounts"][0]["session"]["access_token"], "renewed");
    }
    let d = state.lock().unwrap();
    assert!(!d.held && !d.claim.is_empty());
    assert_eq!((d.refresh, d.passwords, d.releases), (1, 1, 3));
    task.abort();
}

#[tokio::test]
async fn conditional_relay_lease_requires_enforced_preconditions() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};
    for mode in [
        "strict",
        "publish-race",
        "move",
        "broken-move",
        "nonexclusive",
        "unlocked",
        "mixed",
        "recorded",
        "replaced",
        "ignore-create",
        "ignore-update",
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let objects = Arc::new(Mutex::new(std::collections::HashMap::<
            String,
            (String, usize),
        >::new()));
        let seen = objects.clone();
        let posts = Arc::new(Mutex::new(0));
        let calls = posts.clone();
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempted = writes.clone();
        let router =
            Router::new().fallback(move |uri: Uri, m: Method, h: HeaderMap, body: String| {
                let seen = seen.clone();
                let calls = calls.clone();
                let attempted = attempted.clone();
                async move {
                    let path = uri.path();
                    let mut files = seen.lock().unwrap();
                    if path == "/api/v1/auth/refresh" {
                        *calls.lock().unwrap() += 1;
                        assert!(files.iter().any(|(k, (v, _))| k.ends_with(".claim.json")
                            && v.contains("pending")
                            && !v.contains("fixture-secret")));
                        return Json(
                            json!({"data":{"access_token":"valid","refresh_token":"rotated"}}),
                        )
                        .into_response();
                    }
                    if path.starts_with("/api/") {
                        if h.get("authorization").is_some_and(|v| v == "Bearer valid") {
                            return Json(match path {
                                "/api/v1/user/profile" => json!({"balance":11}),
                                _ => json!([]),
                            })
                            .into_response();
                        }
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    if m.as_str() == "PROPFIND" && path == "/" {
                        assert_eq!(h["depth"], "1");
                        return (
                            StatusCode::MULTI_STATUS,
                            r#"<d:multistatus xmlns:d="DAV:"/>"#,
                        )
                            .into_response();
                    }
                    if m == Method::DELETE
                        && path.starts_with("/.young-router-login-")
                        && !path.ends_with(".claim.json")
                        && !path.contains("-probe-")
                        && !matches!(mode, "move" | "broken-move")
                    {
                        assert!(h.contains_key("if-match"));
                        assert_ne!(mode, "recorded");
                        if mode == "replaced" {
                            files.insert(path.to_owned(), ("replacement".into(), 2));
                        }
                    }
                    let tag = files.get(path).map(|(_, v)| format!("\"{v}\""));
                    if h.contains_key("if-none-match") && tag.is_some() && mode != "ignore-create" {
                        return StatusCode::PRECONDITION_FAILED.into_response();
                    }
                    if let Some(expected) = h.get("if-match")
                        && expected.to_str().ok() != tag.as_deref()
                        && mode != "ignore-update"
                    {
                        return StatusCode::PRECONDITION_FAILED.into_response();
                    }
                    match m.as_str() {
                        "LOCK"
                            if matches!(
                                mode,
                                "nonexclusive" | "unlocked" | "mixed" | "recorded" | "replaced"
                            ) =>
                        {
                            files.entry(path.to_owned()).or_insert_with(|| {
                                (
                                    if mode == "unlocked" {
                                        json!({"unlocked":true}).to_string()
                                    } else if mode == "mixed" {
                                        json!({"unlocked":true,"state":"pending"}).to_string()
                                    } else if mode == "recorded" {
                                        "pending-record".into()
                                    } else {
                                        String::new()
                                    },
                                    1,
                                )
                            });
                            let n = files.len() + 1;
                            let token = format!("<urn:fixture:{n}>");
                            files.insert(token.clone(), (String::new(), n));
                            ([("lock-token", token)], "").into_response()
                        }
                        "UNLOCK"
                            if matches!(
                                mode,
                                "nonexclusive" | "unlocked" | "mixed" | "recorded" | "replaced"
                            ) =>
                        {
                            let token = h["lock-token"].to_str().unwrap();
                            assert!(files.remove(token).is_some());
                            StatusCode::NO_CONTENT.into_response()
                        }
                        "LOCK" => StatusCode::METHOD_NOT_ALLOWED.into_response(),
                        "MOVE" => {
                            assert_eq!(h["overwrite"], "F");
                            let target = reqwest::Url::parse(h["destination"].to_str().unwrap())
                                .unwrap()
                                .path()
                                .to_string();
                            if mode == "move" && files.contains_key(&target) {
                                return StatusCode::PRECONDITION_FAILED.into_response();
                            }
                            let data = files.remove(path).unwrap();
                            files.insert(target, data);
                            StatusCode::CREATED.into_response()
                        }
                        "GET" => {
                            if let Some((data, _)) = files.get(path) {
                                if matches!(mode, "move" | "broken-move")
                                    && !path.ends_with(".claim.json")
                                {
                                    return data.clone().into_response();
                                }
                                ([("etag", tag.unwrap())], data.clone()).into_response()
                            } else {
                                StatusCode::NOT_FOUND.into_response()
                            }
                        }
                        "PUT" => {
                            if mode == "publish-race" && path == "/config.json" {
                                let n = attempted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                if n == 0 {
                                    assert_eq!(h["if-none-match"], "*");
                                    files.insert(path.into(), (body, 1));
                                    return StatusCode::PRECONDITION_FAILED.into_response();
                                }
                                assert_eq!(h["if-match"], "\"1\"");
                            }
                            let version = files.get(path).map_or(1, |(_, v)| v + 1);
                            files.insert(path.into(), (body, version));
                            if version == 1 {
                                StatusCode::CREATED.into_response()
                            } else {
                                StatusCode::NO_CONTENT.into_response()
                            }
                        }
                        "DELETE" => {
                            if path.ends_with(".claim.json") {
                                assert!(files.contains_key("/config.json"));
                                assert!(h.contains_key("if-match"));
                            }
                            files.remove(path);
                            StatusCode::NO_CONTENT.into_response()
                        }
                        _ => panic!("unexpected method"),
                    }
                }
            });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".litellm-runtime")).unwrap();
        fs::write(
            dir.path().join(".litellm-runtime/webdav-sync.enabled"),
            "1\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("webdav-sync.json"),
            json!({"url":format!("{origin}/config.json"),"sync_interval_minutes":0}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.path().join("router.yaml"),
            include_str!("../config.example.yaml"),
        )
        .unwrap();
        fs::write(relay_fixture(dir.path()),json!({"version":3,"stations":[{"id":"s","origin":origin,"type":"sub2api"}],"accounts":[{"id":"a","station_id":"s","label":"Fixture","type":"sub2api","username":"demo","user_id":7,"session":{"access_token":"expired","refresh_token":"fixture-secret"}}],"pending_credential_cleanups":[]}).to_string()).unwrap();
        let s = Server::launch(dir);
        let result = s
            .http
            .post(format!("{}/ipc/host/relay/resources", s.base))
            .header("cookie", s.login_cookie().await)
            .json(&json!({"account_id":"a","revision":0}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let files = objects.lock().unwrap();
        if matches!(
            mode,
            "move"
                | "strict"
                | "publish-race"
                | "nonexclusive"
                | "unlocked"
                | "mixed"
                | "recorded"
                | "replaced"
        ) {
            if mode == "publish-race" {
                assert_eq!(writes.load(std::sync::atomic::Ordering::SeqCst), 2);
            }
            assert_eq!(result["resource_status"], "ready", "{result}");
            if mode == "mixed" {
                assert_eq!(files.len(), 2);
                assert!(files.values().any(
                    |(body, _)| body == &json!({"unlocked":true,"state":"pending"}).to_string()
                ));
            } else if matches!(mode, "recorded" | "replaced") {
                assert_eq!(files.len(), 2);
                let expected = if mode == "recorded" {
                    "pending-record"
                } else {
                    "replacement"
                };
                assert!(files.values().any(|(body, _)| body == expected));
            } else {
                assert_eq!(files.len(), 1, "{mode}");
            }
            assert!(files["/config.json"].0.contains("rotated"));
            assert_eq!(*posts.lock().unwrap(), 1);
        } else {
            assert_eq!(
                result["error"]["code"], "relay_login_coordination_unavailable",
                "{mode}: {result}"
            );
            assert!(files.is_empty());
            assert_eq!(*posts.lock().unwrap(), 0);
        }
        task.abort();
    }
}
#[tokio::test]
async fn relay_resources_read_each_catalog_and_preserve_on_rejection() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    for kind in ["newapi", "sub2api"] {
        let new = kind == "newapi";
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let router=Router::new().fallback(move|uri:Uri,h:HeaderMap|{let seen=seen.clone();async move{
 let path=uri.path();if path=="/v1/models"{assert!(!h.contains_key("cookie"));assert_eq!(h["authorization"],"Bearer sk-fixture");return Json(json!({"data":[{"id":"ExactCase"}]})).into_response()}
 if path=="/api/status"{assert!(!h.contains_key("cookie"));return Json(json!({"data":{"quota_per_unit":1000}})).into_response()}
 assert_eq!(h["cookie"],"test=session");assert_eq!(h.contains_key("new-api-user"),new);
 let data=match path{
 "/api/v1/auth/me"=>json!({"id":7}),
 "/api/token/"|"/api/v1/keys"=>{if seen.fetch_add(1,Ordering::SeqCst)>0{return StatusCode::UNAUTHORIZED.into_response()}
 if new{json!({"items":[{"id":1,"name":"key1","status":1,"group":"A","key":"masked"}]})}else{json!([{"id":"one","name":"key1","status":"active","group_id":7,"key":"sk-fixture"}])}},
 "/api/token/1/key"=>json!({"key":"fixture"}),"/api/user/self"=>json!({"quota":2500}),"/api/v1/user/profile"=>json!({"balance":"2.5"}),"/api/user/self/groups"=>json!({"A":{"ratio":0.75}}),"/api/v1/groups/available"=>json!([{"id":7,"name":"A"}]),"/api/v1/groups/rates"=>json!({"7":0.75}),_=>panic!("{path}")};Json(json!({"success":true,"data":data})).into_response()}});
        let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        let s = Server::start(include_str!("../config.example.yaml"));
        let file = relay_fixture(s.dir.path());
        fs::write(&file,json!({"version":3,"stations":[{"id":"site","type":kind,"origin":format!("http://{addr}")}],"accounts":[{"id":"test","station_id":"site","label":"Fixture","type":kind,"user_id":"7","session":{"cookie":"test=session"}}]}).to_string()).unwrap();
        let login = s
            .http
            .post(format!("{}/ipc/web/login", s.base))
            .json(&json!({"password":"test-pass"}))
            .send()
            .await
            .unwrap();
        let cookie = login.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let read = |rev| {
            s.http
                .post(format!("{}/ipc/host/relay/resources", s.base))
                .header("cookie", cookie)
                .json(&json!({"account_id":"test","revision":rev}))
                .send()
        };
        assert_eq!(read(5).await.unwrap().status(), 400);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let reply = read(0).await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(reply["resource_count"], 1, "{reply}");
        let snapshot = s.ipc(cookie, "snapshot", json!({})).await;
        let a = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
        assert_eq!(a["balance"], 2.5);
        assert_eq!(a["groups"][0]["multiplier"], 0.75);
        assert_eq!(a["resources"][0]["group_name"], "A");
        assert_eq!(a["resources"][0]["group_id"], if new { "A" } else { "7" });
        assert_eq!(a["resources"][0]["models"], json!(["ExactCase"]));
        assert_eq!(a["login_status"], "signed_in");
        assert!(!snapshot.to_string().contains("test=session"));
        let before = fs::read_to_string(&file).unwrap();
        let persisted: Value = serde_json::from_str(&before).unwrap();
        assert_eq!(
            persisted["accounts"][0]["resource_keys"][if new { "newapi-1" } else { "sub2api-one" }],
            json!("sk-fixture")
        );
        assert_eq!(read(1).await.unwrap().status(), 400);
        assert_eq!(before, fs::read_to_string(file).unwrap());
        task.abort();
    }
}
