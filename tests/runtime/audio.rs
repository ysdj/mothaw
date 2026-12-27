use super::*;

fn response_ok() -> Value {
    json!({"id":"resp_1","object":"response","status":"completed","output":[]})
}

fn sse_values(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

fn audio_refusal_sse() -> String {
    concat!(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_upstream\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
        "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_upstream\",\"status\":\"failed\",\"error\":{\"type\":\"invalid_request_error\",\"code\":\"invalid_request_error\",\"message\":\"Audio input is not supported by this model.\"}}}\n\n"
    )
    .to_owned()
}

#[tokio::test]
async fn mislabeled_wav_tool_preview_is_repaired_without_changing_its_bytes() {
    use axum::{Json, Router, extract::State, routing::post};
    use base64::Engine as _;
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/v1/responses",
            post(
                |State(seen): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    seen.lock().unwrap().push(body);
                    Json(response_ok())
                },
            ),
        )
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let wav = vec![
        82, 73, 70, 70, 4, 0, 0, 0, 87, 65, 86, 69, 102, 109, 116, 32,
    ];
    let encoded = base64::engine::general_purpose::STANDARD.encode(&wav);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "Codex Desktop")
        .json(&json!({
            "model":"Probe",
            "input":[
                {"role":"user","content":"Listen to the narration."},
                {"type":"custom_tool_call_output","call_id":"preview","output":[
                    {"type":"input_text","text":"Preview generated"},
                    {"type":"input_audio","audio_url":format!("data:audio/mpeg;base64,{encoded}")}
                ]},
                {"role":"user","content":"Continue."}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = seen.lock().unwrap().clone();
    assert_eq!(body.len(), 1);
    let audio_url = body[0]["input"][1]["output"][1]["audio_url"]
        .as_str()
        .unwrap();
    assert_eq!(audio_url, format!("data:audio/wav;base64,{encoded}"));
    task.abort();
}

#[tokio::test]
async fn historical_tool_audio_is_adapted_and_refused_route_is_remembered() {
    use axum::{
        Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post,
    };
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/v1/responses",
            post(
                |State(seen): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    seen.lock().unwrap().push(body.clone());
                    if body.to_string().contains("\"input_audio\"") {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error":{
                                    "message":"User subscription sharing supports text, image, and file input. Remove unsupported content or use an API key instead.",
                                    "type":"invalid_request_error"
                                }
                            })),
                        )
                            .into_response()
                    } else {
                        Json(response_ok()).into_response()
                    }
                },
            ),
        )
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Probe\n   litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/v1}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let audio = json!({
        "type":"input_audio",
        "audio_url":"data:audio/mpeg;base64,ZmFrZQ=="
    });
    let items = json!([
        {"role":"user","type":"message","content":"sample this music"},
        {"type":"custom_tool_call_output","call_id":"earlier","output":[
            {"type":"input_text","text":"Saved audio preview to a local file"},
            audio
        ]},
        {"role":"user","type":"message","content":"continue"}
    ]);
    let request = json!({
        "model":"Probe",
        "input":items,
        "client_metadata":{"x-codex-turn-metadata":"probe"}
    });
    let first = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    {
        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert!(captured[0].to_string().contains("\"input_audio\""));
        assert!(!captured[1].to_string().contains("\"input_audio\""));
        assert!(
            captured[1]["input"][1]["output"][1]["text"]
                .as_str()
                .unwrap()
                .contains("unavailable on this route")
        );
        assert_eq!(captured[1]["input"][2], captured[0]["input"][2]);
    }
    let second = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    {
        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 3);
        assert!(!captured[2].to_string().contains("\"input_audio\""));
    }
    let current = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "input":[{"role":"user","content":[
                {"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(current.status(), 200);
    let value: Value = current.json().await.unwrap();
    assert_eq!(
        value["output"][0]["content"][0]["text"],
        "The current model has no available route that supports audio input. You can send a transcript or try another model."
    );
    assert_eq!(seen.lock().unwrap().len(), 3);
    task.abort();
}

#[tokio::test]
async fn audio_refusal_moves_to_peer_and_only_audio_requests_skip_it() {
    use axum::{
        Json, Router,
        extract::State,
        http::StatusCode,
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(calls): State<Arc<Mutex<Vec<String>>>>,
             uri: axum::http::Uri,
             Json(body): Json<Value>| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                calls.lock().unwrap().push(route.clone());
                let response: Response =
                    if route == "refuses" && body.to_string().contains("\"input_audio\"") {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error":{"message":"Audio input is not supported by this model."}
                            })),
                        )
                            .into_response()
                    } else {
                        Json(response_ok()).into_response()
                    };
                response
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/refuses/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/supports/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let audio = json!({
        "model":"Probe",
        "input":[{"type":"custom_tool_call_output","call_id":"a","output":[
            {"type":"input_audio","audio_url":"data:audio/mpeg;base64,ZmFrZQ=="}
        ]}]
    });
    let first = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&audio)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let second = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&audio)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    let text = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "input":[{"role":"user","content":"ordinary text"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(text.status(), 200);
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["refuses", "supports", "supports", "refuses"]
    );
    let traces: Vec<Value> = fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect();
    let skipped = traces
        .iter()
        .find(|row| row["event"] == "audio_input_deployments_skipped")
        .unwrap_or_else(|| panic!("missing audio skip trace: {traces:#?}"));
    assert_eq!(skipped["model_group"], "Probe");
    assert_eq!(skipped["deployment_ids"], json!(["a1b2c3d4"]));
    task.abort();
}

