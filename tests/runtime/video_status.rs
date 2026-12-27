use super::*;
use axum::{Json, Router, extract::State, http::Method, response::IntoResponse};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn video_status_normalizes_numeric_seconds_end_to_end() {
    let cases = Arc::new(Mutex::new(vec![
        (
            json!({"id":"vid_1","object":"video","status":"in_progress","progress":30,"created_at":1,"seconds":4}),
            json!("4"),
        ),
        (
            json!({"id":"vid_1","object":"video","status":"in_progress","seconds":4.5}),
            json!("4.5"),
        ),
        (
            json!({"id":"vid_1","object":"video","status":"in_progress","seconds":"5"}),
            json!("5"),
        ),
        (
            json!({"id":"vid_1","object":"video","status":"in_progress","seconds":null}),
            Value::Null,
        ),
        (
            json!({"id":"vid_1","object":"video","status":"in_progress","seconds":true}),
            json!(true),
        ),
        (
            json!({"id":"vid_1","object":"video","status":"in_progress","seconds":false}),
            json!(false),
        ),
    ]));
    let index = Arc::new(AtomicUsize::new(0));
    let seen = cases.clone();
    let seen_index = index.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new()
        .fallback(
            move |State((cases, index)): State<(
                Arc<Mutex<Vec<(Value, Value)>>>,
                Arc<AtomicUsize>,
            )>,
                  req: axum::extract::Request| {
                let cases = cases.clone();
                let index = index.clone();
                async move {
                    if req.method() == Method::POST {
                        return Json(json!({"id":"vid_1","object":"video","status":"queued"}))
                            .into_response();
                    }
                    assert_eq!(req.uri().path(), "/v1/videos/vid_1");
                    let cases = cases.lock().unwrap();
                    let slot = index.fetch_add(1, Ordering::SeqCst);
                    Json(cases[slot].0.clone()).into_response()
                }
            },
        )
        .with_state((seen, seen_index));
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Video\n",
            "    litellm_params: {{model: openai/video-model, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{mode: video_generation, id: e5f6a7b8}}\n",
        ),
        addr = addr
    ));
    let create = server
        .http
        .post(format!("{}/v1/videos", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Video","prompt":"demo","seconds":5}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), 200);
    assert_eq!(create.json::<Value>().await.unwrap()["id"], "vid_1");
    let expected_len = cases.lock().unwrap().len();
    for index in 0..expected_len {
        let response = server
            .http
            .get(format!("{}/v1/videos/vid_1", server.base))
            .bearer_auth("client")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let value: Value = response.json().await.unwrap();
        let expected = cases.lock().unwrap()[index].1.clone();
        assert_eq!(value["seconds"], expected, "{value}");
    }
    task.abort();
}

#[tokio::test]
async fn video_status_preserves_non_json_and_non_dict_responses() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let index = Arc::new(AtomicUsize::new(0));
    let upstream = Router::new()
        .fallback(
            move |State(index): State<Arc<AtomicUsize>>, req: axum::extract::Request| {
                let index = index.clone();
                async move {
                    if req.method() == Method::POST {
                        return Json(json!({"id":"vid_1","object":"video","status":"queued"}))
                            .into_response();
                    }
                    let slot = index.fetch_add(1, Ordering::SeqCst);
                    if slot == 0 {
                        return ([("content-type", "text/plain")], "not json at all")
                            .into_response();
                    }
                    ([("content-type", "application/json")], "[1,2,3]").into_response()
                }
            },
        )
        .with_state(index.clone());
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Video\n",
            "    litellm_params: {{model: openai/video-model, api_key: fixture, api_base: http://{addr}/v1}}\n",
            "    model_info: {{mode: video_generation, id: e5f6a7b8}}\n",
        ),
        addr = addr
    ));
    let create = server
        .http
        .post(format!("{}/v1/videos", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Video","prompt":"demo"}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), 200);
    let first = server
        .http
        .get(format!("{}/v1/videos/vid_1", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    assert_eq!(first.text().await.unwrap(), "not json at all");
    let second = server
        .http
        .get(format!("{}/v1/videos/vid_1", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    assert_eq!(second.text().await.unwrap(), "[1,2,3]");
    task.abort();
}
