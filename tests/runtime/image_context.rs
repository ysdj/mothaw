use super::Server;
use axum::{Json, Router, routing::post};
use base64::Engine as _;
use serde_json::{Value, json};
use std::fs;

fn png_base64(width: u32, height: u32) -> String {
    let mut bytes = vec![0_u8; 24];
    bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    bytes[16..20].copy_from_slice(&width.to_be_bytes());
    bytes[20..24].copy_from_slice(&height.to_be_bytes());
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

async fn post_with_headers(
    server: &Server,
    path: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> reqwest::Response {
    let mut request = server
        .http
        .post(format!("{}{path}", server.base))
        .bearer_auth("client");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.json(body).send().await.unwrap()
}

fn launch_with_runtime_settings(config: &str, settings: &str) -> Server {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config).unwrap();
    fs::write(dir.path().join("runtime-settings.env"), settings).unwrap();
    Server::launch(dir)
}

#[tokio::test]
async fn image_context_mcp_matches_http_transport_contract() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    fs::write(
        &config,
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH=http\n",
    )
    .unwrap();
    let server = Server::launch(dir);

    for path in ["/v1/image-context/mcp", "/image-context/mcp"] {
        let unauthorized = server
            .http
            .post(format!("{}{path}", server.base))
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), 401);
        assert_eq!(
            unauthorized.json::<Value>().await.unwrap()["error"],
            "unauthorized"
        );

        let initialized = server
            .http
            .post(format!("{}{path}", server.base))
            .bearer_auth("client")
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(initialized.status(), 200);
        let initialized: Value = initialized.json().await.unwrap();
        assert_eq!(initialized["result"]["protocolVersion"], "2024-11-05");

        let listed = server
            .http
            .post(format!("{}{path}", server.base))
            .bearer_auth("client")
            .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(listed.status(), 200);
        assert_eq!(
            listed.json::<Value>().await.unwrap()["result"]["tools"][0]["name"],
            "view_image_by_id"
        );

        let invalid_json = server
            .http
            .post(format!("{}{path}", server.base))
            .bearer_auth("client")
            .body("{")
            .send()
            .await
            .unwrap();
        assert_eq!(invalid_json.status(), 400);
        assert_eq!(
            invalid_json.json::<Value>().await.unwrap()["error"]["code"],
            -32700
        );

        let notification = server
            .http
            .post(format!("{}{path}", server.base))
            .bearer_auth("client")
            .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .unwrap();
        assert_eq!(notification.status(), 202);

        let oversized = server
            .http
            .post(format!("{}{path}", server.base))
            .bearer_auth("client")
            .body(vec![b' '; 1024 * 1024 + 1])
            .send()
            .await
            .unwrap();
        assert_eq!(oversized.status(), 413);
        assert_eq!(
            oversized.json::<Value>().await.unwrap()["error"]["code"],
            -32600
        );
    }
}

#[tokio::test]
async fn image_context_mcp_returns_cached_image_bytes_and_reports_missing_ids() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    fs::write(
        &config,
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH=http\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let root = server.dir.path().join("image-context/replays");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("thread-1.json"), json!({
        "threadId":"thread-1", "at":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(), "lang":"zh",
        "images":[{"id":"IMG-004","mime":"image/png","base64":"AQID","turn":2,"kind":"upload","width":2,"height":3}]
    }).to_string()).unwrap();
    let answer: Value = server.http.post(format!("{}/v1/image-context/mcp", server.base))
        .bearer_auth("client")
        .json(&json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"view_image_by_id","arguments":{"ids":["img-004", "IMG-999"],"threadId":"thread-1"}}}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(answer["id"], 7);
    assert_eq!(
        answer["result"]["content"][0]["text"],
        "[图片 IMG-004 取回的原图｜未命名｜用户上传｜第 2 轮｜2×3]"
    );
    assert_eq!(
        answer["result"]["content"][1],
        json!({"type":"image","data":"AQID","mimeType":"image/png"})
    );
    assert!(
        answer["result"]["content"][2]["text"]
            .as_str()
            .unwrap()
            .contains("IMG-999")
    );
    assert_eq!(answer["result"]["isError"], false);
}

