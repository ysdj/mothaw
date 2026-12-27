use super::*;
use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

async fn hold_request(
    State((calls, release)): State<(Arc<AtomicUsize>, tokio::sync::watch::Sender<bool>)>,
) -> impl IntoResponse {
    calls.fetch_add(1, Ordering::SeqCst);
    let mut released = release.subscribe();
    let _ = released.wait_for(|value| *value).await;
    Json(json!({
        "id":"chat_1",
        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
    }))
}

async fn fixture(limit: usize) -> (Server, Arc<AtomicUsize>, tokio::sync::watch::Sender<bool>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let (release, _) = tokio::sync::watch::channel(false);
    let app = Router::new()
        .fallback(hold_request)
        .with_state((calls.clone(), release.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        format!("YOUNG_ROUTER_MODEL_CONCURRENCY_LIMIT={limit}\n"),
    )
    .unwrap();
    (Server::launch(dir), calls, release)
}

async fn send(server: &Server) -> reqwest::Response {
    server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "messages":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap()
}

async fn wait_calls(calls: &AtomicUsize, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) < expected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected {expected} upstream calls, saw {}",
            calls.load(Ordering::SeqCst)
        )
    });
}

#[tokio::test]
async fn runtime_limit_changes_the_cap_of_an_existing_inherited_route() {
    let (server, calls, release) = fixture(1).await;
    let cookie = server.login_cookie().await;
    let first = tokio::spawn({
        let base = server.base.clone();
        let http = server.http.clone();
        async move {
            http.post(format!("{base}/v1/chat/completions"))
                .bearer_auth("client")
                .json(&json!({"model":"Probe","messages":[{"role":"user","content":"first"}]}))
                .send()
                .await
                .unwrap()
        }
    });
    wait_calls(&calls, 1).await;
    let stored = runtime_document(
        &server
            .dir
            .path()
            .join(".litellm-runtime/deployment-concurrency.json"),
    );
    let (lease_key, lease) = stored["leases"].as_object().unwrap().iter().next().unwrap();
    assert!(lease_key.starts_with("id:a1b2c3d4|"), "{lease_key}");
    assert_eq!(lease["deployment"], "id:a1b2c3d4");
    assert_eq!(send(&server).await.status(), StatusCode::TOO_MANY_REQUESTS);

    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"runtime",
                    "type":"patch",
                    "payload":{"values":{"YOUNG_ROUTER_MODEL_CONCURRENCY_LIMIT":"2"}}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let applied = server
        .ipc(&cookie, "apply", json!({"revision":1,"domain":"runtime"}))
        .await;
    assert_eq!(applied["ok"], true, "{applied}");

    let second = tokio::spawn({
        let base = server.base.clone();
        let http = server.http.clone();
        async move {
            http.post(format!("{base}/v1/chat/completions"))
                .bearer_auth("client")
                .json(&json!({"model":"Probe","messages":[{"role":"user","content":"second"}]}))
                .send()
                .await
                .unwrap()
        }
    });
    wait_calls(&calls, 2).await;
    release.send(true).unwrap();
    assert_eq!(first.await.unwrap().status(), StatusCode::OK);
    assert_eq!(second.await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn an_explicit_zero_route_stays_unlimited_under_the_runtime_default() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let (release, _) = tokio::sync::watch::channel(false);
    let app = Router::new()
        .fallback(hold_request)
        .with_state((calls.clone(), release.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/actual, api_key: k, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, max_concurrency: 0, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_MODEL_CONCURRENCY_LIMIT=1\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let first = tokio::spawn({
        let base = server.base.clone();
        let http = server.http.clone();
        async move {
            http.post(format!("{base}/v1/chat/completions"))
                .bearer_auth("client")
                .json(&json!({"model":"Probe","messages":[]}))
                .send()
                .await
                .unwrap()
        }
    });
    wait_calls(&calls, 1).await;
    let second = tokio::spawn({
        let base = server.base.clone();
        let http = server.http.clone();
        async move {
            http.post(format!("{base}/v1/chat/completions"))
                .bearer_auth("client")
                .json(&json!({"model":"Probe","messages":[]}))
                .send()
                .await
                .unwrap()
        }
    });
    wait_calls(&calls, 2).await;
    release.send(true).unwrap();
    assert_eq!(first.await.unwrap().status(), StatusCode::OK);
    assert_eq!(second.await.unwrap().status(), StatusCode::OK);
}
