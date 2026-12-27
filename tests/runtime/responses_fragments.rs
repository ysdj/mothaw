use super::*;
use axum::{Router, response::IntoResponse};
use serde_json::json;

const ITEM_ADDED: &str = "response.output_item.added";
const ITEM_DONE: &str = "response.output_item.done";
const TEXT_DELTA: &str = "response.output_text.delta";
const TEXT_DONE: &str = "response.output_text.done";
const PART_ADDED: &str = "response.content_part.added";
const PART_DONE: &str = "response.content_part.done";

fn reasoning(id: &str, summary: &str) -> Value {
    json!({
        "id": id,
        "type": "reasoning",
        "status": "completed",
        "summary": [{"type": "summary_text", "text": summary}],
    })
}

fn message(id: &str, text: &str) -> Value {
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}],
    })
}

fn push_item_events(events: &mut Vec<Value>, item: &Value) {
    let index = events
        .iter()
        .filter(|event| event["type"] == ITEM_DONE)
        .count() as i64;
    let id = item["id"].as_str().unwrap();
    let mut opening = item.clone();
    opening["status"] = json!("in_progress");
    for field in ["summary", "content"] {
        if opening.get(field).is_some() {
            opening[field] = json!([]);
        }
    }
    events.push(json!({"type": ITEM_ADDED, "output_index": index, "item": opening}));
    if item["type"] == "reasoning" {
        let text = item["summary"][0]["text"].as_str().unwrap();
        events.push(json!({
            "type": "response.reasoning_summary_text.delta",
            "item_id": id,
            "output_index": index,
            "summary_index": 0,
            "delta": text,
        }));
        events.push(json!({
            "type": "response.reasoning_summary_text.done",
            "item_id": id,
            "output_index": index,
            "summary_index": 0,
            "text": text,
        }));
    } else if item["type"] == "message" {
        let text = item["content"][0]["text"].as_str().unwrap();
        let part = item["content"][0].clone();
        events.push(json!({
            "type": PART_ADDED,
            "item_id": id,
            "output_index": index,
            "content_index": 0,
            "part": {"type": "output_text", "text": ""},
        }));
        events.push(json!({
            "type": TEXT_DELTA,
            "item_id": id,
            "output_index": index,
            "content_index": 0,
            "delta": text,
        }));
        events.push(json!({
            "type": TEXT_DONE,
            "item_id": id,
            "output_index": index,
            "content_index": 0,
            "text": text,
        }));
        events.push(json!({
            "type": PART_DONE,
            "item_id": id,
            "output_index": index,
            "content_index": 0,
            "part": part,
        }));
    }
    events.push(json!({"type": ITEM_DONE, "output_index": index, "item": item}));
}

fn repeated_reasoning_events() -> Vec<Value> {
    let chunks = ["first para", "graph and the second."];
    let summary = "Organizing the Markdown sample";
    let mut events = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        push_item_events(&mut events, &reasoning(&format!("rs_{index}"), summary));
        push_item_events(&mut events, &message(&format!("msg_{index}"), chunk));
    }
    events
}

fn stream_body(events: &[Value]) -> String {
    let output: Vec<Value> = events
        .iter()
        .filter(|event| event["type"] == ITEM_DONE)
        .map(|event| event["item"].clone())
        .collect();
    let completed = json!({
        "id": "resp_fragments",
        "object": "response",
        "status": "completed",
        "model": "fixture",
        "output": output,
        "usage": {"input_tokens": 32, "output_tokens": 64, "total_tokens": 96},
    });
    let mut created = completed.clone();
    created["status"] = json!("in_progress");
    created["output"] = json!([]);
    created["usage"] = Value::Null;

    let mut frames = vec![json!({"type": "response.created", "response": created})];
    frames.extend(events.iter().cloned());
    frames.push(json!({"type": "response.completed", "response": completed}));
    frames
        .iter()
        .enumerate()
        .map(|(sequence, frame)| {
            let mut frame = frame.clone();
            frame["sequence_number"] = json!(sequence);
            format!("data: {frame}\n\n")
        })
        .collect()
}

fn parsed_data_frames(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn trace_records(server: &Server) -> Vec<Value> {
    fs::read_to_string(server.dir.path().join("server.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("litellm_route_trace "))
        .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
        .collect()
}

#[tokio::test]
async fn codex_responses_rejoin_repeated_reasoning_and_record_the_trace() {
    let events = repeated_reasoning_events();
    let body = stream_body(&events);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Fragments\n   litellm_params: {{model: openai/fragments, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: f1a2b3c4, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("originator", "codex_cli_rs")
        .json(&json!({
            "model": "Fragments",
            "stream": true,
            "input": "Write a Markdown sample.",
            "reasoning": {"summary": "detailed"},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let frames = parsed_data_frames(&text);

    let done: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["type"] == ITEM_DONE)
        .collect();
    assert_eq!(done.len(), 2, "{text}");
    assert_eq!(done[0]["item"]["id"], "rs_0");
    assert_eq!(done[1]["item"]["id"], "msg_0");
    assert_eq!(
        done[1]["item"]["content"][0]["text"],
        "first paragraph and the second."
    );
    let deltas: Vec<&str> = frames
        .iter()
        .filter(|frame| frame["type"] == TEXT_DELTA)
        .filter_map(|frame| frame["delta"].as_str())
        .collect();
    assert_eq!(deltas, ["first para", "graph and the second."]);
    let completed = frames
        .iter()
        .rev()
        .find(|frame| frame["type"] == "response.completed")
        .unwrap();
    assert_eq!(completed["response"]["output"].as_array().unwrap().len(), 2);
    assert_eq!(completed["response"]["output"][1]["id"], "msg_0");

    let trace = trace_records(&server)
        .into_iter()
        .find(|record| record["event"] == "codex_responses_text_fragments_rejoined")
        .expect("missing responses text fragments trace");
    assert_eq!(trace["joined_fragments"], 1, "{trace}");
    task.abort();
}

#[tokio::test]
async fn other_responses_clients_keep_the_original_item_layout() {
    let events = repeated_reasoning_events();
    let body = stream_body(&events);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/event-stream")], body).into_response() }
    });
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Fragments\n   litellm_params: {{model: openai/fragments, api_key: k, api_base: http://{addr}}}\n   model_info: {{id: f1a2b3c5, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "Fragments",
            "stream": true,
            "input": "Write a Markdown sample.",
            "reasoning": {"summary": "detailed"},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let frames = parsed_data_frames(&response.text().await.unwrap());
    let ids: Vec<&str> = frames
        .iter()
        .filter(|frame| frame["type"] == ITEM_DONE)
        .filter_map(|frame| frame["item"]["id"].as_str())
        .collect();
    assert_eq!(ids, ["rs_0", "msg_0", "rs_1", "msg_1"]);
    assert!(
        trace_records(&server)
            .iter()
            .all(|record| record["event"] != "codex_responses_text_fragments_rejoined")
    );
    task.abort();
}
