use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};

async fn stage_runtime_secret(server: &Server, cookie: &str, target: &str, value: &str) -> Value {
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
    let staged = server
        .http
        .post(format!("{endpoint}/stage"))
        .header("cookie", cookie)
        .json(&json!({
            "secret_token": capability["secret_token"],
            "value": value
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(staged.status(), reqwest::StatusCode::OK);
    let staged = staged.json::<Value>().await.unwrap();
    assert_eq!(staged["present"], true, "{staged}");
    staged
}

#[tokio::test]
async fn rejected_image_is_described_and_retried_on_same_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new()
        .route("/text/v1/chat/completions", post({
            let send = send.clone();
            move |Json(body): Json<Value>| { let send = send.clone(); async move {
                send.send(("text",body.clone())).unwrap();
                if body.to_string().contains("invalid-setting") {
                    (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":"invalid request setting"}}))).into_response()
                } else if body.to_string().contains("image_url") {
                    (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":"model does not support image input"}}))).into_response()
                } else if body["stream"] == true {
                    ([("content-type","text/event-stream")],"data: {\"id\":\"c\",\"choices\":[{\"delta\":{\"content\":\"I see a cat\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n").into_response()
                } else {
                    Json(json!({"id":"done","choices":[{"message":{"role":"assistant","content":"I see a cat"},"finish_reason":"stop"}]})).into_response()
                }
            }}
        }))
        .route("/vision/v1/chat/completions", post(move |Json(body): Json<Value>| { let send = send.clone(); async move {
            send.send(("vision",body)).unwrap();
            Json(json!({"choices":[{"message":{"content":"a black cat"}}]}))
        }}));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path,format!("general_settings: {{master_key: client}}\nrouter_settings: {{max_fallbacks: 0}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_base: http://{address}/text/v1}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/chat}}\n - model_name: Vision\n   litellm_params: {{model: openai/demo, api_base: http://{address}/text/v1}}\n   model_info: {{supports_vision: true, upstream_protocol_mode: fixed, upstream_url_surface: openai/chat}}\n")).unwrap();
    let config = json!({"backend":"api","httpProviders":[{"baseURL":format!("http://{address}/vision/v1"),"model":"vision-model"}]}).to_string();
    // --client-home isolates the client files (the runtime reconciles the
    // Antigravity native catalog there); without it the test writes into the
    // real home.
    let mut child = Command::new(env!("CARGO_BIN_EXE_young-router-rust"))
        .env_remove("YOUNG_ROUTER_HOST_PROXY_KEY_FILE")
        .env_remove("YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON")
        .env_remove("YOUNG_ROUTER_DSH_VISION_ROUTER_ENABLED")
        .env_remove("YOUNG_ROUTER_DSH_VISION_ROUTER_BACKEND")
        .env(
            "YOUNG_ROUTER_RUNTIME_SETTINGS_FILE",
            dir.path().join("runtime-settings.env"),
        )
        .env("YOUNG_ROUTER_WEB_PASSWORD", "test-pass")
        .args(["--port", "0", "--address", "127.0.0.1", "--runtime-root"])
        .arg(dir.path())
        .arg("--client-home")
        .arg(dir.path())
        .arg("--config")
        .arg(path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let base = output
        .next()
        .unwrap()
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap()
        .to_owned();
    let proxy_base = output
        .next()
        .unwrap()
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap()
        .to_owned();
    let server = Server {
        child,
        base,
        proxy_base,
        dir,
        http: reqwest::Client::new(),
    };
    let image = "data:image/png;base64,AQID";
    let cookie = server.login_cookie().await;
    let staged = stage_runtime_secret(
        &server,
        &cookie,
        "YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON",
        &config,
    )
    .await;
    let staged_revision = staged["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"runtime","revision":staged_revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let applied_revision = applied["result"]["revision"].as_u64().unwrap();
    let result: Value = server.http.post(format!("{}/v1/chat/completions",server.base)).bearer_auth("client").json(&json!({"model":"Demo","messages":[{"role":"user","content":[{"type":"text","text":"what is this?"},{"type":"image_url","image_url":{"url":image}}]}]})).send().await.unwrap().json().await.unwrap();
    assert_eq!(
        result["choices"][0]["message"]["content"], "I see a cat",
        "{result}"
    );
    let (first, original) = recv.recv().await.unwrap();
    let (second, vision) = recv.recv().await.unwrap();
    let (third, rewritten) = recv.recv().await.unwrap();
    assert_eq!((first, second, third), ("text", "vision", "text"));
    assert!(original.to_string().contains(image));
    assert_eq!(vision["model"], "vision-model");
    assert_eq!(
        vision["messages"][0]["content"][1]["image_url"]["url"],
        image
    );
    assert!(
        vision["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("what is this?")
    );
    assert!(!rewritten.to_string().contains(image));
    assert!(rewritten.to_string().contains("Image 1:\\na black cat"));
    let staged = server.ipc(&cookie,"dispatch",json!({"revision":applied_revision,"action":{"type":"set_setting","domain":"runtime","payload":{"key":"YOUNG_ROUTER_DSH_VISION_ROUTER_ENABLED","value":"off"}}})).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let staged_revision = staged["result"]["revision"].as_u64().unwrap();
    let result: Value = server.http.post(format!("{}/v1/responses",server.base)).bearer_auth("client").json(&json!({"model":"Demo","input":[{"role":"user","content":[{"type":"input_text","text":"describe"},{"type":"input_image","image_url":image}]}]})).send().await.unwrap().json().await.unwrap();
    assert_eq!(
        result["output"][0]["content"][0]["text"], "I see a cat",
        "{result}"
    );
    let (first, _) = recv.recv().await.unwrap();
    let (second, _) = recv.recv().await.unwrap();
    let (third, rewritten) = recv.recv().await.unwrap();
    assert_eq!((first, second, third), ("text", "vision", "text"));
    assert!(!rewritten.to_string().contains(image));
    assert!(rewritten.to_string().contains("a black cat"));
    let stream = server.http.post(format!("{}/v1/chat/completions",server.base)).bearer_auth("client").json(&json!({"model":"Demo","stream":true,"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":image}}]}]})).send().await.unwrap().text().await.unwrap();
    assert!(stream.contains("I see a cat"), "{stream}");
    assert_eq!(recv.recv().await.unwrap().0, "text");
    assert_eq!(recv.recv().await.unwrap().0, "vision");
    let (third, rewritten) = recv.recv().await.unwrap();
    assert_eq!(third, "text");
    assert_eq!(rewritten["stream"], true);
    let response = server.http.post(format!("{}/v1/chat/completions",server.base)).bearer_auth("client").json(&json!({"model":"Vision","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":image}}]}]})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("does not support image")
    );
    assert_eq!(recv.recv().await.unwrap().0, "text");
    assert!(recv.try_recv().is_err());
    let response = server.http.post(format!("{}/v1/chat/completions",server.base)).bearer_auth("client").json(&json!({"model":"Demo","messages":[{"role":"user","content":[{"type":"text","text":"invalid-setting"},{"type":"image_url","image_url":{"url":image}}]}]})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("invalid request setting")
    );
    assert_eq!(recv.recv().await.unwrap().0, "text");
    assert!(recv.try_recv().is_err());
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"runtime","revision":staged_revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let response = server.http.post(format!("{}/v1/chat/completions",server.base)).bearer_auth("client").json(&json!({"model":"Demo","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":image}}]}]})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(recv.recv().await.unwrap().0, "text");
    assert!(recv.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn vision_falls_through_to_anthropic_provider_with_configured_key() {
    use axum::http::HeaderMap;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new()
        .route("/text/v1/chat/completions", post({
            let send = send.clone();
            move |Json(body): Json<Value>| { let send = send.clone(); async move {
                send.send(("text", body.clone(),String::new())).unwrap();
                if body.to_string().contains("image_url") {
                    (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":"image input is not supported"}}))).into_response()
                } else {
                    Json(json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]})).into_response()
                }
            }}
        }))
        .route("/failure/v1/chat/completions", post({
            let send = send.clone();
            move |Json(body): Json<Value>| {let send = send.clone(); async move {
                send.send(("failure", body,String::new())).unwrap();
                StatusCode::SERVICE_UNAVAILABLE
            }}
        }))
        .route("/anthropic/v1/messages", post(move |headers: HeaderMap,Json(body): Json<Value>| {let send = send.clone(); async move {
            send.send(("anthropic",body,headers["x-api-key"].to_str().unwrap().to_owned())).unwrap();
            Json(json!({"content":[{"type":"text","text":"an orange square"}]}))
        }}));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path,format!("general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_base: http://{address}/text/v1}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/chat}}\n")).unwrap();
    let config = json!({"backend":"api","providers":[{"baseURL":format!("http://{address}/failure/v1"),"model":"unavailable"},{"baseURL":format!("http://{address}/anthropic/v1"),"model":"vision","format":"anthropic","apiKeyEnv":"LOCAL_VISION_SECRET","system":"Explain carefully"}]}).to_string();
    // --client-home isolates the client files (the runtime reconciles the
    // Antigravity native catalog there); without it the test writes into the
    // real home.
    let mut child = Command::new(env!("CARGO_BIN_EXE_young-router-rust"))
        .env_remove("YOUNG_ROUTER_HOST_PROXY_KEY_FILE")
        .env("YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON", config)
        .env("LOCAL_VISION_SECRET", "isolated-key")
        .env("YOUNG_ROUTER_WEB_PASSWORD", "test-pass")
        .args(["--port", "0", "--address", "127.0.0.1", "--runtime-root"])
        .arg(dir.path())
        .arg("--client-home")
        .arg(dir.path())
        .arg("--config")
        .arg(path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let base = output
        .next()
        .unwrap()
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap()
        .to_owned();
    let proxy_base = output
        .next()
        .unwrap()
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap()
        .to_owned();
    let server = Server {
        child,
        base,
        proxy_base,
        dir,
        http: reqwest::Client::new(),
    };
    let response: Value = server.http.post(format!("{}/v1/chat/completions",server.base)).bearer_auth("client").json(&json!({"model":"Demo","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AQID"}}]}]})).send().await.unwrap().json().await.unwrap();
    assert_eq!(response["choices"][0]["message"]["content"], "ok");
    assert_eq!(recv.recv().await.unwrap().0, "text");
    assert_eq!(recv.recv().await.unwrap().0, "failure");
    let (name, request, key) = recv.recv().await.unwrap();
    assert_eq!(name, "anthropic");
    assert_eq!(key, "isolated-key");
    assert_eq!(request["system"], "Explain carefully");
    assert_eq!(
        request["messages"][0]["content"][1]["source"],
        json!({"type":"base64","media_type":"image/png","data":"AQID"})
    );
    let (name, request, _) = recv.recv().await.unwrap();
    assert_eq!(name, "text");
    assert!(request.to_string().contains("an orange square"));
    task.abort();
}