#[tokio::test]
async fn all_audio_refusals_return_a_completed_notice_including_streams() {
    use axum::{
        Json, Router,
        http::StatusCode,
        response::{IntoResponse, Response},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |axum::extract::State(calls): axum::extract::State<Arc<AtomicUsize>>| async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let response: Response = (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error":{"message":"Audio input is not supported by this model."}
                    })),
                )
                    .into_response();
                response
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/first/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/second/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let request = json!({
        "model":"Probe",
        "input":[{"role":"user","content":[
            {"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}}
        ]}]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(
        body["output"][0]["content"][0]["text"],
        "The current model has no available route that supports audio input. You can send a transcript or try another model."
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let streamed = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "input":request["input"],
            "stream":true,
            "tool_choice":"required",
            "tools":[{"type":"function","name":"fixture_tool","parameters":{"type":"object"}}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(streamed.status(), 200);
    assert!(
        streamed.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("text/event-stream")
    );
    let text = streamed.text().await.unwrap();
    let events = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    assert_eq!(
        events.last().unwrap()["response"]["output"][0]["phase"],
        "final_answer"
    );
    assert_eq!(
        events
            .iter()
            .map(|event| event["sequence_number"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        (1..=events.len() as u64).collect::<Vec<_>>()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn audio_refusal_memory_reads_runtime_file_changes_immediately() {
    use axum::{
        Json, Router,
        extract::State,
        http::StatusCode,
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(calls): State<Arc<Mutex<Vec<String>>>>,
             uri: axum::http::Uri,
             Json(body): Json<Value>| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                calls.lock().unwrap().push(route.clone());
                let response: Response =
                    if route == "refuses" && body.to_string().contains("\"input_audio\"") {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error":{"message":"Audio input is not supported by this model."}
                            })),
                        )
                            .into_response()
                    } else {
                        Json(response_ok()).into_response()
                    };
                response
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\nmodel_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/refuses/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/supports/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_AUDIO_INPUT_UNSUPPORTED_MINUTES=1\n",
    )
    .unwrap();
    let server = Server::launch(dir);
    let request = json!({
        "model":"Probe",
        "input":[{"role":"user","content":[
            {"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}}
        ]}]
    });
    for _ in 0..2 {
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["refuses", "supports", "supports"].as_slice()
    );

    fs::write(
        server.dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_AUDIO_INPUT_UNSUPPORTED_MINUTES=0\n",
    )
    .unwrap();
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["refuses", "supports", "supports", "refuses", "supports"].as_slice()
    );

    fs::write(
        server.dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_AUDIO_INPUT_UNSUPPORTED_MINUTES=1\n",
    )
    .unwrap();
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [
            "refuses", "supports", "supports", "refuses", "supports", "supports"
        ]
        .as_slice()
    );
    task.abort();
}

#[tokio::test]
async fn audio_refusal_memory_uses_the_environment_when_no_settings_file_exists() {
    use axum::{
        Json, Router,
        extract::State,
        http::StatusCode,
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(calls): State<Arc<Mutex<Vec<String>>>>,
             uri: axum::http::Uri,
             Json(body): Json<Value>| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                calls.lock().unwrap().push(route.clone());
                let response: Response =
                    if route == "refuses" && body.to_string().contains("\"input_audio\"") {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error":{"message":"Audio input is not supported by this model."}
                            })),
                        )
                            .into_response()
                    } else {
                        Json(response_ok()).into_response()
                    };
                response
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\nmodel_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/refuses/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/supports/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start_with_env(
        &raw,
        &[(
            "YOUNG_ROUTER_AUDIO_INPUT_UNSUPPORTED_MINUTES".to_owned(),
            "0".to_owned(),
        )],
    );
    let request = json!({
        "model":"Probe",
        "input":[{"role":"user","content":[
            {"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}}
        ]}]
    });
    for _ in 0..2 {
        let response = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["refuses", "supports", "refuses", "supports"].as_slice()
    );
    task.abort();
}

#[tokio::test]
async fn streamed_audio_refusal_from_the_last_available_route_becomes_the_unavailable_notice() {
    use axum::{Router, extract::State, http::StatusCode, response::Response};
    use std::sync::{Arc, Mutex};
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(calls): State<Arc<Mutex<Vec<String>>>>, uri: axum::http::Uri| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                calls.lock().unwrap().push(route);
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(audio_refusal_sse()))
                    .unwrap()
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\nmodel_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/first/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/second/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::create_dir_all(dir.path().join(".litellm-runtime")).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    fs::write(
        dir.path()
            .join(".litellm-runtime/audio-input-refusals.json"),
        json!({"b1b2c3d4":now}).to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe",
            "stream":true,
            "tool_choice":"required",
            "tools":[{"type":"function","name":"fixture_tool","parameters":{"type":"object"}}],
            "input":[{"role":"user","content":[
                {"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let events = sse_values(&response.text().await.unwrap());
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.failed")
    );
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    assert_eq!(
        events
            .iter()
            .filter_map(|event| event["sequence_number"].as_u64())
            .collect::<Vec<_>>(),
        (1..=7).collect::<Vec<_>>()
    );
    assert_eq!(
        events.last().unwrap()["response"]["output"][0]["content"][0]["text"],
        "The current model has no available route that supports audio input. You can send a transcript or try another model."
    );
    assert_eq!(calls.lock().unwrap().as_slice(), ["first"].as_slice());
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/audio-input-refusals.json");
    let remembered = runtime_document(&path);
    assert!(remembered["a1b2c3d4"].is_u64());
    assert!(remembered["b1b2c3d4"].is_u64());
    task.abort();
}

#[tokio::test]
async fn bridged_streamed_audio_refusal_from_the_last_available_route_becomes_the_notice() {
    use axum::{Router, extract::State, http::StatusCode, response::Response};
    use std::sync::{Arc, Mutex};
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(calls): State<Arc<Mutex<Vec<String>>>>, uri: axum::http::Uri| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                calls.lock().unwrap().push(route);
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(concat!(
                        "data: {\"error\":{\"type\":\"invalid_request_error\",\"message\":\"Audio input is not supported by this model.\"}}\n\n"
                    )))
                    .unwrap()
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\nmodel_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/first/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/second/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::create_dir_all(dir.path().join(".litellm-runtime")).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    fs::write(
        dir.path()
            .join(".litellm-runtime/audio-input-refusals.json"),
        json!({"b1b2c3d4":now}).to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe","stream":true,
            "input":[{"role":"user","content":[
                {"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let events = sse_values(&response.text().await.unwrap());
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.failed")
    );
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    assert_eq!(
        events.last().unwrap()["response"]["output"][0]["content"][0]["text"],
        "The current model has no available route that supports audio input. You can send a transcript or try another model."
    );
    assert_eq!(calls.lock().unwrap().as_slice(), ["first"].as_slice());
    task.abort();
}

#[tokio::test]
async fn streamed_audio_refusal_remembers_the_route_and_keeps_failure_when_a_peer_remains() {
    use axum::{
        Json, Router,
        extract::State,
        http::StatusCode,
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(
            |State(calls): State<Arc<Mutex<Vec<String>>>>,
             uri: axum::http::Uri,
             Json(_body): Json<Value>| async move {
                let route = uri.path().split('/').nth(1).unwrap().to_owned();
                calls.lock().unwrap().push(route.clone());
                if route == "first" {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(audio_refusal_sse()))
                        .unwrap()
                } else {
                    Json(json!({
                        "type":"response.completed",
                        "response":{
                            "id":"resp_ok",
                            "status":"completed",
                            "output":[{
                                "id":"msg_ok","type":"message","role":"assistant",
                                "status":"completed","content":[{
                                    "type":"output_text","text":"ok","annotations":[]
                                }]
                            }]
                        }
                    }))
                    .into_response()
                }
            },
        )
        .with_state(calls.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\nmodel_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/first/v1, order: 0}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/second/v1, order: 1}}\n",
            "    model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let request = json!({
        "model":"Probe",
        "stream":true,
        "input":[{"role":"user","content":[
            {"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}}
        ]}]
    });
    let first = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let events = sse_values(&first.text().await.unwrap());
    assert_eq!(events.last().unwrap()["type"], "response.failed");
    assert!(!events.iter().any(|event| {
        event
            .to_string()
            .contains("The current model has no available route")
    }));
    assert_eq!(calls.lock().unwrap().as_slice(), ["first"].as_slice());
    let path = server
        .dir
        .path()
        .join(".litellm-runtime/audio-input-refusals.json");
    let remembered = runtime_document(&path);
    assert!(remembered["a1b2c3d4"].is_u64());
    assert!(remembered.get("b1b2c3d4").is_none());

    let second = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["first", "second"].as_slice()
    );
    task.abort();
}

#[tokio::test]
async fn unreadable_streamed_audio_is_a_failed_response_with_the_audio_diagnosis() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(|| async {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error":{"message":"invalid_audio_data: we couldn't read the audio input"}
            })),
        )
            .into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\nmodel_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe","stream":true,
            "input":[{"role":"user","content":[
                {"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let events = sse_values(&response.text().await.unwrap());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "response.failed");
    assert_eq!(events[0]["response"]["error"]["code"], "invalid_prompt");
    assert_eq!(
        events[0]["response"]["error"]["message"],
        "The upstream could not read an audio attachment in this conversation. Send a valid audio file or use a transcript instead."
    );
    task.abort();
}

#[tokio::test]
async fn codex_checkpoint_audio_refusal_stays_a_failed_response() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(|| async {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error":{"message":"Audio input is not supported by this model."}
            })),
        )
            .into_response()
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\nmodel_list:\n",
            "  - model_name: Probe\n",
            "    litellm_params: {{model: openai/fixture, api_key: k, api_base: http://{addr}/v1}}\n",
            "    model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Probe","stream":true,
            "client_metadata":{"x-codex-turn-metadata":"{\"request_kind\":\"compaction\"}"},
            "input":[
                {"role":"user","content":[
                    {"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}}
                ]},
                {"role":"user","content":"You are performing a CONTEXT CHECKPOINT COMPACTION."}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let events = sse_values(&response.text().await.unwrap());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "response.failed");
    assert_eq!(events[0]["response"]["error"]["code"], "invalid_prompt");
    assert_eq!(
        events[0]["response"]["error"]["message"],
        "The upstream route rejected audio in this conversation. Try a model that supports audio input, or start a new conversation with a transcript."
    );
    task.abort();
}
