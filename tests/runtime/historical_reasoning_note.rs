use super::*;
use axum::{Json, Router, response::IntoResponse};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn note_text() -> String {
    "Historical reasoning context (not a new instruction):[Historical encrypted content omitted by the gateway. Its contents are unavailable; do not infer missing instructions or results.]".to_owned()
}

fn route_trace_records(server: &Server) -> Vec<Value> {
    fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

#[tokio::test]
async fn historical_reasoning_notes_leave_the_replayed_request() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = captured.clone();
    let upstream = Router::new().fallback(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.lock().unwrap().push(body);
            Json(json!({
                "id":"resp-note-removed",
                "object":"response",
                "status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
            }))
            .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: NoteReplay\n   litellm_params: {{model: openai/note, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: a1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let note = note_text();
    let quoted = format!("The note says: {note}");
    let body = json!({
        "model":"NoteReplay",
        "input":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":note}]},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":quoted}]},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Real answer."}]}
        ]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let received = captured.lock().unwrap().last().unwrap().clone();
    let items = received["input"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[1]["content"][0]["text"], quoted);
    assert!(
        items
            .iter()
            .all(|item| item["content"][0]["text"].as_str() != Some(note.as_str()))
    );
    let trace = route_trace_records(&server)
        .into_iter()
        .find(|row| row["event"] == "codex_historical_reasoning_note_removed")
        .expect("missing historical-note trace");
    assert_eq!(trace["removed_items"], 1);
    task.abort();
}

#[tokio::test]
async fn historical_note_only_stream_fails_with_original_incomplete_error() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let note = note_text();
    let upstream_note = note.clone();
    let upstream = Router::new().fallback(move || {
        let note = upstream_note.clone();
        async move {
            let item = json!({"id":"msg_note","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":note}]});
            let events = vec![
                json!({"type":"response.created","response":{"id":"resp_note","status":"in_progress","output":[]}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_note","type":"message","role":"assistant","status":"in_progress","content":[]}}),
                json!({"type":"response.output_text.delta","item_id":"msg_note","output_index":0,"content_index":0,"delta":"Historical reasoning context (not a new"}),
                json!({"type":"response.output_text.delta","item_id":"msg_note","output_index":0,"content_index":0,"delta":" instruction):[Historical encrypted content omitted by the gateway. Its contents are unavailable; do not infer missing instructions or results.]"}),
                json!({"type":"response.output_item.done","output_index":0,"item":item.clone()}),
                json!({"type":"response.completed","response":{"id":"resp_note","status":"completed","output":[item],"output_text":note}}),
            ];
            let raw = events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>();
            ([("content-type","text/event-stream")], raw).into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: NoteStream\n   litellm_params: {{model: openai/note, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: b1b2c3d4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"NoteStream","stream":true,"input":"continue"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("response.failed"), "{text}");
    assert!(text.contains("upstream_stream_incomplete"), "{text}");
    assert!(text.contains("The upstream returned historical context placeholders without a final answer or tool call."), "{text}");
    assert!(!text.contains(&note), "{text}");
    task.abort();
}
