use super::*;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
struct Captured {
    content_type: String,
    body: Vec<u8>,
}

#[derive(Clone)]
struct Upstream {
    calls: Arc<Mutex<Vec<Captured>>>,
    status: StatusCode,
    refusal: String,
    retry_refusal: Option<String>,
    accept_json: bool,
    escaped_refusal: bool,
}

async fn capture(State(upstream): State<Upstream>, headers: HeaderMap, body: Bytes) -> Response {
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let call_number = {
        let mut calls = upstream.calls.lock().unwrap();
        calls.push(Captured {
            content_type: content_type.clone(),
            body: body.to_vec(),
        });
        calls.len()
    };
    if content_type == "application/json" && upstream.accept_json {
        return Json(json!({
            "id":"vid_json",
            "object":"video",
            "status":"queued",
            "created_at":1
        }))
        .into_response();
    }
    if upstream.escaped_refusal {
        return (
            upstream.status,
            [("content-type", "application/json")],
            r#"{"error":{"message":"\u8bf7\u63d0\u4ea4 JSON \u7d20\u6750\u94fe\u63a5 (request id: abc)"}}"#,
        )
            .into_response();
    }
    let refusal = if call_number > 1 {
        upstream
            .retry_refusal
            .as_deref()
            .unwrap_or(&upstream.refusal)
    } else {
        &upstream.refusal
    };
    (upstream.status, Json(json!({"error":{"message":refusal}}))).into_response()
}

struct Case {
    refusal: &'static str,
    status: StatusCode,
    accept_json: bool,
    expected_calls: usize,
}

async fn run_refusal_case(
    case: Case,
    retry_refusal: Option<&str>,
) -> (Vec<Captured>, String, Option<Value>, Option<Value>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let upstream = Upstream {
        calls: calls.clone(),
        status: case.status,
        refusal: case.refusal.to_owned(),
        retry_refusal: retry_refusal.map(str::to_owned),
        accept_json: case.accept_json,
        escaped_refusal: case.refusal.starts_with("请提交"),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(capture).with_state(upstream.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Video\n",
            "    litellm_params: {{model: openai/test-video, api_key: test-key, api_base: http://{}/v1}}\n",
            "    model_info: {{mode: video_generation, id: e5f6a7b8}}\n"
        ),
        addr
    ));
    let response = server
        .http
        .post(format!("{}/v1/videos", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Video",
            "prompt":"Keep first frame and identity",
            "seconds":"5"
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    let cookie = server.login_cookie().await;
    let audit = server
        .ipc(&cookie, "logs", json!({"tab":"route-trace"}))
        .await;
    let trace = audit["result"]["log"]["records"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["event"] == "video_json_serialization_retry")
                .cloned()
        });
    let raw_trace = fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str::<Value>(payload).ok())
        .find(|row| row["event"] == "video_json_serialization_retry");
    let captured = calls.lock().unwrap().clone();
    task.abort();
    assert_eq!(
        captured.len(),
        case.expected_calls,
        "{} status={:?} body={text}",
        case.refusal,
        case.status
    );
    assert!(captured[0].content_type.starts_with("multipart/form-data;"));
    if case.expected_calls == 2 {
        assert_eq!(captured[1].content_type, "application/json");
        assert_eq!(
            serde_json::from_slice::<Value>(&captured[1].body).unwrap(),
            json!({
                "model":"test-video",
                "prompt":"Keep first frame and identity",
                "seconds":"5"
            })
        );
        if case.accept_json {
            assert_eq!(status, StatusCode::OK, "{text}");
        } else {
            let expected_refusal = retry_refusal.unwrap_or(case.refusal);
            assert_eq!(status, case.status, "{text}");
            assert!(text.contains(expected_refusal), "{text}");
        }
    } else {
        assert_eq!(status, case.status, "{text}");
        assert!(text.contains(case.refusal), "{text}");
    }
    (captured, text, trace, raw_trace)
}

#[tokio::test]
async fn video_json_retry_only_follows_the_three_format_refusals_at_status_400() {
    let cases = [
        Case {
            refusal: "this video model requires JSON references",
            status: StatusCode::BAD_REQUEST,
            accept_json: true,
            expected_calls: 2,
        },
        Case {
            refusal: "VIDEO_JSON_INVALID: invalid JSON body",
            status: StatusCode::BAD_REQUEST,
            accept_json: true,
            expected_calls: 2,
        },
        Case {
            refusal: "请提交 JSON 素材链接 (request id: abc)",
            status: StatusCode::BAD_REQUEST,
            accept_json: true,
            expected_calls: 2,
        },
        Case {
            refusal: "this video model requires JSON references",
            status: StatusCode::BAD_REQUEST,
            accept_json: false,
            expected_calls: 2,
        },
        Case {
            refusal: "reference_image_urls requires public HTTPS URLs",
            status: StatusCode::BAD_REQUEST,
            accept_json: false,
            expected_calls: 1,
        },
        Case {
            refusal: "unsupported video reference field",
            status: StatusCode::BAD_REQUEST,
            accept_json: false,
            expected_calls: 1,
        },
        Case {
            refusal: "this video model requires JSON references",
            status: StatusCode::BAD_GATEWAY,
            accept_json: false,
            expected_calls: 1,
        },
    ];
    for case in cases {
        run_refusal_case(case, None).await;
    }
}

