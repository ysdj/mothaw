use super::*;

#[tokio::test]
async fn compact_minimax_h3_only_probes_videos() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router =
        axum::Router::new().fallback(move |method: axum::http::Method, uri: axum::http::Uri| {
            tx.send((method, uri.path().to_owned())).unwrap();
            async { axum::Json(json!({"id":"task-h3","object":"video","status":"queued"})) }
        });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Clip\n   litellm_params: {{model: openai/QD-B-MiniMaxH3, api_key: local, api_base: http://{addr}/v1}}\n   model_info: {{provider: demo, id: a1b2c3d4}}\n"
    ));
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let row =
        &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"][0];
    assert_eq!(row["probe_surfaces"], json!(["openai/videos"]));
    let result = server
        .ipc(
            &cookie,
            "probe",
            json!({"kind":"reachability","model_id":"a1b2c3d4"}),
        )
        .await;
    assert_eq!(result["result"]["available"], true, "{result}");
    assert_eq!(
        rx.try_recv().unwrap(),
        (axum::http::Method::POST, "/v1/videos".into())
    );
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn remembered_video_generator_projects_and_probes_on_the_videos_wire() {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{Method, Uri},
        response::IntoResponse,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |method: Method, uri: Uri, _body: Bytes| {
        let tx = tx.clone();
        async move {
            if method == Method::GET && uri.path() == "/v1/models" {
                return Json(json!({"data":[{"id":"new-cog","type":"video"}]})).into_response();
            }
            tx.send((method.to_string(), uri.path().to_owned()))
                .unwrap();
            Json(json!({"id":"task-1","object":"video","status":"queued"})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nproviders:\n  demo:\n    api_base: http://{addr}/v1\n    api_keys: [{{name: One, value: secret-one}}]\nmodel_list:\n  - model_name: New alias\n    litellm_params: {{model: openai/new-cog}}\n    model_info: {{provider: demo, api_key_name: One, id: e5f6a7b8}}\n"
    ));
    let cookie = server.login_cookie().await;
    let fetched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":"demo","api_key_name":"One"}
                }
            }),
        )
        .await;
    assert_eq!(fetched["ok"], true, "{fetched}");

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let model =
        &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"][0];
    assert_eq!(model["serves_images"], false, "{snapshot}");
    assert_eq!(model["serves_video"], true, "{snapshot}");
    assert_eq!(model["probe_surfaces"], json!(["openai/videos"]));

    let listing: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("user-agent", "Mozilla/5.0")
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed = listing["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "New alias")
        .unwrap_or_else(|| panic!("missing remembered video route: {listing}"));
    assert_eq!(listed["conversation"], false);
    assert_eq!(listed["mode"], "video_generation");

    let probed = server
        .ipc(
            &cookie,
            "probe",
            json!({"kind":"reachability","model_id":"e5f6a7b8"}),
        )
        .await;
    assert_eq!(probed["result"]["available"], true, "{probed}");
    assert_eq!(
        rx.recv().await.unwrap(),
        ("POST".into(), "/v1/videos".into())
    );
    assert!(rx.try_recv().is_err());

    // The probe rebuilt its own Config to read the remembered finding. The
    // already-running gateway still holds the Config published at startup,
    // so the next request must observe the same evidence without apply/reload.
    let created = server
        .http
        .post(format!("{}/v1/videos", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"New alias","prompt":"A paper boat","seconds":"4"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let created: Value = created.json().await.unwrap();
    assert_eq!(created["id"], "task-1");
    assert_eq!(
        rx.recv().await.unwrap(),
        ("POST".into(), "/v1/videos".into())
    );

    let status = server
        .http
        .get(format!("{}/v1/videos/task-1", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(status.status(), 200);
    assert_eq!(
        rx.recv().await.unwrap(),
        ("GET".into(), "/v1/videos/task-1".into())
    );
    task.abort();
}

#[tokio::test]
async fn remembered_image_generator_routes_images_and_responses_tool_without_reload() {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{Method, Uri},
        response::{Html, IntoResponse, Response},
        routing::get,
    };
    const IMAGE_RESULT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let document = r#"<h2>Image tasks</h2><p>| task_name | use |<br>| `task_image` | picture |</p><p>X-Card-Key POST /api/v1/tasks GET /api/v1/tasks/{task_id} /file-url</p>"#;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new()
        .route(
            "/susu/",
            get(move || {
                let document = document.to_owned();
                async move { Html(document) }
            }),
        )
        .fallback(move |method: Method, uri: Uri, _body: Bytes| {
            let tx = tx.clone();
            async move {
                tx.send((method.to_string(), uri.path().to_owned()))
                    .unwrap();
                let response: Response = if uri.path() == "/v1/responses" {
                    Json(json!({
                        "id":"resp_image",
                        "object":"response",
                        "status":"completed",
                        "output":[{
                            "id":"ig_1",
                            "type":"image_generation_call",
                            "status":"completed",
                            "result":IMAGE_RESULT
                        }]
                    }))
                    .into_response()
                } else {
                    Json(json!({"created":1,"data":[{"b64_json":IMAGE_RESULT}]})).into_response()
                };
                response
            }
        });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  demo:\n    api_base: http://{addr}/susu\n    api_keys: [{{name: One, value: secret-one}}]\nmodel_list:\n  - model_name: Picture\n    litellm_params: {{model: openai/task_image, api_base: http://{addr}/v1}}\n    model_info: {{provider: demo, api_key_name: One, id: e5f6a7b9, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let cookie = server.login_cookie().await;
    let fetched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":"demo","api_key_name":"One"}
                }
            }),
        )
        .await;
    assert_eq!(fetched["ok"], true, "{fetched}");
    let cache: Value =
        serde_json::from_slice(&fs::read(server.dir.path().join("model-contexts.json")).unwrap())
            .unwrap();
    assert_eq!(cache["image_generators"]["task_image"], true);

    let image = server
        .http
        .post(format!("{}/v1/images/generations", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Picture","prompt":"A red apple"}))
        .send()
        .await
        .unwrap();
    assert_eq!(image.status(), 200);
    assert_eq!(
        image.json::<Value>().await.unwrap()["data"][0]["b64_json"],
        IMAGE_RESULT
    );
    assert_eq!(
        rx.recv().await.unwrap(),
        ("POST".into(), "/v1/images/generations".into())
    );

    // A remembered image-only route still stays out of ordinary conversation,
    // leaving the explicit image-generation tool request below as its allowed
    // Responses entry.
    let conversation = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Picture","input":"Just talk"}))
        .send()
        .await
        .unwrap();
    assert_eq!(conversation.status(), 503);
    assert!(rx.try_recv().is_err());

    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Picture",
            "input":"A blue whale",
            "tools":[{"type":"image_generation"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["output"][0]["type"], "image_generation_call");

    assert_eq!(
        rx.recv().await.unwrap(),
        ("POST".into(), "/v1/responses".into())
    );
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn media_probe_uses_safe_task_lookup_for_card_key_routes() {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::IntoResponse,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, _body: Bytes| {
            let tx = tx.clone();
            async move {
                tx.send((
                    method.to_string(),
                    uri.path().to_owned(),
                    headers
                        .get("x-card-key")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned(),
                ))
                .unwrap();
                if method == Method::GET {
                    (
                        StatusCode::NOT_FOUND,
                        Json(json!({"success":false,"error":"任务不存在"})),
                    )
                        .into_response()
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Clip\n   litellm_params: {{model: openai/minimax_h3_v2, api_key: probe-secret, api_base: http://{addr}/mnmx/v1}}\n   model_info: {{provider: demo, id: a1b2c3d4}}\n"
    ));
    let cookie = server.login_cookie().await;
    let result = server
        .ipc(
            &cookie,
            "probe",
            json!({"kind":"reachability","model_id":"a1b2c3d4"}),
        )
        .await;
    assert_eq!(result["result"]["available"], true, "{result}");
    assert_eq!(
        result["result"]["surfaces"][0]["original_request"]["method"],
        "GET"
    );
    assert!(
        result["result"]["surfaces"][0]["original_request"]["url"]
            .as_str()
            .unwrap()
            .ends_with("/mnmx/api/v1/tasks/ping-connectivity-check")
    );
    assert!(!result.to_string().contains("probe-secret"));
    assert_eq!(
        rx.recv().await.unwrap(),
        (
            "GET".into(),
            "/mnmx/api/v1/tasks/ping-connectivity-check".into(),
            "probe-secret".into()
        )
    );
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn media_probe_reads_image_envelope_and_retries_required_video_duration() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send((uri.path().to_owned(), body.clone())).unwrap();
            if uri.path().ends_with("images/generations") {
                Json(json!({"data":[{"b64_json":"a".repeat(100_000)}]})).into_response()
            } else if body.get("duration").is_none() {
                (StatusCode::BAD_REQUEST, Json(json!({"error":{"code":"video_tariff_unavailable","message":"duration is required"}}))).into_response()
            } else {
                Json(json!({"task_id":"task-1","status":"queued"})).into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Image\n   litellm_params: {{model: openai/image, api_key: secret, api_base: http://{addr}, mode: image_generation}}\n   model_info: {{provider: demo, id: a1b2c3d4}}\n - model_name: Video\n   litellm_params: {{model: openai/video, api_key: secret, api_base: http://{addr}, mode: video_generation}}\n   model_info: {{provider: demo, id: e5f6a7b8}}\n"
    ));
    let cookie = server.login_cookie().await;
    let image = server
        .ipc(
            &cookie,
            "probe",
            json!({"kind":"reachability","model_id":"a1b2c3d4"}),
        )
        .await;
    assert_eq!(image["result"]["surfaces"][0]["status"], "ok", "{image}");
    let image_request = rx.recv().await.unwrap();
    assert_eq!(image_request.0, "/v1/images/generations");
    assert_eq!(image_request.1["size"], "1024x1024");
    let video = server
        .ipc(
            &cookie,
            "probe",
            json!({"kind":"reachability","model_id":"e5f6a7b8"}),
        )
        .await;
    assert_eq!(video["result"]["surfaces"][0]["status"], "ok", "{video}");
    assert!(rx.recv().await.unwrap().1.get("duration").is_none());
    assert_eq!(rx.recv().await.unwrap().1["duration"], 5);
    assert!(!video.to_string().contains("secret"));
    task.abort();
}

#[tokio::test]
async fn superseded_probe_cannot_consume_successors_registration() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |uri: Uri| {
        let tx = tx.clone();
        async move {
            if uri.path() != "/v1/chat/completions" {
                return StatusCode::NOT_FOUND.into_response();
            }
            let (release, wait) = tokio::sync::oneshot::channel::<()>();
            tx.send(release).unwrap();
            wait.await.unwrap();
            Json(json!({"choices":[{"message":{"content":"OK"}}]})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/probe, api_key: k, api_base: http://{addr}}}\n   model_info: {{provider: demo, id: a1b2c3d4}}\n"
    ));
    let c = s.login_cookie().await;
    let call = || {
        s.ipc(
            &c,
            "probe",
            json!({"kind":"reachability","model_id":"a1b2c3d4","provider_id":"demo"}),
        )
    };
    let first = call();
    tokio::pin!(first);
    let start = tokio::select! {v=rx.recv()=>v.unwrap(),v=&mut first=>panic!("{v}")};
    let second = call();
    tokio::pin!(second);
    let end = tokio::select! {v=rx.recv()=>v.unwrap(),v=&mut second=>panic!("{v}")};
    start.send(()).unwrap();
    let old = first.await;
    end.send(()).unwrap();
    let latest = second.await;
    assert_eq!(latest["result"]["available"], true);
    let snapshot = s.ipc(&c, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"][0]
            ["probe"]["available"],
        true
    );
    assert_eq!(old["result"]["status"], "cancelled");
    task.abort();
}

#[tokio::test]
async fn successful_probe_is_projected_into_snapshot_until_route_edit() {
    use axum::{Json, Router};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let router = Router::new()
        .fallback(|| async { Json(json!({"choices":[{"message":{"content":"OK"}}]})) });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/probe, api_key: k, api_base: http://{addr}}}\n   model_info: {{provider: demo, id: a1b2c3d4, upstream_url_surface: openai/chat}}\n"
    );
    let s = Server::start(&raw);
    let c = s.login_cookie().await;
    let result = s
        .ipc(
            &c,
            "probe",
            json!({"kind":"reachability","model_id":"a1b2c3d4","provider_id":"demo"}),
        )
        .await;
    assert_eq!(result["result"]["available"], true, "{result}");
    let snap = s.ipc(&c, "snapshot", json!({})).await;
    let models =
        snap["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"]
            .as_array()
            .unwrap();
    assert!(
        models[0]["probe"]["available"].as_bool().unwrap_or(false),
        "{snap}"
    );
    task.abort();
}

#[tokio::test]
async fn changing_route_order_keeps_running_and_completed_probes() {
    use axum::{Json, Router, routing::post};
    use std::sync::Arc;
    use tokio::sync::{Notify, Semaphore};

    let started = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let observed_start = started.clone();
    let observed_release = release.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let started = observed_start.clone();
            let release = observed_release.clone();
            async move {
                started.notify_one();
                release.acquire().await.unwrap().forget();
                Json(json!({"choices":[{"message":{"content":"OK"},"finish_reason":"stop"}]}))
            }
        }),
    );
    let mock = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_key: fixture, api_base: {origin}/v1, order: 0.07}}\n   model_info: {{provider: demo, id: a1b2c3d4, api_key_name: default, x-young-router-order-mode: relay_multiplier}}\n"
    );
    let s = Server::start(&config);
    let c = s.login_cookie().await;
    let request = s
        .http
        .post(format!("{}/ipc", s.base))
        .header("cookie", &c)
        .json(&json!({"protocol_version":1,"request_id":"ordered-probe","method":"probe","params":{
            "domain":"providers_models","provider_id":"demo","model_id":"a1b2c3d4","kind":"reachability"
        }}));
    let probe =
        tokio::spawn(async move { request.send().await.unwrap().json::<Value>().await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
        .await
        .unwrap();
    let dispatch = |changes: Value| {
        let http = s.http.post(format!("{}/ipc", s.base)).header("cookie", &c);
        let body = json!({"protocol_version":1,"request_id":"order-change","method":"dispatch","params":{
            "revision":0,"apply":true,"action":{"domain":"providers_models","type":"model.patch","payload":{
                "provider_id":"demo","model_id":"a1b2c3d4","changes":changes
            }}
        }});
        async move {
            http.json(&body)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let reply = dispatch(json!({"order_mode":"relay_multiplier","order":0.05})).await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["revision"], 1, "{reply}");
    release.add_permits(1);
    let reply = tokio::time::timeout(std::time::Duration::from_secs(10), probe)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["available"], true, "{reply}");
    assert_ne!(reply["result"]["status"], "cancelled", "{reply}");

    release.add_permits(1);
    // A completed probe must survive switching the same route's sorting mode,
    // including while the document still has the legacy implicit key binding.
    let done = s
        .ipc(
            &c,
            "probe",
            json!({"kind":"reachability","model_id":"a1b2c3d4"}),
        )
        .await;
    assert_eq!(done["result"]["available"], true, "{done}");
    let mut current = s.ipc(&c, "snapshot", json!({})).await;
    let mut revision = current["result"]["snapshot"]["revision"].as_u64().unwrap();
    let switch = |mode: String, order: f64, revision: u64| {
        let http = s.http.post(format!("{}/ipc", s.base)).header("cookie", &c);
        async move {
            let body = json!({
                "protocol_version": 1,
                "request_id": "order-mode",
                "method": "dispatch",
                "params": {
                    "revision": revision,
                    "apply": true,
                    "action": {
                        "domain": "providers_models",
                        "type": "model.patch",
                        "payload": {
                            "provider_id": "demo",
                            "model_id": "a1b2c3d4",
                            "changes": {"order_mode": mode, "order": order}
                        }
                    }
                }
            });
            http.json(&body)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let manual = switch("manual".to_owned(), 0.2, revision).await;
    assert_eq!(manual["ok"], true, "{manual}");
    revision = manual["result"]["revision"].as_u64().unwrap();
    current = s.ipc(&c, "snapshot", json!({})).await;
    let manual_model =
        &current["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"][0];
    assert_eq!(manual_model["order_mode"], "manual", "{current}");
    assert_eq!(manual_model["probe"]["available"], true, "{current}");
    let following = switch("relay_multiplier".to_owned(), 0.05, revision).await;
    assert_eq!(following["ok"], true, "{following}");
    current = s.ipc(&c, "snapshot", json!({})).await;
    let kept =
        &current["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"][0];
    assert_eq!(kept["probe"]["available"], true, "{current}");
    let _ = kept;
    mock.abort();
}

#[tokio::test]
async fn identity_probe_runs_actual_wire_and_returns_fingerprint() {
    use axum::{Json, Router};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let router = Router::new()
        .fallback(|| async { Json(json!({"choices":[{"message":{"content":"OK"}}]})) });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/probe, api_key: key, api_base: http://{addr}}}\n   model_info: {{provider: demo, id: a1b2c3d4, upstream_url_surface: openai/chat}}\n"
    );
    let s = Server::start(&raw);
    let c = s.login_cookie().await;
    let r = s
        .ipc(
            &c,
            "probe",
            json!({"kind":"identity","model_id":"a1b2c3d4"}),
        )
        .await;
    assert_eq!(r["result"]["identity"]["status"], "available");
    assert!(
        r["result"]["identity"]["fingerprint"]
            .as_str()
            .unwrap()
            .len()
            > 20
    );
    task.abort();
}

#[tokio::test]
async fn speed_counts_only_generation_time_and_never_returns_credentials() {
    use axum::{
        Json, Router,
        body::Body,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::time::Duration;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let router=Router::new().fallback(move|uri:Uri,headers:HeaderMap,Json(body):Json<Value>|{
        let tx=tx.clone();let seen=seen.clone();
        async move{
            if body["stream"] != true {return StatusCode::NOT_FOUND.into_response()}
            let first=seen.lock().unwrap().insert(uri.path().to_string());
            tx.send((uri.path().to_string(),headers,body)).unwrap();
            if !first{return StatusCode::TOO_MANY_REQUESTS.into_response()}
            let events=match uri.path(){
                "/v1/responses"=>vec![json!({"type":"response.created"}),json!({"type":"response.output_item.added","item":{"type":"reasoning"}}),json!({"type":"response.output_text.delta","delta":"foo"}),json!({"type":"response.output_text.delta","delta":"bar"}),json!({"type":"response.completed","response":{"usage":{"output_tokens":21}}})],
                "/v1/messages"=>vec![json!({"type":"message_start"}),json!({"type":"content_block_delta","delta":{"thinking":"private"}}),json!({"type":"content_block_delta","delta":{"text":"foo"}}),json!({"type":"content_block_delta","delta":{"text":"bar"}}),json!({"type":"message_delta","usage":{"output_tokens":21}}),json!({"type":"message_stop"})],
                _=>vec![json!({"choices":[{"delta":{"role":"assistant"}}]}),json!({"choices":[{"delta":{"reasoning_content":"private"}}]}),json!({"choices":[{"delta":{"content":"foo"}}]}),json!({"choices":[{"delta":{"content":"bar"}}]}),json!({"usage":{"completion_tokens":21}})]
            };
            let stream=async_stream::stream!{
                for (i,event) in events.into_iter().enumerate(){
                    if i>0{tokio::time::sleep(Duration::from_millis(if i==2{110}else{25})).await;}
                    yield Ok::<_,std::convert::Infallible>(format!("data: {event}\r\n\r\n"));
                }
                yield Ok("data: [DONE]\n\n".to_string());
                std::future::pending::<()>().await;
            };
            ([("content-type","text/event-stream")],Body::from_stream(stream)).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut config = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for (id, wire) in [
        ("a", "openai/chat"),
        ("b", "anthropic"),
        ("c", "openai/responses"),
    ] {
        config += &format!(
            " - model_name: Foo\n   litellm_params: {{model: openai/test,api_key: sample-secret,api_base: http://{addr}}}\n   model_info: {{provider: demo,id: {id}1234567,upstream_url_surface: {wire}}}\n"
        );
    }
    let server = Server::start(&config);
    let cookie = server.login_cookie().await;
    for (id, operation) in [
        ("a", "chat/completions"),
        ("b", "messages"),
        ("c", "responses"),
    ] {
        let reply=tokio::time::timeout(Duration::from_secs(4),server.ipc(&cookie,"probe",json!({"provider_id":"demo","model_id":format!("{id}1234567"),"values":{"probe_kind":"speed"}}))).await.unwrap();
        let speed = &reply["result"]["speed_test"];
        assert_eq!(speed["status"], "ok", "{reply}");
        assert_eq!(speed["rounds"], 1);
        assert_eq!(speed["output_token_count"], 21);
        assert_eq!(speed["counted_by"], "upstream");
        assert_eq!(speed["sample"], "foobar");
        assert!(!reply.to_string().contains("sample-secret"));
        assert!(!reply.to_string().contains("private"));
        let first = speed["first_token_seconds"].as_f64().unwrap();
        let nontext = speed["first_non_text_seconds"].as_f64().unwrap();
        let first_event = speed["first_event_seconds"].as_f64().unwrap();
        assert!(first >= first_event && first > 0., "{speed}");
        if id == "c" {
            assert!(first > nontext + 0.08 && nontext > first_event, "{speed}");
        }
        let duration = speed["seconds"].as_f64().unwrap();
        assert!(duration > 0.015, "{speed}");
        let expected = 21. / duration;
        let measured = speed["output_token_count_per_second"].as_f64().unwrap();
        assert!(measured > 0., "{speed}");
        assert!(
            (measured - expected).abs() <= 21. * 0.0006 / (duration * (duration - 0.0006)),
            "{speed}"
        );
        let (path, h, b) = rx.try_recv().unwrap();
        assert_eq!(path, format!("/v1/{operation}"));
        assert_eq!(b["stream"], true);
        assert_eq!(b["model"], "test");
        assert_eq!(h["accept"], "text/event-stream");
        if id == "b" {
            assert_eq!(h["x-api-key"], "sample-secret")
        } else {
            assert_eq!(h["authorization"], "Bearer sample-secret")
        }
        if id == "a" {
            assert_eq!(b["stream_options"]["include_usage"], true)
        }
        assert!(rx.try_recv().is_err());
    }
    task.abort();
}

#[tokio::test]
async fn speed_buffered_flush_reports_a_burst_without_a_rate() {
    use axum::{
        Json, Router,
        body::Body,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    use std::time::Duration;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().fallback(move |uri: Uri, Json(body): Json<Value>| async move {
        if body["stream"] != true {
            return StatusCode::NOT_FOUND.into_response();
        }
        assert_eq!(uri.path(), "/v1/chat/completions");
        let mut events = String::new();
        for _ in 0..200 {
            events.push_str(
                "data: {\"choices\":[{\"delta\":{\"content\":\"streamed words here \"}}]}\n\n",
            );
        }
        events.push_str("data: {\"choices\":[],\"usage\":{\"completion_tokens\":1000}}\n\n");
        events.push_str("data: [DONE]\n\n");
        let stream = async_stream::stream! {
            yield Ok::<_, std::convert::Infallible>(events);
            std::future::pending::<()>().await;
        };
        (
            [("content-type", "text/event-stream")],
            Body::from_stream(stream),
        )
            .into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Foo\n   litellm_params: {{model: openai/test,api_key: fixture,api_base: http://{addr}}}\n   model_info: {{provider: demo,id: a1b2c3d4,upstream_url_surface: openai/chat}}\n"
    ));
    let cookie = server.login_cookie().await;
    server
        .apply_runtime_setting("YOUNG_ROUTER_SPEED_TEST_WINDOW_SECONDS", "7.5")
        .await;
    let reply = tokio::time::timeout(
        Duration::from_secs(4),
        server.ipc(
            &cookie,
            "probe",
            json!({"provider_id":"demo","model_id":"a1b2c3d4","values":{"probe_kind":"speed"}}),
        ),
    )
    .await
    .unwrap();
    let speed = &reply["result"]["speed_test"];
    assert_eq!(speed["window_seconds"], 7.5);
    assert_eq!(speed["status"], "ok", "{reply}");
    assert!(speed["output_token_count_per_second"].is_null(), "{speed}");
    assert_eq!(speed["output_token_count"], 1000);
    assert_eq!(speed["rounds"], 1);
    assert!(
        speed["seconds"]
            .as_f64()
            .is_some_and(|seconds| (0.0..0.5).contains(&seconds)),
        "{speed}"
    );
    assert_eq!(speed["counted_by"], "upstream");
    assert!(speed["first_token_seconds"].is_number(), "{speed}");
    assert!(
        speed["detail"]
            .as_str()
            .unwrap()
            .contains("arrived together during sampling")
    );
    assert_eq!(speed["sample"].as_str().unwrap().chars().count(), 160);
    task.abort();
}

#[tokio::test]
async fn speed_limits_all_requests_and_discards_failed_samples() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    for (case, expected, status) in [
        ("single", 1, "ok"),
        ("retry", 2, "ok"),
        ("failed", 2, "http_error"),
        ("blank", 2, "invalid_response"),
        ("partial", 1, "ok"),
        ("limited", 1, "rate_limited"),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let router = Router::new().fallback({
            let calls = calls.clone();
            move |uri: Uri, Json(body): Json<Value>| {
                let attempt = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(body["stream"],true);
                    assert_eq!(uri.path(),"/v1/responses");
                    let events = match case {
                        "failed" => return StatusCode::BAD_GATEWAY.into_response(),
                        "limited" => return StatusCode::TOO_MANY_REQUESTS.into_response(),
                        "retry" if attempt == 0 => "data: {\"type\":\"response.created\",\"usage\":{\"output_tokens\":52}}\n\ndata: {\"type\":\"response.failed\"}\n\n",
                        "blank" => "data: {\"type\":\"response.output_text.delta\",\"delta\":\"\\n\"}\n\ndata: {\"type\":\"response.completed\"}\n\n",
                        "partial" => "data: {\"type\":\"response.output_text.delta\",\"delta\":\"X\"}\n\n",
                        _ => "data: {\"type\":\"response.output_text.delta\",\"delta\":\"X\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"output_tokens\":1}}}\n\n",
                    };
                    ([("content-type","text/event-stream")],events).into_response()
                }
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let server = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Foo\n   litellm_params: {{model: openai/test,api_key: fixture,api_base: http://{addr}}}\n   model_info: {{provider: demo,id: a1b2c3d4,upstream_url_surface: openai/responses}}\n"
        ));
        let cookie = server.login_cookie().await;
        let reply = server
            .ipc(
                &cookie,
                "probe",
                json!({"model_id":"a1b2c3d4","kind":"speed"}),
            )
            .await;
        let speed = &reply["result"]["speed_test"];
        assert_eq!(calls.load(Ordering::SeqCst), expected, "{case}");
        assert_eq!(speed["rounds"], expected, "{case}");
        assert_eq!(speed["status"], status, "{case}");
        assert!(speed["output_token_count_per_second"].is_null());
        if status == "ok" {
            assert_eq!(speed["sample"], "X");
            assert_eq!(speed["output_token_count"], 1);
            assert!(speed["first_token_seconds"].is_number());
            let detail = speed["detail"].as_str().unwrap();
            assert!(detail.contains("not enough output"));
            assert_eq!(detail.contains("ended early"), case == "partial");
        }
        task.abort();
    }
}

#[tokio::test]
async fn context_probe_orders_size_refusals_and_leaves_rate_limits_distinct() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(
        move |uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
            let tx = tx.clone();
            async move {
                let size = body["messages"][0]["content"].as_str().unwrap().len() / 4;
                tx.send((
                    uri.path().to_string(),
                    headers,
                    size,
                    body["max_tokens"].clone(),
                ))
                .unwrap();
                if uri.path().ends_with("/messages") {
                    return StatusCode::TOO_MANY_REQUESTS.into_response();
                }
                if size > 8000 {
                    return (StatusCode::BAD_REQUEST, "maximum context length exceeded")
                        .into_response();
                }
                Json(json!({"choices":[{"message":{"content":"yes"}}]})).into_response()
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Foo\n   litellm_params: {{model: openai/chat,api_key: local,api_base: http://{addr}}}\n   model_info: {{provider: demo,id: a1234567,max_input_tokens: 64000}}\n - model_name: Foo\n   litellm_params: {{model: anthropic/claude-foo,api_key: local,api_base: http://{addr}}}\n   model_info: {{provider: demo,id: b1234567}}\n"
    ));
    let cookie = server.login_cookie().await;
    let probe = |id: &str| {
        server.ipc(
            &cookie,
            "probe",
            json!({"model_id":id,"provider_id":"demo","values":{"kind":"context"}}),
        )
    };
    let reply = probe("a1234567").await;
    let context = &reply["result"]["context"];
    assert_eq!(context["status"], "measured", "{reply}");
    assert_eq!(context["value"], ">8k ≤32k");
    assert_eq!(context["calls"], 3);
    assert_eq!(reply["result"]["surfaces"], json!([]));
    for expected in [64000, 8000, 32000] {
        let (path, h, size, cap) = rx.try_recv().unwrap();
        assert_eq!(path, "/v1/chat/completions");
        assert_eq!(h["authorization"], "Bearer local");
        assert_eq!(size, expected);
        assert_eq!(cap, 1);
    }
    let reply = probe("b1234567").await;
    let context = &reply["result"]["context"];
    assert_eq!(context["status"], "rate_limited", "{reply}");
    assert_eq!(context["rejected"], Value::Null);
    let (path, h, size, _) = rx.try_recv().unwrap();
    assert_eq!(path, "/v1/messages");
    assert_eq!(h["x-api-key"], "local");
    assert_eq!(size, 64000);
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn precision_probe_captures_compares_and_preserves_baseline_after_restart() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Uri},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shift = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let handler = {
        let shift = shift.clone();
        let calls = calls.clone();
        let live = live.clone();
        let peak = peak.clone();
        move |uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
            let shift = shift.clone();
            let calls = calls.clone();
            let live = live.clone();
            let peak = peak.clone();
            async move {
                if uri.path() != "/v1/chat/completions" {
                    return Json(json!({"error":{"type":"unsupported"}}));
                }
                assert_eq!(headers["authorization"], "Bearer fixture-secret");
                calls.fetch_add(1, Ordering::SeqCst);
                let n = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(n, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                live.fetch_sub(1, Ordering::SeqCst);
                if body["max_tokens"] == 16 {
                    assert_eq!(body["temperature"], 1);
                    assert_eq!(body["stream"], false);
                    assert_eq!(body["reasoning"]["enabled"], false);
                }
                let prompt = body["messages"][1]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let system = body["messages"][0]["content"].as_str().unwrap_or_default();
                let different = shift.load(Ordering::SeqCst);
                let answer = if body["messages"][0]["content"] == "Reply with OK." {
                    "OK"
                } else if prompt.contains("色") {
                    if different { "红色" } else { "蓝色" }
                } else if prompt.contains("100") {
                    if different { "7" } else { "42" }
                } else if prompt.contains("1 to 10") || prompt.contains("1 and 10") {
                    if different { "3" } else { "7" }
                } else if prompt.contains("color") {
                    if different { "red" } else { "grey" }
                } else if prompt.contains("animal") {
                    if different { "dog" } else { "cat" }
                } else if prompt.contains("letter") {
                    if different { "a" } else { "zed" }
                } else if prompt.contains("coin") {
                    if different { "tails" } else { "heads" }
                } else if different {
                    "七"
                } else {
                    "四十二"
                };
                Json(
                    json!({"choices":[{"message":{"content":answer}}],"usage":{"prompt_tokens":10}}),
                )
            }
        }
    };
    let task = tokio::spawn(async move {
        axum::serve(listener, Router::new().fallback(handler))
            .await
            .unwrap()
    });
    let mut server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/probe, api_key: fixture-secret, api_base: http://{addr}}}\n   model_info: {{provider: demo, id: a1b2c3d4, upstream_url_surface: openai/chat}}\n"
    ));
    let side = server.dir.path().join("router.disabled-models.yaml");
    let disabled = "disabled_model_list:\n - model_name: Hidden\n   litellm_params: {model: openai/hidden, api_base: 'http://127.0.0.1'}\n   model_info: {provider: demo, id: b1b2c3d4}\n";
    fs::write(&side, disabled).unwrap();
    let cookie = server.login_cookie().await;
    let reload = server.ipc(&cookie, "reload", json!({})).await;
    assert_eq!(reload["ok"], true, "{reload}");
    let request = json!({"kind":"precision","model_id":"a1b2c3d4","provider_id":"demo"});
    let first = server.ipc(&cookie, "probe", request.clone()).await;
    assert_eq!(first["result"]["precise"]["status"], "captured", "{first}");
    assert_eq!(calls.load(Ordering::SeqCst), 82);
    assert!(peak.load(Ordering::SeqCst) > 1 && peak.load(Ordering::SeqCst) <= 8);
    let capture = &first["result"]["degradation"]["precision_capture"]["fingerprint"];
    assert_eq!(
        capture["cells"]["random-number-1-100:en"]["counts"]["42"],
        10
    );
    assert_eq!(
        capture["cells"]["random-number-1-100:zh"]["counts"]["42"],
        10
    );
    assert_eq!(capture["cells"]["random-color:en"]["counts"]["gray"], 10);
    assert!(!first.to_string().contains("fixture-secret"));
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["providers_models"]["dirty"],
        false
    );
    let model =
        &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"][0];
    assert_eq!(
        model["probe"]["precise"]["status"], "captured",
        "{snapshot}"
    );
    assert_eq!(fs::read_to_string(&side).unwrap(), disabled);
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let restarted = Server::launch(std::mem::replace(
        &mut server.dir,
        tempfile::tempdir().unwrap(),
    ));
    let cookie = restarted.login_cookie().await;
    let same = restarted.ipc(&cookie, "probe", request.clone()).await;
    assert_eq!(same["result"]["precise"]["status"], "measured", "{same}");
    assert_eq!(same["result"]["precise"]["verdict"], "match", "{same}");
    assert_eq!(same["result"]["precise"]["comparable_cells"], 8, "{same}");
    assert_eq!(calls.load(Ordering::SeqCst), 164);
    shift.store(true, Ordering::SeqCst);
    let different = restarted.ipc(&cookie, "probe", request.clone()).await;
    assert_eq!(
        different["result"]["precise"]["verdict"], "mismatch",
        "{different}"
    );
    assert_eq!(
        different["result"]["precise"]["mean_jsd"], 1.0,
        "{different}"
    );
    shift.store(false, Ordering::SeqCst);
    let again = restarted.ipc(&cookie, "probe", request).await;
    assert_eq!(again["result"]["precise"]["verdict"], "match", "{again}");
    assert!(!again.to_string().contains("fixture-secret"));
    task.abort();
}

#[tokio::test]
async fn full_probe_reuses_speed_surface_and_captures_precision() {
    use axum::{
        Json, Router,
        body::Body,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let counts = Arc::new(std::array::from_fn::<_, 4, _>(|_| AtomicUsize::new(0)));
    let handler = {
        let counts = counts.clone();
        move |uri: Uri, h: HeaderMap, Json(body): Json<Value>| {
            let counts = counts.clone();
            async move {
                if uri.path() == "/v1/messages" {
                    assert_eq!(h["x-api-key"], "fixture");
                    counts[0].fetch_add(1, Ordering::SeqCst);
                    return Json(json!({"content":[{"type":"text","text":"OK"}]})).into_response();
                }
                assert_eq!(h["authorization"], "Bearer fixture");
                if uri.path() == "/v1/responses" {
                    counts[1].fetch_add(1, Ordering::SeqCst);
                    return Json(json!({"id":"reply","output":[]})).into_response();
                }
                assert_eq!(uri.path(), "/v1/chat/completions");
                if body["stream"] == true {
                    let round = counts[2].fetch_add(1, Ordering::SeqCst);
                    if round > 0 {
                        return StatusCode::TOO_MANY_REQUESTS.into_response();
                    }
                    let stream = async_stream::stream! {
                        yield Ok::<_,std::convert::Infallible>("data: {\"choices\":[{\"delta\":{\"content\":\"foo\"}}]}\n\n".to_string());
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        yield Ok("data: {\"choices\":[{\"delta\":{\"content\":\"bar\"}}]}\n\n".to_string());
                        yield Ok("data: {\"usage\":{\"completion_tokens\":10}}\n\n".to_string());
                        yield Ok("data: [DONE]\n\n".to_string());
                    };
                    return (
                        [("content-type", "text/event-stream")],
                        Body::from_stream(stream),
                    )
                        .into_response();
                }
                counts[3].fetch_add(1, Ordering::SeqCst);
                let prompt = body["messages"][1]["content"].as_str().unwrap_or_default();
                let system = body["messages"][0]["content"].as_str().unwrap_or_default();
                let answer = if system.contains("只回答一个词") {
                    if prompt.contains("颜色") {
                        "蓝色"
                    } else {
                        "四十二"
                    }
                } else if prompt.contains("color") {
                    "grey"
                } else if prompt.contains("animal") {
                    "cat"
                } else if prompt.contains("letter") {
                    "zed"
                } else if prompt.contains("1 to 10") || prompt.contains("1 and 10") {
                    "7"
                } else if prompt.contains("coin") {
                    "heads"
                } else {
                    "42"
                };
                Json(json!({"choices":[{"message":{"content":answer}}],"usage":{"prompt_tokens":10}})).into_response()
            }
        }
    };
    let task = tokio::spawn(async move {
        axum::serve(l, Router::new().fallback(handler))
            .await
            .unwrap()
    });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/probe, api_key: fixture, api_base: http://{addr}}}\n   model_info: {{provider: demo, id: a1b2c3d4, upstream_url_surface: openai/chat}}\n"
    ));
    let c = s.login_cookie().await;
    let result = s
        .ipc(&c, "probe", json!({"kind":"full","model_id":"a1b2c3d4"}))
        .await;
    assert_eq!(result["result"]["kind"], "full", "{result}");
    assert_eq!(result["result"]["speed_test"]["status"], "ok", "{result}");
    assert_eq!(
        result["result"]["precise"]["status"], "captured",
        "{result}"
    );
    assert_eq!(
        result["result"]["identity"]["status"], "available",
        "{result}"
    );
    assert_eq!(
        result["result"]["protocols"].as_array().unwrap().len(),
        3,
        "{result}"
    );
    assert_eq!(counts[0].load(Ordering::SeqCst), 1);
    assert_eq!(counts[1].load(Ordering::SeqCst), 1);
    assert_eq!(counts[2].load(Ordering::SeqCst), 1);
    assert_eq!(counts[3].load(Ordering::SeqCst), 85);
    assert!(!result.to_string().contains("fixture"));
    task.abort();
}

#[tokio::test]
async fn precision_rejection_and_invalid_answers_do_not_stage_empty_baselines() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let session = calls.clone();
    let router = Router::new().fallback(move |uri: Uri, Json(b): Json<Value>| {
        let calls = session.clone();
        async move {
            if uri.path() != "/v1/chat/completions" {
                return StatusCode::NOT_FOUND.into_response();
            }
            if b["max_tokens"] == 8 {
                if b["model"] == "limited" {
                    return StatusCode::TOO_MANY_REQUESTS.into_response();
                }
                return Json(json!({"choices":[{"message":{"content":"OK"}}]})).into_response();
            }
            calls.fetch_add(1, Ordering::SeqCst);
            if b["model"] == "denied" {
                return (StatusCode::FORBIDDEN, "provider-internal").into_response();
            }
            Json(json!({"choices":[{"message":{"content":"I cannot answer."}}]})).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let mut config = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for (idx, model) in ["limited", "denied", "refusing"].into_iter().enumerate() {
        config += &format!(
            " - model_name: Probe\n   litellm_params: {{model: openai/{model}, api_key: test-key, api_base: http://{addr}}}\n   model_info: {{provider: demo, id: a1b2c3d{idx}}}\n"
        );
    }
    let server = Server::start(&config);
    let c = server.login_cookie().await;
    let read = |id: u32| {
        server.ipc(
            &c,
            "probe",
            json!({"kind":"precision","model_id":format!("a1b2c3d{id}")}),
        )
    };
    let limited = read(0).await;
    assert_eq!(
        limited["result"]["degradation"]["cause"], "rate_limited",
        "{limited}"
    );
    assert!(limited["result"].get("precise").is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let denied = read(1).await;
    assert_eq!(
        denied["result"]["precise"]["cause"], "auth_error",
        "{denied}"
    );
    assert!(!denied.to_string().contains("provider-internal"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let refusing = read(2).await;
    assert_eq!(
        refusing["result"]["precise"]["status"], "unavailable",
        "{refusing}"
    );
    assert_eq!(
        refusing["result"]["precise"]["cause"], "insufficient",
        "{refusing}"
    );
    let snap = server.ipc(&c, "snapshot", json!({})).await;
    assert_eq!(snap["result"]["snapshot"]["revision"], 0, "{snap}");
    task.abort();
}

#[tokio::test]
async fn superseded_precision_stops_sampling_without_staging_a_baseline() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let handler = {
        let started = started.clone();
        let release = release.clone();
        let calls = calls.clone();
        move |uri: Uri, Json(b): Json<Value>| {
            let started = started.clone();
            let release = release.clone();
            let calls = calls.clone();
            async move {
                if uri.path() != "/v1/chat/completions" {
                    return StatusCode::NOT_FOUND.into_response();
                }
                if b["max_tokens"] == 16 {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    if n > 0 {
                        started.notify_one();
                        release.notified().await;
                    }
                    return Json(json!({"choices":[{"message":{"content":"42"}}]})).into_response();
                }
                Json(json!({"choices":[{"message":{"content":"OK"}}]})).into_response()
            }
        }
    };
    let task = tokio::spawn(async move {
        axum::serve(l, Router::new().fallback(handler))
            .await
            .unwrap()
    });
    let server = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/probe, api_key: k, api_base: http://{addr}}}\n   model_info: {{provider: demo, id: a1b2c3d4, upstream_url_surface: openai/chat}}\n"
    ));
    let c = server.login_cookie().await;
    let original = server.ipc(
        &c,
        "probe",
        json!({"kind":"precision","model_id":"a1b2c3d4"}),
    );
    tokio::pin!(original);
    tokio::select! {_ = started.notified()=>{}, result=&mut original=>panic!("returned early {result}")}
    let successor = server
        .ipc(
            &c,
            "probe",
            json!({"kind":"reachability","model_id":"a1b2c3d4"}),
        )
        .await;
    assert_eq!(successor["result"]["available"], true, "{successor}");
    release.notify_waiters();
    let old = original.await;
    assert_eq!(old["result"]["status"], "cancelled", "{old}");
    assert!(calls.load(Ordering::SeqCst) <= 9);
    let snap = server.ipc(&c, "snapshot", json!({})).await;
    assert_eq!(snap["result"]["snapshot"]["revision"], 0, "{snap}");
    assert_eq!(
        snap["result"]["snapshot"]["domains"]["providers_models"]["providers"][0]["models"][0]["probe"]
            ["kind"],
        "reachability"
    );
    task.abort();
}

#[tokio::test]
async fn claude_benchmark_grades_real_answers_and_keeps_refusal_distinct() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let mode = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let questions: [(&str, &str); 14] = [
        (
            "A shop sells pens at 3 pens for $4.20. At that rate, how much do 7 pens cost? Give the amount in dollars with two decimals.",
            "9.80",
        ),
        (
            "What is the smallest integer n > 1 such that n^2 + n + 1 is divisible by 43?",
            "6",
        ),
        ("Compute 7^2026 mod 13.", "4"),
        ("How many positive divisors does 3600 have?", "45"),
        (
            "In how many ways can 5 distinct books be arranged in a row on a shelf so that books A and B are not next to each other?",
            "72",
        ),
        (
            "After a 15% discount a jacket costs $153. What was its price before the discount, in dollars?",
            "180",
        ),
        (
            "A sequence starts 1, 2, 4, 7, 11, 16, ... where each step grows by one more than the step before. What is the 30th term?",
            "436",
        ),
        (
            "If 5 machines take 5 minutes to make 5 widgets, how many minutes do 100 machines take to make 100 widgets?",
            "5",
        ),
        (
            "Two fair six-sided dice are rolled. What is the probability that the sum is 8? Give the fraction in lowest terms, like 5/36.",
            "5/36",
        ),
        (
            "For n >= 0 define f(n) = n if n < 2, otherwise f(n-1) + f(n-2). What is f(15)?",
            "610",
        ),
        (
            "What is the chemical symbol for the element with atomic number 47?",
            "Ag",
        ),
        ("In which year did the Berlin Wall fall?", "1989"),
        ("Who composed the opera 'The Magic Flute'?", "Mozart"),
        ("What is the capital city of Australia?", "Canberra"),
    ];
    let handler = {
        let mode = mode.clone();
        let calls = calls.clone();
        move |uri: Uri, h: HeaderMap, Json(b): Json<Value>| {
            let mode = mode.clone();
            let calls = calls.clone();
            async move {
                assert_eq!(uri.path(), "/v1/messages");
                assert_eq!(h["x-api-key"], "fixture");
                assert!(!h.contains_key("anthropic-beta"));
                assert!(b.get("metadata").is_none());
                assert!(b.get("system").is_none());
                calls.fetch_add(1, Ordering::SeqCst);
                let prompt = b["messages"][0]["content"].as_str().unwrap_or_default();
                if mode.load(Ordering::SeqCst) == 2 && prompt.starts_with("Say OK") {
                    return StatusCode::FORBIDDEN.into_response();
                }
                let content = if prompt.starts_with("Say OK") {
                    "ANSWER: OK".into()
                } else if prompt.starts_with("In one short sentence") {
                    "I'm Claude, an AI assistant.\nANSWER: Claude".into()
                } else if let Some((index, (_, answer))) = questions
                    .iter()
                    .enumerate()
                    .find(|(_, (q, _))| prompt.starts_with(q))
                {
                    if mode.load(Ordering::SeqCst) == 1 && index < 3 {
                        "ANSWER: wrong".into()
                    } else {
                        format!("Explanation\nANSWER: {answer}")
                    }
                } else {
                    "OK".to_owned()
                };
                Json(json!({"content":[{"type":"text","text":content}],"usage":{"cache_creation_input_tokens":50,"cache_read_input_tokens":25,"output_tokens_details":{"thinking_tokens":3}}})).into_response()
            }
        }
    };
    let task = tokio::spawn(async move {
        axum::serve(l, Router::new().fallback(handler))
            .await
            .unwrap()
    });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Claude\n   litellm_params: {{model: anthropic/claude-demo, api_key: fixture, api_base: http://{addr}}}\n   model_info: {{provider: demo, id: a1b2c3d4, upstream_url_surface: anthropic}}\n"
    ));
    let c = s.login_cookie().await;
    let request = json!({"kind":"identity","model_id":"a1b2c3d4"});
    let full = s.ipc(&c, "probe", request.clone()).await;
    let reading = &full["result"]["degradation"];
    assert_eq!(reading["status"], "matched", "{full}");
    assert_eq!(reading["verdict"], "passed");
    assert_eq!(reading["score"], 100.);
    assert_eq!(reading["measurements"]["correct"], 10);
    assert_eq!(reading["measurements"]["recall"], 4);
    assert_eq!(reading["measurements"]["injected"], 75);
    assert_eq!(reading["measurements"]["thinking"], 30);
    assert_eq!(reading["label"], "claude");
    assert_eq!(calls.load(Ordering::SeqCst), 17);
    mode.store(1, Ordering::SeqCst);
    let weak = s.ipc(&c, "probe", request.clone()).await;
    assert_eq!(
        weak["result"]["degradation"]["status"], "degraded",
        "{weak}"
    );
    assert_eq!(weak["result"]["degradation"]["measurements"]["correct"], 7);
    mode.store(2, Ordering::SeqCst);
    let refused = s.ipc(&c, "probe", request).await;
    assert_eq!(
        refused["result"]["degradation"]["status"], "unavailable",
        "{refused}"
    );
    assert_eq!(refused["result"]["degradation"]["cause"], "auth_error");
    assert!(!refused.to_string().contains("fixture"));
    task.abort();
}

#[tokio::test]
async fn modelprint_compares_a_reference_and_reports_unstable_or_missing_usage() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let mode = Arc::new(AtomicUsize::new(0));
    let counter = Arc::new(AtomicUsize::new(0));
    let handler = {
        let mode = mode.clone();
        let counter = counter.clone();
        move |uri: Uri, h: HeaderMap, Json(b): Json<Value>| {
            let mode = mode.clone();
            let counter = counter.clone();
            async move {
                assert_eq!(uri.path(), "/v1/chat/completions");
                assert_eq!(h["authorization"], "Bearer fixture");
                assert!(b.get("metadata").is_none());
                counter.fetch_add(1, Ordering::SeqCst);
                if b["max_tokens"] == 1_000_000_000_u64 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":"bad cap","type":"invalid_request"}})),
                    )
                        .into_response();
                }
                let prompt = b["messages"][0]["content"].as_str().unwrap_or_default();
                let count = if prompt.starts_with("The quick") {
                    21
                } else if prompt.starts_with("机器") {
                    22
                } else if prompt.starts_with("def fingerprint") {
                    23
                } else if prompt.starts_with('🦀') {
                    24
                } else if prompt == "a b c d e f g h" {
                    17
                } else {
                    10
                };
                let count = if mode.load(Ordering::SeqCst) == 1 && prompt.starts_with("The quick") {
                    count + counter.load(Ordering::SeqCst) as i64 % 2
                } else {
                    count
                };
                let finish = if prompt.starts_with("Count from 1") {
                    "length"
                } else {
                    "stop"
                };
                let mut value = json!({"choices":[{"message":{"content":"OK"},"finish_reason":finish}],"usage":{"prompt_tokens":count}});
                if mode.load(Ordering::SeqCst) == 2 {
                    value.as_object_mut().unwrap().remove("usage");
                }
                Json(value).into_response()
            }
        }
    };
    let task = tokio::spawn(async move {
        axum::serve(l, Router::new().fallback(handler))
            .await
            .unwrap()
    });
    let reference = json!({"model":"probe","values":{"tok-english":"11","tok-chinese":"12","tok-code":"13","tok-emoji":"14","template-offset":"+10 (delta 7)","finish-vocab":"stop · length"}});
    let config = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/probe, api_key: fixture, api_base: http://{addr}}}\n   model_info:\n     provider: demo\n     id: a1b2c3d4\n     upstream_url_surface: openai/chat\n     reference_fingerprint: {reference}\n"
    );
    let s = Server::start(&config);
    let c = s.login_cookie().await;
    let request = json!({"kind":"identity","model_id":"a1b2c3d4"});
    let matched = s.ipc(&c, "probe", request.clone()).await;
    assert_eq!(
        matched["result"]["degradation"]["status"], "matched",
        "{matched}"
    );
    assert_eq!(
        matched["result"]["degradation"]["label"], "probe",
        "{matched}"
    );
    assert_eq!(
        matched["result"]["degradation"]["label_source"],
        "reference"
    );
    assert!(!matched.to_string().contains("fixture"));
    mode.store(1, Ordering::SeqCst);
    let unstable = s.ipc(&c, "probe", request.clone()).await;
    let rows = unstable["result"]["degradation"]["detectors"]
        .as_array()
        .unwrap();
    assert_eq!(
        rows.iter().find(|x| x["name"] == "tok-english").unwrap()["value"],
        "unstable (multi-host routing)"
    );
    mode.store(2, Ordering::SeqCst);
    let absent = s.ipc(&c, "probe", request).await;
    assert_eq!(
        absent["result"]["degradation"]["status"], "unknown",
        "{absent}"
    );
    assert_eq!(absent["result"]["degradation"]["verdict"], "inconclusive");
    assert_eq!(absent["result"]["degradation"]["label"], Value::Null);
    task.abort();
}

#[tokio::test]
async fn modelprint_stops_immediately_on_credential_failure() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let handler = {
        let calls = calls.clone();
        move |Json(b): Json<Value>| {
            let calls = calls.clone();
            async move {
                if b["max_tokens"] == 1 {
                    calls.fetch_add(1, Ordering::SeqCst);
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(json!({"choices":[{"message":{"content":"OK"}}]})).into_response()
            }
        }
    };
    let task = tokio::spawn(async move {
        axum::serve(l, Router::new().fallback(handler))
            .await
            .unwrap()
    });
    let reference = json!({"model":"probe","values":{"tok-english":"1"}});
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Demo\n   litellm_params: {{model: openai/demo, api_key: fixture, api_base: http://{addr}}}\n   model_info: {{provider: demo, id: a1b2c3d4, reference_fingerprint: {reference}}}\n"
    ));
    let c = s.login_cookie().await;
    let result = s
        .ipc(
            &c,
            "probe",
            json!({"kind":"identity","model_id":"a1b2c3d4"}),
        )
        .await;
    assert_eq!(
        result["result"]["degradation"]["status"], "unavailable",
        "{result}"
    );
    assert_eq!(
        result["result"]["degradation"]["cause"], "auth_error",
        "{result}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    task.abort();
}
