use super::Server;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, Uri},
    response::IntoResponse,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct Captures(Arc<Mutex<Vec<(String, String, Value)>>>);

async fn task_api(
    State(captures): State<Captures>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    captures
        .0
        .lock()
        .unwrap()
        .push((method.to_string(), uri.path().to_owned(), body.clone()));
    assert!(
        headers
            .get("authorization")
            .is_some_and(|h| h == "Bearer ephone-test-key")
    );
    match (method.as_str(), uri.path()) {
        ("POST", "/v1/images/generations") => axum::Json(json!({"data":[{"url":"https://cdn.example/direct.png"}]})).into_response(),
        ("POST", "/v1/task/submit") if body["model"] == "midjourney-edit" => {
            axum::Json(json!({"id":"MJ-001", "status":"queued"})).into_response()
        }
        ("GET", "/v1/task/MJ-001") => axum::Json(json!({"id":"MJ-001", "status":"completed", "outputs":["https://cdn.example/edit.png"]})).into_response(),
        ("POST", "/v1/task/submit") if body["model"] == "midjourney-upscale" => {
            axum::Json(json!({"id":"MJ-002", "status":"completed", "outputs":["https://cdn.example/up.png"]})).into_response()
        }
        ("POST", "/v1/task/submit") => {
            axum::Json(json!({"id":"ephone_exact:task-1", "status":"queued"})).into_response()
        }
        ("GET", "/v1/task/ephone_exact:task-1") => axum::Json(json!({
            "id":"ephone_exact:task-1", "status":"completed", "progress":100, "usage":{"seconds":9},
            "outputs":[{"id":"959936926239691806","type":"video","url":"https://127.0.0.1/private"},
                       {"id":"../invalid"},{"type":"image","id":"not-video"}]
        }))
        .into_response(),
        _ => (axum::http::StatusCode::NOT_FOUND, "missing").into_response(),
    }
}

#[tokio::test]
async fn ephone_video_uses_task_protocol_and_preserves_exact_id() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captures = Captures(Arc::new(Mutex::new(Vec::new())));
    let upstream = Router::new()
        .fallback(task_api)
        .with_state(captures.clone());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let config = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Video\n   litellm_params: {{model: kling-4.5-preview/text-to-video, api_key: ephone-test-key, api_base: http://{addr}/v1}}\n   model_info: {{id: e5f6a7b8, mode: video_generation, media_task_protocol: ephone}}\n"
    );
    let server = Server::start(&config);
    let created: Value = server.http.post(format!("{}/v1/videos", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Video", "prompt":"scene", "seconds":"9", "aspect_ratio":"9:16", "resolution":"1080p"}))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(created["id"], "ephone_exact:task-1");
    assert_eq!(created["status"], "queued");
    assert_eq!(created["seconds"], "9");

    let status: Value = server
        .http
        .get(format!(
            "{}/v1/videos/{}",
            server.base,
            created["id"].as_str().unwrap()
        ))
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["id"], created["id"]);
    assert_eq!(status["status"], "completed");
    assert_eq!(status["seconds"], "9");
    assert_eq!(status["outputs"], json!([{"id":"959936926239691806"}]));
    let unsafe_content = server
        .http
        .get(format!(
            "{}/v1/videos/ephone_exact:task-1/content",
            server.base
        ))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(unsafe_content.status(), 502);

    let calls = captures.0.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].0, "POST");
    assert_eq!(calls[0].1, "/v1/task/submit");
    assert!(
        calls[0].2
            == json!({
                "model":"kling-4.5-preview/text-to-video",
                "input":{"prompt":"scene","settings":{"duration":9,"aspect_ratio":"9:16","resolution":"1080p"}}
            })
    );
    assert_eq!(calls[1].1, "/v1/task/ephone_exact:task-1");
    assert_eq!(calls[2].1, calls[1].1);
    drop(calls);
    upstream_task.abort();
}

#[tokio::test]
async fn ephone_midjourney_edit_poll_and_reuse_task_id_without_changing_direct_images() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captures = Captures(Arc::new(Mutex::new(Vec::new())));
    let upstream = Router::new()
        .fallback(task_api)
        .with_state(captures.clone());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let mut config = String::from("general_settings: {master_key: client}\nmodel_list:\n");
    for (name, model, marker) in [
        ("Edit", "midjourney-edit", ", media_task_protocol: ephone"),
        ("Up", "midjourney-upscale", ", media_task_protocol: ephone"),
        ("Direct", "plain", ""),
    ] {
        config.push_str(&format!(" - model_name: {name}\n   litellm_params: {{model: openai/{model}, api_key: ephone-test-key, api_base: http://{addr}/v1}}\n   model_info: {{mode: image_generation{marker}}}\n"));
    }
    let server = Server::start(&config);
    let post = |body: Value| {
        server
            .http
            .post(format!("{}/v1/images/generations", server.base))
            .bearer_auth("client")
            .json(&body)
            .send()
    };
    let edit: Value = post(json!({"model":"Edit", "image":"https://cdn.example/source.png", "prompt":"fixture", "response_format":"url"})).await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(edit["task_id"], "MJ-001");
    assert_eq!(edit["data"][0]["url"], "https://cdn.example/edit.png");
    let up: Value = post(json!({"model":"Up", "task_id":edit["task_id"], "index":"2"}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(up["task_id"], "MJ-002");
    let direct: Value = post(json!({"model":"Direct", "prompt":"fixture"}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(direct["data"][0]["url"], "https://cdn.example/direct.png");
    let calls = captures.0.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls[0].2["input"]["image"],
        "https://cdn.example/source.png"
    );
    assert!(calls[0].2["input"].get("images").is_none());
    assert!(calls[0].2["input"].get("response_format").is_none());
    assert_eq!(calls[1].1, "/v1/task/MJ-001");
    assert_eq!(calls[2].2["input"], json!({"task_id":"MJ-001","index":2}));
    assert_eq!(calls[3].1, "/v1/images/generations");
    upstream_task.abort();
}