#[tokio::test]
async fn codex_auto_image_context_waits_for_a_served_endpoint_marker() {
    use std::sync::Arc;
    use std::sync::Mutex;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = captured.clone();
    let upstream = axum::Router::new().route(
        "/v1/responses",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let captured = sink.clone();
            async move {
                captured.lock().unwrap().push(body.to_string());
                axum::Json(
                    json!({"id":"resp","object":"response","status":"completed","output":[]}),
                )
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
    );
    let server = launch_with_runtime_settings(
        &config,
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_MIN_BYTES=0\nYOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH=auto\n",
    );
    let send = |thread: &str| {
        server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .header(
                "x-codex-turn-metadata",
                format!("{{\"thread_id\":\"{thread}\"}}"),
            )
            .json(&json!({
                "model":"Demo",
                "input":[
                    {"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AQID"}]},
                    {"type":"message","role":"assistant","content":[{"type":"output_text","text":"seen"}]},
                    {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
                ]
            }))
            .send()
    };

    let first = send("image-context-auto-marker").await.unwrap();
    assert!(
        first.status().is_success(),
        "{}",
        first.text().await.unwrap()
    );
    let first = captured.lock().unwrap()[0].clone();
    assert!(first.contains("need IMG-001"), "{first}");
    assert!(!first.contains("view_image_by_id"), "{first}");

    let marker_root = server.dir.path().join("image-context/replays");
    assert!(!marker_root.join("endpoint-served").exists());
    fs::create_dir_all(&marker_root).unwrap();
    fs::write(marker_root.join("endpoint-served"), "1").unwrap();

    let second = send("image-context-auto-marker").await.unwrap();
    assert!(
        second.status().is_success(),
        "{}",
        second.text().await.unwrap()
    );
    let second = captured.lock().unwrap()[1].clone();
    assert!(second.contains("view_image_by_id"), "{second}");
    assert!(!second.contains("need IMG-001"), "{second}");
    task.abort();
}

#[tokio::test]
async fn image_context_mcp_does_not_return_expired_replays() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    fs::write(
        &config,
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH=http\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let root = server.dir.path().join("image-context/replays");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("old.json"),
        json!({"at":0,"lang":"en","images":[{"id":"IMG-001","mime":"image/png","base64":"AQID"}]})
            .to_string(),
    )
    .unwrap();
    let answer: Value = server.http.post(format!("{}/image-context/mcp", server.base)).bearer_auth("client")
        .json(&json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"view_image_by_id","arguments":{"ids":["IMG-001"]}}}))
        .send().await.unwrap().json().await.unwrap();
    assert!(
        answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Not available")
    );
}

