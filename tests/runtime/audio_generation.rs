use super::*;
use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
struct Captured {
    method: String,
    path: String,
    query: Option<String>,
    headers: HeaderMap,
    body: Value,
}

#[derive(Clone)]
struct MockState {
    base: String,
    requests: Arc<Mutex<Vec<Captured>>>,
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn json_response(status: StatusCode, payload: Value) -> Response {
    (status, axum::Json(payload)).into_response()
}

fn bytes_response(content_type: &'static str, content: &'static [u8]) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, "inline; filename=\"clip.mp3\"")
        .body(Body::from(content))
        .unwrap()
}

async fn upstream_fallback(
    State(state): State<MockState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let parsed = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    state.requests.lock().unwrap().push(Captured {
        method: method.as_str().to_owned(),
        path: uri.path().to_owned(),
        query: uri.query().map(str::to_owned),
        headers: headers.clone(),
        body: parsed.clone(),
    });
    match (method.as_str(), uri.path()) {
        ("POST", "/v1/task/submit") => json_response(
            StatusCode::OK,
            json!({"id":"audio_task", "status":"queued"}),
        ),
        ("GET", "/v1/task/audio_task") => json_response(
            StatusCode::OK,
            json!({"id":"audio_task", "status":"completed",
                "outputs":[format!("{}/v1/tasks/task_same/content",state.base)]}),
        ),
        ("POST", "/v1/audio/generations") => {
            let prompt = parsed["prompt"].as_str().unwrap_or_default();
            if prompt == "provider-error" {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"error":{"message":"reference audio must be 2-30 seconds"}}),
                );
            }
            let task = match prompt {
                "wait" => "task_wait",
                "failed" => "task_failed",
                "unsafe" => "task_unsafe",
                "bad-redirect" => "task_bad_redirect",
                "large" => "task_large",
                "same" => "task_same",
                "with-result-url" => "task_result",
                _ => "task_abc",
            };
            let mut payload = json!({"id":task,"status":"queued","progress":0});
            if prompt == "with-result-url" {
                payload["result_url"] =
                    json!(format!("{}/v1/internal/tasks/{task}/content", state.base));
            }
            json_response(StatusCode::ACCEPTED, payload)
        }
        ("GET", path) if path.starts_with("/v1/audio/generations/") => {
            let id = path.rsplit('/').next().unwrap_or_default();
            let payload = match id {
                "task_wait" => json!({"id":id,"status":"in_progress","progress":40}),
                "task_failed" => json!({
                    "id":id,
                    "status":"failed",
                    "error":{"message":"bad reference"}
                }),
                "task_unsafe" => json!({
                    "id":id,
                    "status":"completed",
                    "result_url":"http://evil.test/audio.mp3"
                }),
                "task_bad_redirect" => json!({
                    "id":id,
                    "status":"completed",
                    "result_url":format!("{}/v1/tasks/task_bad_redirect/content", state.base)
                }),
                "task_large" => json!({
                    "id":id,
                    "status":"completed",
                    "result_url":format!("{}/v1/tasks/task_large/content", state.base)
                }),
                "task_same" => json!({
                    "id":id,
                    "status":"completed",
                    "result_url":"tasks/task_same/content"
                }),
                "task_abc" => json!({
                    "id":id,
                    "status":"completed",
                    "progress":100,
                    "result_url":format!(
                        "{}/v1/tasks/task_abc/artifacts/output/content",
                        state.base
                    )
                }),
                _ => return json_response(StatusCode::NOT_FOUND, json!({"detail":"not found"})),
            };
            json_response(StatusCode::OK, payload)
        }
        ("GET", "/v1/tasks/task_abc/artifacts/output/content") => Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, "/v1/tasks/task_abc/final.mp3?token=abc")
            .body(Body::empty())
            .unwrap(),
        ("GET", "/v1/tasks/task_abc/final.mp3") => bytes_response("audio/mpeg", b"ID3test-audio"),
        ("GET", "/v1/tasks/task_same/content") => bytes_response("audio/wav", b"RIFFsame-audio"),
        ("GET", "/v1/tasks/task_bad_redirect/content") => Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, "http://127.0.0.1:1/evil.mp3")
            .body(Body::empty())
            .unwrap(),
        ("GET", "/v1/tasks/task_large/content") => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "audio/mpeg")
            .body(Body::from(vec![b'a'; 129 * 1024 * 1024]))
            .unwrap(),
        _ => json_response(
            StatusCode::NOT_FOUND,
            json!({"detail":"unexpected mock route"}),
        ),
    }
}