#[tokio::test]
async fn video_json_retry_returns_the_second_response_body() {
    let (captured, text, _, _) = run_refusal_case(
        Case {
            refusal: "this video model requires JSON references",
            status: StatusCode::BAD_REQUEST,
            accept_json: false,
            expected_calls: 2,
        },
        Some("json retry rejected for another reason"),
    )
    .await;
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[1].content_type, "application/json");
    assert!(
        text.contains("json retry rejected for another reason"),
        "{text}"
    );
    assert!(!text.contains("requires JSON references"), "{text}");
}

#[tokio::test]
async fn video_json_retry_records_trace_and_decodes_escaped_refusal_text() {
    let (_, _, trace, raw_trace) = run_refusal_case(
        Case {
            refusal: "请提交 JSON 素材链接 (request id: abc)",
            status: StatusCode::BAD_REQUEST,
            accept_json: true,
            expected_calls: 2,
        },
        None,
    )
    .await;
    let trace = trace.expect("video_json_serialization_retry trace");
    assert_eq!(trace["event"], "video_json_serialization_retry");
    assert!(trace.get("public_model").is_none());
    assert_eq!(trace["detail"], "reason=upstream_requires_json");
    assert!(trace.get("status_code").is_none());

    let raw_trace = raw_trace.expect("raw video_json_serialization_retry trace");
    assert_eq!(raw_trace["event"], "video_json_serialization_retry");
    assert_eq!(raw_trace["model"], "test-video");
    assert_eq!(raw_trace["status_code"], 400);
    assert_eq!(raw_trace["reason"], "upstream_requires_json");
    assert!(raw_trace.get("model_group").is_none());
}

async fn reference_upstream(
    State(state): State<Arc<Mutex<Vec<Captured>>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    state.lock().unwrap().push(Captured {
        content_type,
        body: body.to_vec(),
    });
    Json(json!({
        "id":"vid_reference",
        "object":"video",
        "status":"queued",
        "created_at":1
    }))
    .into_response()
}

#[tokio::test]
async fn video_json_reference_fields_are_sent_as_json_on_the_first_attempt() {
    let references = [
        json!({
            "first_frame":"https://example.com/scene.png",
            "reference_images":["https://example.com/person.png","https://example.com/outfit.png"]
        }),
        json!({
            "image_list":[
                {"image_url":"https://example.com/scene.png","type":"first_frame"},
                {"image_url":"https://example.com/person.png"}
            ],
            "video_list":[{"video_url":"https://example.com/motion.mp4"}]
        }),
        json!({
            "images":["https://example.com/person.png"],
            "videos":["https://example.com/source.mp4"],
            "audios":["https://example.com/voice.mp3"]
        }),
    ];
    let calls = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(reference_upstream)
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server::start(&format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Video\n",
            "    litellm_params: {{model: openai/test-video, api_key: test-key, api_base: http://{}/v1}}\n",
            "    model_info: {{mode: video_generation, id: e5f6a7b8}}\n"
        ),
        addr
    ));
    for reference in &references {
        let response = server
            .http
            .post(format!("{}/v1/videos", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model":"Video",
                "prompt":"Keep first frame and identity",
                "seconds":"5",
                "extra_body":reference
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    let calls = calls.lock().unwrap().clone();
    assert_eq!(calls.len(), references.len());
    for (call, reference) in calls.iter().zip(&references) {
        assert_eq!(call.content_type, "application/json");
        let mut expected = json!({
            "model":"test-video",
            "prompt":"Keep first frame and identity",
            "seconds":"5"
        });
        for (key, value) in reference.as_object().unwrap() {
            expected[key] = value.clone();
        }
        assert_eq!(
            serde_json::from_slice::<Value>(&call.body).unwrap(),
            expected
        );
    }
    task.abort();
}

#[tokio::test]
async fn video_json_binary_upload_and_input_reference_keep_the_original_error() {
    for (field, json_input) in [
        ("input_reference", false),
        ("file", false),
        ("input_reference", true),
    ] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let upstream = Upstream {
            calls: calls.clone(),
            status: StatusCode::BAD_REQUEST,
            refusal: "this video model requires JSON references".into(),
            retry_refusal: None,
            accept_json: true,
            escaped_refusal: false,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().fallback(capture).with_state(upstream);
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let server = Server::start(&format!(
            concat!(
                "general_settings: {{master_key: client}}\n",
                "model_list:\n",
                "  - model_name: Video\n",
                "    litellm_params: {{model: openai/test-video, api_key: test-key, api_base: http://{}/v1}}\n",
                "    model_info: {{mode: video_generation, id: e5f6a7b8}}\n"
            ),
            addr
        ));
        let response = if json_input {
            server
                .http
                .post(format!("{}/v1/videos", server.base))
                .bearer_auth("client")
                .json(&json!({
                    "model":"Video",
                    "prompt":"Keep first frame and identity",
                    "seconds":"5",
                    field:"data:image/png;base64,AAAA"
                }))
                .send()
                .await
                .unwrap()
        } else {
            server
                .http
                .post(format!("{}/v1/videos", server.base))
                .bearer_auth("client")
                .multipart(
                    reqwest::multipart::Form::new()
                        .text("model", "Video")
                        .text("prompt", "Keep first frame and identity")
                        .text("seconds", "5")
                        .part(
                            field,
                            reqwest::multipart::Part::bytes(vec![0x89, b'P', b'N', b'G'])
                                .file_name("frame.png")
                                .mime_str("image/png")
                                .unwrap(),
                        ),
                )
                .send()
                .await
                .unwrap()
        };
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, 400, "{field} {json_input} {body}");
        assert!(body.contains("requires JSON references"), "{body}");
        assert_eq!(calls.lock().unwrap().len(), 1, "{field} {json_input}");
        task.abort();
    }
}
