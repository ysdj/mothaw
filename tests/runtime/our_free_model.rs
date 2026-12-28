use super::*;
use axum::{Json, Router, routing::post};
use std::sync::{Arc, Mutex};
struct Fixture {
    base: String,
    calls: Arc<Mutex<Vec<String>>>,
    _task: tokio::task::JoinHandle<()>,
}
impl Fixture {
    async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let app=Router::new().route("/inference/v1/models",axum::routing::get({let calls=calls.clone();move ||{let calls=calls.clone();async move{calls.lock().unwrap().push("catalog".into());Json(json!({"data":[{"id":"big-pickle","context_length":200000},{"id":"paid-model"}]}))}}}))
   .route("/api/v1/models",axum::routing::get({let calls=calls.clone();move ||{let calls=calls.clone();async move{calls.lock().unwrap().push("kilo".into());Json(json!({"data":[{"id":"kilo-auto/free","isFree":true},{"id":"paid/free","isFree":false}]}))}}}))
   .route("/inference/openai/v1/chat/completions",post({let calls=calls.clone();move |Json(body):Json<Value>|{let calls=calls.clone();async move{calls.lock().unwrap().push(format!("chat:{}:{}",body["model"],body["max_tokens"]));Json(json!({"id":"test","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}] }))}}}));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            calls,
            _task: task,
        }
    }
    fn start(&self, raw: &str) -> Server {
        Server::start_with_env(
            raw,
            &[
                ("OUR_FREE_MODEL_BASE".into(), self.base.clone()),
                (
                    "OUR_FREE_MODEL_KILO_BASE".into(),
                    format!("{}/api/v1", self.base),
                ),
            ],
        )
    }
}
fn empty_config() -> &'static str {
    "general_settings: {master_key: client}\nproviders: {}\nmodel_list: []\n"
}

#[tokio::test]
async fn native_catalog_import_reads_both_channels_without_a_loopback_service() {
    let fixture = Fixture::new().await;
    let server = fixture.start(empty_config());
    let cookie = server.login_cookie().await;
    let created=server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"providers_models","type":"service_provider.add","payload":{"kind":"our_free_model_login"}}})).await;
    assert_eq!(created["ok"], true, "{created}");
    let provider = created["result"]["action_summary"]["provider_id"]
        .as_str()
        .unwrap();
    let imported=server.ipc(&cookie,"dispatch",json!({"revision":created["result"]["revision"],"action":{"domain":"providers_models","type":"providers.fetch_models","payload":{"provider_id":provider}}})).await;
    assert_eq!(imported["ok"], true, "{imported}");
    assert_eq!(
        imported["result"]["action_summary"]["models"][0]["id"],
        "big-pickle"
    );
    let kilo=server.ipc(&cookie,"dispatch",json!({"revision":imported["result"]["revision"],"action":{"domain":"providers_models","type":"service_provider.add","payload":{"kind":"our_free_model_kilo"}}})).await;
    assert_eq!(kilo["ok"], true, "{kilo}");
    assert_eq!(
        kilo["result"]["action_summary"]["provider_id"],
        "Our Free Model · Kilo"
    );
    assert_eq!(
        fixture.calls.lock().unwrap().as_slice(),
        ["catalog", "catalog", "kilo"]
    );
}

#[tokio::test]
async fn existing_gateway_sends_our_free_model_requests_directly_to_the_upstream() {
    let fixture = Fixture::new().await;
    let server = fixture.start(r#"general_settings: {master_key: client}
model_list:
  - model_name: free
    litellm_params: {model: openai/big-pickle, api_base: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE, api_key: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KEY}
    model_info: {id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}
"#);
    let request = || {
        server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .bearer_auth("client")
            .json(&json!({"model":"free","messages":[{"role":"user","content":"hello"}]}))
    };
    let res = request().send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "ok"
    );
    let cookie = server.login_cookie().await;
    let staged = server.ipc(&cookie,"dispatch",json!({"revision":0,"action":{"domain":"runtime","type":"set_setting","payload":{"key":"YOUNG_ROUTER_OUR_FREE_MODEL_MAX_TOKENS","value":"4096"}}})).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"runtime","revision":staged["result"]["revision"]}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(request().send().await.unwrap().status(), 200);
    assert_eq!(
        fixture.calls.lock().unwrap().as_slice(),
        [
            "catalog",
            "chat:\"big-pickle\":32768",
            "chat:\"big-pickle\":4096"
        ]
    );
}