async fn start_upstream() -> (MockState, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = MockState {
        base: format!("http://{addr}"),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .fallback(upstream_fallback)
        .with_state(state.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (state, task)
}

fn encode_audio_task(deployment: &str, model: &str, upstream: &str) -> String {
    let raw = format!(
        "{{\"v\":1,\"d\":{},\"m\":{},\"i\":{}}}",
        serde_json::to_string(deployment).unwrap(),
        serde_json::to_string(model).unwrap(),
        serde_json::to_string(upstream).unwrap()
    );
    format!(
        "aud_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw.as_bytes())
    )
}

fn decode_audio_task(id: &str) -> Value {
    let encoded = id.strip_prefix("aud_").expect("aud_ prefix");
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .expect("base64 task");
    serde_json::from_slice(&raw).expect("task JSON")
}

fn audio_config(base: &str) -> String {
    format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Voice\n",
            "    litellm_params:\n",
            "      model: openai/MF-SeedAudio-1.5-Video\n",
            "      api_key: upstream-secret\n",
            "      api_base: {base}/v1\n",
            "      extra_headers:\n",
            "        X-Provider-Marker: routing-header\n",
            "    model_info: {{id: a1b2c3d4, mode: audio_generation}}\n",
        ),
        base = base
    )
}

#[tokio::test]
async fn ephone_task_keeps_exact_model_and_uses_task_status_for_download() {
    let (mock, upstream_task) = start_upstream().await;
    let config = audio_config(&mock.base)
        .replace("MF-SeedAudio-1.5-Video", "Vendor/Voice-v4")
        .replace(
            "mode: audio_generation",
            "mode: audio_generation, audio_task_protocol: ephone",
        );
    let server = Server::start(&config);
    let endpoint = format!("{}/v1/audio/generations", server.base);
    let created: Value = server
        .http
        .post(&endpoint)
        .bearer_auth("client")
        .json(&json!({"model":"Voice", "input":{"text":"test", "voice_id":"one"}}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap();
    assert_eq!(decode_audio_task(id)["i"], "audio_task");
    let status: Value = server
        .http
        .get(format!("{endpoint}/{id}"))
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["id"], id);
    assert_eq!(status["status"], "completed");
    assert_eq!(status["result_url"], format!("{endpoint}/{id}/content"));
    let media = server
        .http
        .get(status["result_url"].as_str().unwrap())
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(&media[..], b"RIFFsame-audio");
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].path, "/v1/task/submit");
    assert_eq!(
        requests[0].body,
        json!({"model":"Vendor/Voice-v4", "input":{"text":"test", "voice_id":"one"}})
    );
    assert_eq!(requests[1].path, "/v1/task/audio_task");
    assert_eq!(requests[2].path, "/v1/task/audio_task");
    assert_eq!(requests[3].path, "/v1/tasks/task_same/content");
    upstream_task.abort();
}