#[tokio::test]
async fn codex_responses_requests_publish_only_image_bytes_to_replay_cache() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/responses",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["input"][0]["content"][1]["image_url"], "data:image/png;base64,AQID");
            Json(json!({"id":"resp-1","object":"response","status":"completed","output":[{"id":"msg-1","type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]}))
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
    ));
    let request = json!({"model":"Demo","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"do-not-persist-this-prompt"},{"type":"input_image","image_url":"data:image/png;base64,AQID"}]}]});
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header(
            "x-codex-turn-metadata",
            r#"{"thread_id":"image-cache-runtime-test"}"#,
        )
        .json(&request)
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );
    let root = server.dir.path().join("image-context/replays");
    let payload: Value =
        serde_json::from_slice(&fs::read(root.join("image-cache-runtime-test.json")).unwrap())
            .unwrap();
    assert_eq!(payload["images"][0]["id"], "IMG-001");
    assert_eq!(payload["images"][0]["base64"], "AQID");
    assert!(
        payload["images"][0]["mime"]
            .as_str()
            .unwrap()
            .starts_with("image/png")
    );
    assert!(!payload.to_string().contains("data:image/png"));
    assert!(!payload.to_string().contains("do-not-persist-this-prompt"));
    task.abort();
}

#[tokio::test]
async fn attachment_replay_omits_audio_and_video_then_restores_only_the_requested_original() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let tx = tx.clone();
            async move {
                tx.send(body["input"].clone()).unwrap();
                Json(json!({"id":"reply","object":"response","status":"completed","output":[]}))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
    );
    let server = launch_with_runtime_settings(
        &config,
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_MIN_BYTES=0\nYOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH=http\n",
    );
    let audio = json!({"type":"input_audio","input_audio":{"data":"QUJD","format":"wav"}});
    let video = json!({"type":"input_video","video_url":"data:video/mp4;base64,REVG"});
    for (reply, restore) in [("ok", false), ("need VID-001", true)] {
        let input = json!([{"type":"message","role":"user","content":[audio,video]}, {"type":"message","role":"assistant","content":[{"type":"output_text","text":reply}]},{"type":"message","role":"user","content":[audio]}]);
        let res = server
            .http
            .post(format!("{}/v1/responses", server.proxy_base))
            .bearer_auth("client")
            .header("x-codex-turn-metadata", r#"{"thread_id":"media-test"}"#)
            .json(&json!({"model":"Demo","input":input}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let seen = rx.recv().await.unwrap();
        assert!(
            seen[0]["content"][0]["text"]
                .as_str()
                .is_some_and(|s| s.contains("AUD-001"))
        );
        if restore {
            assert_eq!(seen[0]["content"][1], video);
        } else {
            assert!(
                seen[0]["content"][1]["text"]
                    .as_str()
                    .is_some_and(|s| s.contains("VID-001"))
            );
        }
        assert_eq!(seen[2]["content"][0], audio);
    }
    let cleared=server.http.post(format!("{}/v1/responses",server.proxy_base)).bearer_auth("client")
        .header("x-codex-turn-metadata",r#"{"thread_id":"media-test"}"#)
        .json(&json!({"model":"Demo","input":[{"role":"user","type":"message","content":[{"type":"input_text","text":"next"}]}]})).send().await.unwrap();
    assert_eq!(cleared.status(), 200);
    let _ = rx.recv().await.unwrap();
    let short = json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"need VID-001"}]},{"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}]);
    let res = server
        .http
        .post(format!("{}/v1/responses", server.proxy_base))
        .bearer_auth("client")
        .header("x-codex-turn-metadata", r#"{"thread_id":"media-test"}"#)
        .json(&json!({"model":"Demo","input":short}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let restored = rx.recv().await.unwrap();
    assert_eq!(restored[1]["content"][1], video);
    for thread in ["another-thread", "media-test"] {
        let response:Value=server.http.post(format!("{}/v1/image-context/mcp",server.base)).bearer_auth("client")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"view_attachment_by_id","arguments":{"threadId":thread,"ids":["AUD-001","VID-001"]}}}))
            .send().await.unwrap().json().await.unwrap();
        let result = &response["result"];
        if thread == "media-test" {
            assert_eq!(
                result["content"][1],
                json!({"type":"audio","mimeType":"audio/wav","data":"QUJD"})
            );
            assert_eq!(result["content"][3]["resource"]["mimeType"], "video/mp4");
            assert_eq!(result["content"][3]["resource"]["blob"], "REVG");
        } else {
            assert_eq!(result["isError"], true);
            assert!(!result.to_string().contains("QUJD"));
        }
    }
    task.abort();
}

#[tokio::test]
async fn codex_responses_replay_retires_old_images_and_restores_requested_originals() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/responses",
        post(|Json(body): Json<Value>| async move {
            let input = body["input"].as_array().unwrap();
            let image_parts: Vec<_> = input
                .iter()
                .flat_map(|item| item["content"].as_array().into_iter().flatten())
                .filter(|part| part["type"] == "input_image")
                .collect();
            if body["metadata"]["step"] == 2 {
                assert_eq!(image_parts.len(), 0);
                assert!(
                    body.to_string().contains("IMG-001 omitted")
                        || body.to_string().contains("IMG-001 已省略")
                );
            } else if body["metadata"]["step"] == 3 {
                assert_eq!(image_parts.len(), 1, "{body}");
                assert_eq!(image_parts[0]["image_url"], "data:image/png;base64,AQID");
            }
            Json(json!({"id":"resp","object":"response","status":"completed","output":[]}))
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n   model_info: {{upstream_protocol_mode: fixed, upstream_url_surface: openai/responses}}\n"
    );
    let server =
        launch_with_runtime_settings(&config, "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_MIN_BYTES=0\n");
    let send = |body: Value| {
        let client = server.http.clone();
        let base = server.base.clone();
        async move {
            client
                .post(format!("{base}/v1/responses"))
                .bearer_auth("client")
                .header(
                    "x-codex-turn-metadata",
                    r#"{"thread_id":"image-context-rewrite-test"}"#,
                )
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    let first = send(json!({"model":"Demo","metadata":{"step":1},"input":[{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AQID"}]}]})).await;
    assert!(first.status().is_success());
    let second = send(json!({"model":"Demo","metadata":{"step":2},"input":[{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AQID"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]},{"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}]})).await;
    assert!(second.status().is_success());
    let third = send(json!({"model":"Demo","metadata":{"step":3},"input":[{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AQID"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"need IMG-001"}]},{"type":"message","role":"user","content":[{"type":"input_text","text":"show original"}]}]})).await;
    assert!(third.status().is_success());
    task.abort();
}

#[tokio::test]
async fn context_refusal_forces_old_response_images_out_even_when_context_is_off() {
    use axum::response::IntoResponse;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = attempts.clone();
    let upstream = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                let attempt = seen.fetch_add(1, Ordering::SeqCst);
                let has_image = body.to_string().contains("input_image");
                if attempt == 0 {
                    assert!(has_image, "first attempt should carry the old image");
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"type":"invalid_request_error","message":"prompt is too long: maximum context length exceeded"}})),
                    )
                        .into_response();
                }
                assert!(!has_image, "size retry still carried the image: {body}");
                assert!(body.to_string().contains("IMG-001 omitted"), "{body}");
                Json(json!({
                    "id":"resp","object":"response","status":"completed","output":[]
                }))
                .into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  p:\n    enabled: true\n    api_base: http://{addr}/v1\n    api_keys:\n      - name: key\n        value: fixture\nmodel_list:\n  - model_name: ForcedImages\n    litellm_params: {{model: openai/test, api_base: http://{addr}/v1}}\n    model_info: {{id: f1e2d3c4, provider: p, upstream_url_surface: openai/responses, max_input_tokens: 100000}}\n"
    );
    let server = launch_with_runtime_settings(
        &config,
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_ENABLED=0\nYOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH=off\n",
    );
    let mut raw = vec![0_u8; 70_000];
    raw[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    raw[16..20].copy_from_slice(&2240_u32.to_be_bytes());
    raw[20..24].copy_from_slice(&3040_u32.to_be_bytes());
    let image = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(raw)
    );
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header(
            "x-codex-turn-metadata",
            r#"{"thread_id":"forced-size-image-test"}"#,
        )
        .json(&json!({
            "model":"ForcedImages",
            "input":[
                {"type":"message","role":"user","content":[
                    {"type":"input_text","text":"inspect this"},
                    {"type":"input_image","image_url":image}
                ]},
                {"type":"message","role":"assistant","content":[
                    {"type":"output_text","text":"done"}
                ]},
                {"type":"message","role":"user","content":[
                    {"type":"input_text","text":"continue"}
                ]}
            ]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body_text = response.text().await.unwrap();
    assert_eq!(status, 200, "{body_text}");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn context_refusal_forces_old_messages_images_out_even_when_context_is_off() {
    use axum::http::Uri;
    use axum::response::IntoResponse;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = attempts.clone();
    let seen_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let record_paths = seen_paths.clone();
    let upstream = Router::new().fallback(
        move |uri: Uri, Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                let attempt = seen.fetch_add(1, Ordering::SeqCst);
                record_paths.lock().unwrap().push(uri.path().to_owned());
                if uri.path() != "/v1/messages" {
                    return (
                        axum::http::StatusCode::NOT_FOUND,
                        Json(json!({"error":"unexpected fixture path"})),
                    )
                        .into_response();
                }
                let image_count = body.to_string().matches("\"type\":\"image\"").count();
                if attempt == 0 {
                    assert_eq!(image_count, 2, "first attempt should carry both images");
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(json!({"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: maximum context length exceeded"}})),
                    )
                        .into_response();
                }
                assert_eq!(image_count, 0, "size retry kept an image: {body}");
                assert!(body.to_string().contains("IMG-001 omitted"), "{body}");
                assert!(body.to_string().contains("IMG-002 omitted"), "{body}");
                Json(json!({
                    "id":"msg_1","type":"message","role":"assistant","model":"claude-test",
                    "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn",
                    "usage":{"input_tokens":1,"output_tokens":1}
                }))
                .into_response()
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  p:\n    enabled: true\n    api_base: http://{addr}/v1\n    api_keys:\n      - name: key\n        value: fixture\nmodel_list:\n  - model_name: claude-test\n    litellm_params: {{model: anthropic/claude-test, api_key: fixture, api_base: http://{addr}/v1}}\n    model_info: {{id: f1e2d3c4, provider: p, upstream_url_surface: anthropic, upstream_protocol_mode: fixed, max_input_tokens: 100000}}\n"
    );
    let server = launch_with_runtime_settings(
        &config,
        "YOUNG_ROUTER_CLAUDE_IMAGE_CONTEXT_ENABLED=0\nYOUNG_ROUTER_CODEX_IMAGE_CONTEXT_MIN_BYTES=0\n",
    );
    let mut raw = vec![0_u8; 70_000];
    raw[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    raw[16..20].copy_from_slice(&2240_u32.to_be_bytes());
    raw[20..24].copy_from_slice(&3040_u32.to_be_bytes());
    let image = base64::engine::general_purpose::STANDARD.encode(&raw);
    raw[8] = 1;
    let second_image = base64::engine::general_purpose::STANDARD.encode(raw);
    let response = post_with_headers(
        &server,
        "/v1/messages",
        &[("user-agent", "claude-cli/2.1.309 (external, cli)")],
        &json!({
            "model":"claude-test",
            "max_tokens":64,
            "messages":[
                {"role":"user","content":[
                    {"type":"text","text":"inspect this"},
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":image}}
                ]},
                {"role":"assistant","content":[
                    {"type":"tool_use","id":"read","name":"Read","input":{"path":"a"}}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"read","content":"ok"},
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":second_image}}
                ]},
                {"role":"assistant","content":[{"type":"text","text":"done"}]},
                {"role":"user","content":[{"type":"text","text":"continue"}]}
            ]
        }),
    )
    .await;
    let status = response.status();
    let body_text = response.text().await.unwrap();
    assert_eq!(
        status,
        200,
        "{body_text}; paths={:?}",
        seen_paths.lock().unwrap()
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn image_context_mcp_is_not_exposed_when_fetch_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    fs::write(
        &config,
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH=off\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = server
        .http
        .post(format!("{}/v1/image-context/mcp", server.base))
        .bearer_auth("client")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn image_context_mcp_auto_depends_on_local_client_documents() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    fs::write(
        &config,
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let url = format!("{}/image-context/mcp", server.base);
    let available = server
        .http
        .post(&url)
        .bearer_auth("client")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(available.status(), 200);

    fs::create_dir_all(server.dir.path().join(".codex")).unwrap();
    fs::write(server.dir.path().join(".codex/auth.json"), "{}\n").unwrap();
    let local_client = server
        .http
        .post(&url)
        .bearer_auth("client")
        .json(&json!({"jsonrpc":"2.0","id":2,"method":"ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(local_client.status(), 404);
}

#[tokio::test]
async fn codex_image_context_mcp_follows_stdio_setting_and_migrates_legacy() {
    use std::{
        io::{BufRead, BufReader, Write},
        process::{Command, Stdio},
    };
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    fs::write(
        codex.join("config.toml"),
        "model = \"default-chat\"\n\n[mcp_servers.other]\ncommand = \"/usr/bin/other\"\n\n[mcp_servers.young_router_image_context]\ncommand = \"/old/python\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_ENABLED=1\nYOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH=stdio\n",
    )
    .unwrap();

    let server = Server::launch(dir);
    let config_path = codex.join("config.toml");
    let written = fs::read_to_string(&config_path).unwrap();
    assert!(written.contains("[mcp_servers.image_context]"), "{written}");
    assert!(!written.contains("young_router_image_context"), "{written}");
    assert!(written.contains("[mcp_servers.other]"), "{written}");
    let table: toml::Table = toml::from_str(&written).unwrap();
    let entry = table["mcp_servers"]["image_context"].as_table().unwrap();
    assert_eq!(entry["transport"].as_str(), Some("stdio"));
    assert_eq!(entry["required"].as_bool(), Some(false));
    let command = entry["command"].as_str().unwrap();
    let args: Vec<_> = entry["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();

    // The configured server is the Rust MCP transport itself, not a Python
    // module that would be absent from a Rust-only installation.
    let mut child = Command::new(command)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize"})
    )
    .unwrap();
    drop(stdin);
    let line = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap();
    child.wait().unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["result"]["serverInfo"]["name"], "image-context");

    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["image_context_mcp"], true,
        "{snapshot}"
    );
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let dispatched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "runtime",
                    "type": "set_setting",
                    "payload": {
                        "key": "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH",
                        "value": "auto"
                    }
                }
            }),
        )
        .await;
    assert_eq!(dispatched["ok"], true, "{dispatched}");
    let revision = dispatched["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision": revision, "domain": "runtime"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let after = fs::read_to_string(&config_path).unwrap();
    assert!(!after.contains("image_context"), "{after}");
    assert!(after.contains("[mcp_servers.other]"), "{after}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["image_context_mcp"], false,
        "{snapshot}"
    );
}

#[tokio::test]
async fn codex_image_context_auto_leaves_client_documents_untouched() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    let codex = dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let original = "# keep this comment\nmodel = \"default-chat\"\n\n[mcp_servers.other]\ncommand = \"/usr/bin/other\"\n";
    fs::write(codex.join("config.toml"), original).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_ENABLED=1\n",
    )
    .unwrap();

    let server = Server::launch(dir);
    assert_eq!(
        fs::read_to_string(codex.join("config.toml")).unwrap(),
        original
    );
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["image_context_mcp"], false,
        "{snapshot}"
    );
}

#[tokio::test]
async fn codex_image_context_action_stages_and_clears_the_mcp_entry() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "codex",
                    "type": "codex_image_context_set",
                    "payload": {
                        "enabled": true,
                        "python": "/usr/bin/python3",
                        "python_path": "/opt/site-packages"
                    }
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    assert!(!server.dir.path().join(".codex/config.toml").exists());
    let revision = staged["result"]["revision"].as_u64().unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["image_context_mcp"], true,
        "{snapshot}"
    );

    let cleared = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision": revision,
                "action": {
                    "domain": "codex",
                    "type": "codex_image_context",
                    "payload": {"enabled": false}
                }
            }),
        )
        .await;
    assert_eq!(cleared["ok"], true, "{cleared}");
    assert!(!server.dir.path().join(".codex/config.toml").exists());
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["codex"]["image_context_mcp"], false,
        "{snapshot}"
    );
}

#[tokio::test]
async fn messages_image_context_runtime_rewrites_only_claude_clients_when_enabled() {
    const REPLAY_NOTE_ZH: &str = "上下文管理说明：带 IMG 编号的占位符省略了之前提供的图片。若回答确实需要重看原图，请在回复里单独写一行“需要 IMG-xxx”。下一次请求只要仍回放该图，就会带上原图。不要猜测不可见的细节。";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let send = send.clone();
            async move {
                send.send(body).unwrap();
                Json(json!({
                    "id":"msg_1",
                    "type":"message",
                    "role":"assistant",
                    "model":"claude-test",
                    "content":[{"type":"text","text":"ok"}],
                    "stop_reason":"end_turn",
                    "usage":{"input_tokens":1,"output_tokens":1}
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: claude-test\n",
            "    litellm_params:\n",
            "      model: anthropic/claude-test\n",
            "      api_key: fixture\n",
            "      api_base: http://{addr}/v1\n",
            "    model_info:\n",
            "      provider: demo\n",
            "      id: a1b2c3d4\n",
            "      upstream_url_surface: anthropic\n",
            "      upstream_protocol_mode: fixed\n",
        ),
        addr = addr
    );
    let enabled =
        launch_with_runtime_settings(&config, "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_MIN_BYTES=0\n");

    let old_image = json!({
        "type":"image",
        "source":{
            "type":"base64",
            "media_type":"image/png",
            "data":png_base64(120, 90)
        },
        "cache_control":{"type":"ephemeral"}
    });
    let newest_image = json!({
        "type":"image",
        "source":{
            "type":"base64",
            "media_type":"image/png",
            "data":png_base64(60, 40)
        }
    });
    let payload = json!({
        "model":"claude-test",
        "max_tokens":64,
        "messages":[
            {"role":"user","content":[
                {"type":"text","text":"第一轮"},
                old_image
            ]},
            {"role":"assistant","content":[{"type":"text","text":"收到"}]},
            {"role":"user","content":[
                {"type":"text","text":"第二轮"},
                newest_image.clone()
            ]}
        ]
    });

    let response = post_with_headers(
        &enabled,
        "/v1/messages",
        &[("user-agent", "claude-cli/2.1.309 (external, cli)")],
        &payload,
    )
    .await;
    assert_eq!(response.status(), 200);
    let rewritten = received.recv().await.unwrap();
    let messages = rewritten["messages"].as_array().unwrap();
    let first = messages[0]["content"].as_array().unwrap();
    assert_eq!(first.len(), 3, "{rewritten}");
    assert_eq!(first[0]["text"], "第一轮");
    assert_eq!(
        first[1],
        json!({
            "type":"text",
            "text":"[图片 IMG-001 已省略｜未命名｜用户上传｜第 1 轮｜120×90]\n需要重看时，在回复里写“需要 IMG-001”。",
            "cache_control":{"type":"ephemeral"}
        })
    );
    assert_eq!(first[2]["text"], REPLAY_NOTE_ZH);
    assert_eq!(messages[1], payload["messages"][1]);
    let newest = messages[2]["content"].as_array().unwrap();
    assert_eq!(newest.len(), 3, "{rewritten}");
    assert_eq!(newest[0]["text"], "第二轮");
    assert_eq!(
        newest[1]["text"],
        "[图片 IMG-002 已提供｜未命名｜用户上传｜第 2 轮｜60×40]"
    );
    assert_eq!(newest[2], newest_image);
    assert_eq!(rewritten.to_string().matches("上下文管理说明").count(), 1);
    assert!(!rewritten.to_string().contains("Young Router"));
    assert!(!rewritten.to_string().contains("漾路由"));

    let response = post_with_headers(
        &enabled,
        "/v1/messages",
        &[("user-agent", "Mozilla/5.0")],
        &payload,
    )
    .await;
    assert_eq!(response.status(), 200);
    let untouched = received.recv().await.unwrap();
    assert_eq!(untouched["messages"], payload["messages"]);
    assert_eq!(untouched["model"], payload["model"]);
    assert_eq!(untouched["max_tokens"], payload["max_tokens"]);

    let disabled =
        launch_with_runtime_settings(&config, "YOUNG_ROUTER_CLAUDE_IMAGE_CONTEXT_ENABLED=0\n");
    let response = post_with_headers(
        &disabled,
        "/v1/messages",
        &[("user-agent", "claude-cli/2.1.309 (external, cli)")],
        &payload,
    )
    .await;
    assert_eq!(response.status(), 200);
    let untouched = received.recv().await.unwrap();
    assert_eq!(untouched["messages"], payload["messages"]);
    assert_eq!(untouched["model"], payload["model"]);
    assert_eq!(untouched["max_tokens"], payload["max_tokens"]);
    task.abort();
}

#[tokio::test]
async fn antigravity_image_context_runtime_rewrites_tool_media_and_dedupes_note() {
    const ANTIGRAVITY_NOTE_EN: &str = "IMG placeholders stand only for earlier images. Continue the original task using the text and tool results already provided. Use available file tools when you need to read a source file. Write \"need IMG-xxx\" on its own line only when the task requires a specific visual detail you cannot get from the provided context. The image can be restored on the next request if the client still replays it.";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let send = send.clone();
            async move {
                send.send(body).unwrap();
                Json(json!({
                    "id":"chat_1",
                    "object":"chat.completion",
                    "choices":[{
                        "index":0,
                        "message":{"role":"assistant","content":"ok"},
                        "finish_reason":"stop"
                    }],
                    "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: chat\n",
            "    litellm_params:\n",
            "      model: openai/chat\n",
            "      api_key: fixture\n",
            "      api_base: http://{addr}/v1\n",
            "    model_info:\n",
            "      provider: demo\n",
            "      id: a1b2c3d4\n",
            "      upstream_url_surface: openai/chat\n",
            "      upstream_protocol_mode: fixed\n",
        ),
        addr = addr
    );
    let enabled = launch_with_runtime_settings(
        &config,
        "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_MIN_BYTES=0\nYOUNG_ROUTER_AUTO_STREAM_NON_STREAMING=false\n",
    );
    let antigravity_headers = [
        ("x-young-router-client", "antigravity"),
        ("x-young-router-antigravity-tool-media", "3"),
    ];

    let old_image = json!({
        "type":"image_url",
        "image_url":{"url":format!("data:image/png;base64,{}", png_base64(120, 90))}
    });
    let tool_image = json!({
        "type":"image_url",
        "image_url":{"url":format!("data:image/png;base64,{}", png_base64(80, 60))}
    });
    let payload = json!({
        "model":"chat",
        "messages":[
            {"role":"user","content":[
                {"type":"text","text":"Finish work from the local source"},
                old_image.clone()
            ]},
            {"role":"assistant","content":null,"tool_calls":[{
                "id":"read",
                "type":"function",
                "function":{"name":"read_file","arguments":"{}"}
            }]},
            {"role":"tool","tool_call_id":"read","content":"{\"text\":\"the local source\"}"},
            {"role":"user","content":[
                {"type":"text","text":"Supplemental figures"},
                tool_image.clone()
            ]},
            {"role":"assistant","content":"Ready"},
            {"role":"user","content":"continue"}
        ],
        "tools":[{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}],
        "proxy_server_request":{"headers":{"x-ignore":"already handled"}}
    });

    let response = post_with_headers(
        &enabled,
        "/v1/chat/completions",
        &antigravity_headers,
        &payload,
    )
    .await;
    assert_eq!(response.status(), 200);
    let rewritten = received.recv().await.unwrap();
    let messages = rewritten["messages"].as_array().unwrap();
    let opener = messages[0]["content"].as_array().unwrap();
    assert_eq!(opener.len(), 3, "{rewritten}");
    assert_eq!(opener[0]["text"], "Finish work from the local source");
    assert_eq!(
        opener[1]["text"],
        "[Image IMG-001 omitted | unnamed | user upload | turn 1 | 120×90]"
    );
    assert_eq!(opener[2]["text"], ANTIGRAVITY_NOTE_EN);
    assert_eq!(messages[1], payload["messages"][1]);
    assert_eq!(messages[2], payload["messages"][2]);
    let supplemental = messages[3]["content"].as_array().unwrap();
    assert_eq!(supplemental.len(), 2, "{rewritten}");
    assert_eq!(supplemental[0]["text"], "Supplemental figures");
    assert_eq!(
        supplemental[1]["text"],
        "[Image IMG-002 omitted | unnamed | tool result image | turn 1 | 80×60]"
    );
    assert_eq!(messages[4], payload["messages"][4]);
    assert_eq!(messages[5], payload["messages"][5]);
    assert_eq!(rewritten["tools"], payload["tools"]);
    assert_eq!(
        rewritten["proxy_server_request"],
        payload["proxy_server_request"]
    );
    assert_eq!(rewritten.to_string().matches("need IMG-").count(), 1);
    assert!(!rewritten.to_string().contains("To look again"));
    assert!(!rewritten.to_string().contains("Young Router"));
    assert!(!rewritten.to_string().contains("漾路由"));

    let mut noted_payload = payload.clone();
    noted_payload["messages"][0]["content"] = json!([
        {"type":"text","text":"Finish work from the local source"},
        {"type":"text","text":ANTIGRAVITY_NOTE_EN},
        old_image
    ]);
    let response = post_with_headers(
        &enabled,
        "/v1/chat/completions",
        &antigravity_headers,
        &noted_payload,
    )
    .await;
    assert_eq!(response.status(), 200);
    let rewritten_again = received.recv().await.unwrap();
    assert_eq!(
        rewritten_again["messages"][0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|part| part["text"] == ANTIGRAVITY_NOTE_EN)
            .count(),
        1,
        "{rewritten_again}"
    );
    assert!(
        !rewritten_again["messages"]
            .to_string()
            .contains("image_url")
    );

    let response = post_with_headers(
        &enabled,
        "/v1/chat/completions",
        &[("user-agent", "openai-python/2.0.0")],
        &payload,
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(received.recv().await.unwrap(), payload);

    let disabled = launch_with_runtime_settings(
        &config,
        "YOUNG_ROUTER_ANTIGRAVITY_IMAGE_CONTEXT_ENABLED=0\nYOUNG_ROUTER_AUTO_STREAM_NON_STREAMING=false\n",
    );
    let response = post_with_headers(
        &disabled,
        "/v1/chat/completions",
        &antigravity_headers,
        &payload,
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(received.recv().await.unwrap(), payload);
    task.abort();
}