#[tokio::test]
async fn audio_generation_create_status_download_and_errors_match_contract() {
    let (mock, upstream_task) = start_upstream().await;
    let server = Server::start(&audio_config(&mock.base));

    let created = server
        .http
        .post(format!("{}/v1/audio/generations", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Voice",
            "mode":"voice_text",
            "prompt":"用 @audio1 为 @video1 配音",
            "audios":["https://files.test/voice.wav"],
            "videos":["https://files.test/clip.mp4"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 202);
    let created_payload: Value = created.json().await.unwrap();
    let public_id = created_payload["id"].as_str().unwrap().to_owned();
    let decoded = decode_audio_task(&public_id);
    assert_eq!(decoded["d"], "a1b2c3d4");
    assert_eq!(decoded["m"], "Voice");
    assert_eq!(decoded["i"], "task_abc");
    let captured = mock.requests.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].method, "POST");
    assert_eq!(captured[0].path, "/v1/audio/generations");
    assert_eq!(
        header_value(&captured[0].headers, "authorization"),
        Some("Bearer upstream-secret")
    );
    assert_eq!(
        header_value(&captured[0].headers, "x-provider-marker"),
        Some("routing-header")
    );
    assert_eq!(
        header_value(&captured[0].headers, "content-type"),
        Some("application/json")
    );
    assert_eq!(captured[0].body["model"], "MF-SeedAudio-1.5-Text");
    assert_eq!(captured[0].body["mode"], "voice_text");
    assert_eq!(captured[0].body["prompt"], "用 @audio1 为 @video1 配音");
    assert_eq!(
        captured[0].body["audios"],
        json!(["https://files.test/voice.wav"])
    );
    assert_eq!(
        captured[0].body["videos"],
        json!(["https://files.test/clip.mp4"])
    );

    let bare = server
        .http
        .post(format!("{}/audio/generations", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Voice",
            "mode":"voice_translation",
            "prompt":"translate"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bare.status(), 202);
    let captured = mock.requests.lock().unwrap().clone();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[1].body["model"], "MF-SeedAudio-1.5-Translation");

    let rewritten = server
        .http
        .post(format!("{}/v1/audio/generations", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Voice","prompt":"with-result-url"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rewritten.status(), 202);
    let rewritten: Value = rewritten.json().await.unwrap();
    let rewritten_id = rewritten["id"].as_str().unwrap();
    assert_eq!(
        rewritten["result_url"],
        format!(
            "{}/v1/audio/generations/{}/content",
            server.base, rewritten_id
        )
    );
    let captured = mock.requests.lock().unwrap().clone();
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[2].body["model"], "MF-SeedAudio-1.5-Video");

    let upstream_error = server
        .http
        .post(format!("{}/v1/audio/generations", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Voice","prompt":"provider-error"}))
        .send()
        .await
        .unwrap();
    assert_eq!(upstream_error.status(), 400);
    assert_eq!(
        upstream_error.json::<Value>().await.unwrap(),
        json!({"error":{"message":"reference audio must be 2-30 seconds"}})
    );
    assert_eq!(mock.requests.lock().unwrap().len(), 4);

    let status = server
        .http
        .get(format!("{}/v1/audio/generations/{public_id}", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(status.status(), 200);
    let status_payload: Value = status.json().await.unwrap();
    assert_eq!(status_payload["id"], public_id);
    assert_eq!(status_payload["progress"], 100);
    let content_url = status_payload["result_url"].as_str().unwrap().to_owned();
    assert_eq!(
        content_url,
        format!("{}/v1/audio/generations/{public_id}/content", server.base)
    );
    let captured = mock.requests.lock().unwrap().clone();
    assert_eq!(captured.len(), 5);
    assert_eq!(captured[4].method, "GET");
    assert_eq!(captured[4].path, "/v1/audio/generations/task_abc");
    assert_eq!(
        header_value(&captured[4].headers, "authorization"),
        Some("Bearer upstream-secret")
    );
    assert_eq!(
        header_value(&captured[4].headers, "x-provider-marker"),
        Some("routing-header")
    );
    assert_eq!(header_value(&captured[4].headers, "content-type"), None);

    let downloaded = server
        .http
        .get(&content_url)
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(downloaded.status(), 200);
    assert_eq!(downloaded.headers()["content-type"], "audio/mpeg");
    assert_eq!(downloaded.headers()["cache-control"], "private, max-age=0");
    assert_eq!(
        downloaded.headers()["content-disposition"],
        "inline; filename=\"clip.mp3\""
    );
    assert_eq!(downloaded.bytes().await.unwrap().as_ref(), b"ID3test-audio");
    let captured = mock.requests.lock().unwrap().clone();
    assert_eq!(captured.len(), 8);
    assert_eq!(captured[5].path, "/v1/audio/generations/task_abc");
    assert_eq!(
        captured[6].path,
        "/v1/tasks/task_abc/artifacts/output/content"
    );
    assert_eq!(captured[7].path, "/v1/tasks/task_abc/final.mp3");
    assert_eq!(captured[7].query.as_deref(), Some("token=abc"));
    for request in &captured[5..8] {
        assert_eq!(
            header_value(&request.headers, "authorization"),
            Some("Bearer upstream-secret")
        );
        assert_eq!(
            header_value(&request.headers, "x-provider-marker"),
            Some("routing-header")
        );
    }

    let wait_id = encode_audio_task("a1b2c3d4", "Voice", "task_wait");
    let not_ready = server
        .http
        .get(format!(
            "{}/v1/audio/generations/{wait_id}/content",
            server.base
        ))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(not_ready.status(), 409);
    assert_eq!(not_ready.headers()["retry-after"], "5");
    let body: Value = not_ready.json().await.unwrap();
    assert_eq!(body["error"]["code"], "audio_not_ready");
    assert_eq!(
        body["error"]["message"],
        "Audio task is not complete yet (status: in_progress). Poll the status endpoint again."
    );

    let failed_id = encode_audio_task("a1b2c3d4", "Voice", "task_failed");
    let failed = server
        .http
        .get(format!(
            "{}/v1/audio/generations/{failed_id}/content",
            server.base
        ))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 409);
    let body: Value = failed.json().await.unwrap();
    assert_eq!(body["error"]["code"], "audio_task_failed");
    assert_eq!(body["error"]["message"], "bad reference");

    let same_id = encode_audio_task("a1b2c3d4", "Voice", "task_same");
    let same = server
        .http
        .get(format!(
            "{}/v1/audio/generations/{same_id}/content",
            server.base
        ))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(same.status(), 200);
    assert_eq!(same.headers()["content-type"], "audio/wav");
    assert_eq!(same.bytes().await.unwrap().as_ref(), b"RIFFsame-audio");

    let unsafe_id = encode_audio_task("a1b2c3d4", "Voice", "task_unsafe");
    let unsafe_result = server
        .http
        .get(format!(
            "{}/v1/audio/generations/{unsafe_id}/content",
            server.base
        ))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(unsafe_result.status(), 502);
    let body: Value = unsafe_result.json().await.unwrap();
    assert_eq!(body["error"]["code"], "audio_download_url_invalid");
    assert_eq!(
        body["error"]["message"],
        "The provider returned an unsafe audio download URL."
    );

    let bad_redirect_id = encode_audio_task("a1b2c3d4", "Voice", "task_bad_redirect");
    let bad_redirect = server
        .http
        .get(format!(
            "{}/v1/audio/generations/{bad_redirect_id}/content",
            server.base
        ))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_redirect.status(), 502);
    let body: Value = bad_redirect.json().await.unwrap();
    assert_eq!(body["error"]["code"], "audio_download_url_invalid");
    assert_eq!(
        body["error"]["message"],
        "The provider redirected the audio download to an unsafe URL."
    );

    let large_id = encode_audio_task("a1b2c3d4", "Voice", "task_large");
    let large = server
        .http
        .get(format!(
            "{}/v1/audio/generations/{large_id}/content",
            server.base
        ))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(large.status(), 502);
    let body: Value = large.json().await.unwrap();
    assert_eq!(body["error"]["code"], "audio_result_too_large");
    assert_eq!(
        body["error"]["message"],
        "The audio result exceeds the 128 MiB limit."
    );

    let before = mock.requests.lock().unwrap().len();
    let tampered = encode_audio_task("a1b2c3d4", "Other", "task_abc");
    let rejected = server
        .http
        .get(format!("{}/v1/audio/generations/{tampered}", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 404);
    let body: Value = rejected.json().await.unwrap();
    assert_eq!(body["error"]["code"], "audio_task_not_found");
    assert_eq!(mock.requests.lock().unwrap().len(), before);

    let malformed = server
        .http
        .get(format!("{}/v1/audio/generations/aud_bad", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 400);
    let body: Value = malformed.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invalid_audio_task_id");
    assert_eq!(body["error"]["param"], "task_id");
    assert_eq!(mock.requests.lock().unwrap().len(), before);

    upstream_task.abort();
}

#[tokio::test]
async fn audio_generation_validates_method_auth_json_and_size_before_upstream() {
    let (mock, upstream_task) = start_upstream().await;
    let base_config = audio_config(&mock.base);
    let raw = format!(
        "{base_config}  - model_name: Chat\n    litellm_params: {{model: openai/chat, api_key: k, api_base: '{upstream}/v1'}}\n    model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        upstream = mock.base
    );
    let server = Server::start(&raw);
    let endpoint = format!("{}/v1/audio/generations", server.base);

    let unauthorized = server
        .http
        .post(&endpoint)
        .json(&json!({"model":"Voice","prompt":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);
    let body: Value = unauthorized.json().await.unwrap();
    assert_eq!(body["error"]["type"], "auth_error");

    let wrong_create_method = server
        .http
        .get(&endpoint)
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_create_method.status(), 405);
    assert_eq!(wrong_create_method.headers()["allow"], "POST");

    let status_id = encode_audio_task("a1b2c3d4", "Voice", "task_abc");
    let wrong_status_method = server
        .http
        .post(format!("{endpoint}/{status_id}"))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_status_method.status(), 405);
    assert_eq!(wrong_status_method.headers()["allow"], "GET");

    let invalid_json = server
        .http
        .post(&endpoint)
        .bearer_auth("client")
        .header("content-type", "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_json.status(), 400);
    let body: Value = invalid_json.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invalid_json");
    assert_eq!(body["error"]["message"], "Request body must be valid JSON.");

    let array_json = server
        .http
        .post(&endpoint)
        .bearer_auth("client")
        .json(&json!([]))
        .send()
        .await
        .unwrap();
    assert_eq!(array_json.status(), 400);
    let body: Value = array_json.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invalid_json");
    assert_eq!(
        body["error"]["message"],
        "Request body must be a JSON object."
    );

    let no_model = server
        .http
        .post(&endpoint)
        .bearer_auth("client")
        .json(&json!({"prompt":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_model.status(), 400);
    let body: Value = no_model.json().await.unwrap();
    assert_eq!(body["error"]["code"], "missing_model");
    assert_eq!(body["error"]["param"], "model");

    let no_prompt = server
        .http
        .post(&endpoint)
        .bearer_auth("client")
        .json(&json!({"model":"Voice","prompt":"  "}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_prompt.status(), 400);
    let body: Value = no_prompt.json().await.unwrap();
    assert_eq!(body["error"]["code"], "missing_prompt");
    assert_eq!(body["error"]["param"], "prompt");
    assert_eq!(
        body["error"]["message"],
        "`prompt` must be a non-empty string."
    );

    let not_audio = server
        .http
        .post(&endpoint)
        .bearer_auth("client")
        .json(&json!({"model":"Chat","prompt":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(not_audio.status(), 400);
    let body: Value = not_audio.json().await.unwrap();
    assert_eq!(body["error"]["code"], "not_audio_generation_model");
    assert_eq!(
        body["error"]["message"],
        "Model 'Chat' is not a configured audio-generation route."
    );

    let too_large = server
        .http
        .post(&endpoint)
        .bearer_auth("client")
        .header("content-type", "application/json")
        .body(vec![b' '; 2 * 1024 * 1024 + 1])
        .send()
        .await
        .unwrap();
    assert_eq!(too_large.status(), 413);
    let body: Value = too_large.json().await.unwrap();
    assert_eq!(body["error"]["code"], "request_too_large");
    assert_eq!(
        body["error"]["message"],
        "Request body exceeds the 2 MiB limit."
    );

    let no_redirect = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let redirect = no_redirect
        .get(format!("{endpoint}/"))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(redirect.status(), 307);
    assert_eq!(redirect.headers()["location"], "/v1/audio/generations");

    assert_eq!(mock.requests.lock().unwrap().len(), 0);
    upstream_task.abort();
}
