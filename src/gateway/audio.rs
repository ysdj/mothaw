use crate::{Shared, config::Config, config::Route, wire::Wire};
use axum::{
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const UNAVAILABLE_MESSAGE: &str = "The current model has no available route that supports audio input. You can send a transcript or try another model.";
pub(super) const REFUSAL_MESSAGE: &str = "The upstream route rejected audio in this conversation. Try a model that supports audio input, or start a new conversation with a transcript.";
pub(super) const UNREADABLE_MESSAGE: &str = "The upstream could not read an audio attachment in this conversation. Send a valid audio file or use a transcript instead.";
const EARLIER_PREVIEW: &str = "[Earlier tool audio preview unavailable on this route.]";
const MAX_MINUTES: u64 = 1440;

fn is_audio_part(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("input_audio")
}

pub(super) fn has_audio(body: &Value) -> bool {
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return false;
    };
    for item in items {
        let parts = if matches!(
            item.get("type").and_then(Value::as_str),
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            item.get("output").and_then(Value::as_array)
        } else if item.get("role").and_then(Value::as_str) == Some("user")
            && item
                .get("type")
                .and_then(Value::as_str)
                .is_none_or(|kind| kind == "message")
        {
            item.get("content").and_then(Value::as_array)
        } else {
            None
        };
        if parts.is_some_and(|parts| parts.iter().any(is_audio_part)) {
            return true;
        }
    }
    false
}

pub(super) fn correct_wav_preview_type(body: &mut Value) {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return;
    };
    for item in items {
        if !matches!(
            item.get("type").and_then(Value::as_str),
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            continue;
        }
        let Some(parts) = item.get_mut("output").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            if !is_audio_part(part) {
                continue;
            }
            let Some(url) = part.get("audio_url").and_then(Value::as_str) else {
                continue;
            };
            let Some(encoded) = url.strip_prefix("data:audio/mpeg;base64,") else {
                continue;
            };
            let head = encoded.get(..encoded.len().min(16)).unwrap_or_default();
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(head) else {
                continue;
            };
            if raw.len() >= 12 && &raw[..4] == b"RIFF" && &raw[8..12] == b"WAVE" {
                part["audio_url"] = Value::String(format!("data:audio/wav;base64,{encoded}"));
            }
        }
    }
}

pub(super) fn historical_without_audio(body: &Value, headers: &HeaderMap) -> Option<Value> {
    if structured_codex_compaction(body)
        || (!super::generation::codex_client(headers, body) && !is_codex_compaction(headers, body))
    {
        return None;
    }
    let items = body.get("input")?.as_array()?;
    let latest_user = items
        .iter()
        .rposition(|item| {
            item.get("role").and_then(Value::as_str) == Some("user")
                && item
                    .get("type")
                    .and_then(Value::as_str)
                    .is_none_or(|kind| kind == "message")
        })
        .unwrap_or(0);
    let mut replay = items.clone();
    let mut changed = false;
    for item in replay.iter_mut().take(latest_user) {
        if !matches!(
            item.get("type").and_then(Value::as_str),
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            continue;
        }
        let Some(parts) = item.get_mut("output").and_then(Value::as_array_mut) else {
            continue;
        };
        if !parts.iter().any(is_audio_part) {
            continue;
        }
        for part in parts.iter_mut() {
            if is_audio_part(part) {
                *part = json!({"type":"input_text","text":EARLIER_PREVIEW});
            }
        }
        changed = true;
    }
    let mut adapted = body.clone();
    adapted["input"] = Value::Array(replay);
    (changed && !has_audio(&adapted)).then_some(adapted)
}

fn structured_codex_compaction(body: &Value) -> bool {
    body.get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item["type"] == "compaction_trigger")
        })
}

fn request_kind(value: &Value) -> Option<String> {
    let parsed;
    let object = match value {
        Value::String(text) => {
            parsed = serde_json::from_str::<Value>(text).ok()?;
            parsed.as_object()?
        }
        Value::Object(object) => object,
        _ => return None,
    };
    let kind = object.get("request_kind")?.as_str()?.trim();
    (!kind.is_empty()).then(|| kind.to_ascii_lowercase())
}

fn collect_text(value: &Value, out: &mut String, depth: usize) {
    if depth > 8 {
        return;
    }
    match value {
        Value::String(text) => out.push_str(text),
        Value::Array(values) => {
            for value in values {
                collect_text(value, out, depth + 1);
            }
        }
        Value::Object(values) => {
            for key in ["text", "content"] {
                if let Some(value) = values.get(key) {
                    collect_text(value, out, depth + 1);
                }
            }
        }
        _ => {}
    }
}

fn latest_user_text(body: &Value) -> String {
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return String::new();
    };
    let Some(item) = items.iter().rev().find(|item| {
        item.get("role").and_then(Value::as_str) == Some("user")
            && item
                .get("type")
                .and_then(Value::as_str)
                .is_none_or(|kind| kind == "message")
    }) else {
        return String::new();
    };
    let mut text = String::new();
    if let Some(content) = item.get("content") {
        collect_text(content, &mut text, 0);
    }
    text
}

pub(super) fn is_codex_compaction(headers: &HeaderMap, body: &Value) -> bool {
    if structured_codex_compaction(body) {
        return true;
    }
    let mut sources: Vec<&Value> = vec![body];
    for key in [
        "client_metadata",
        "litellm_metadata",
        "metadata",
        "extra_body",
        "litellm_params",
    ] {
        let Some(source) = body.get(key).filter(|value| value.is_object()) else {
            continue;
        };
        sources.push(source);
        for nested in ["client_metadata", "metadata"] {
            if let Some(value) = source.get(nested).filter(|value| value.is_object()) {
                sources.push(value);
            }
        }
    }
    let mut explicit_kind = false;
    for source in &sources {
        if let Some(kind) = request_kind(source) {
            explicit_kind = true;
            if kind == "compaction" {
                return true;
            }
        }
        for key in ["x-codex-turn-metadata", "X-Codex-Turn-Metadata"] {
            if let Some(kind) = source.get(key).and_then(request_kind) {
                explicit_kind = true;
                if kind == "compaction" {
                    return true;
                }
            }
        }
    }
    if let Some(kind) = headers
        .get("x-codex-turn-metadata")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| request_kind(&Value::String(value.to_owned())))
    {
        explicit_kind = true;
        if kind == "compaction" {
            return true;
        }
    }
    if explicit_kind || !super::generation::codex_client(headers, body) {
        return false;
    }
    let latest = latest_user_text(body).to_lowercase();
    [
        "context checkpoint compaction",
        "compact handoff summary",
        "create a handoff summary for another llm",
        "create a compact handoff summary for resuming this codex session",
    ]
    .iter()
    .any(|marker| latest.contains(marker))
}

pub(super) fn refusal(status: u16, bytes: &[u8], body: &Value) -> bool {
    if status != 400 {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    text.contains("audio input is not supported by this model")
        || (has_audio(body)
            && text.contains("user subscription sharing supports text, image, and file input")
            && text.contains("remove unsupported content"))
}

pub(super) fn unreadable(status: u16, bytes: &[u8]) -> bool {
    if status != 400 {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    text.contains("invalid_audio_data") || text.contains("we couldn't read the audio input")
}

fn memory_path(app: &Shared) -> std::path::PathBuf {
    app.runtime.join("audio-input-refusals.json")
}

fn minutes(app: &Shared) -> u64 {
    app.settings
        .audio_input_unsupported_minutes()
        .min(MAX_MINUTES)
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn read_refusals(app: &Shared) -> HashMap<String, f64> {
    crate::runtime_store::read_document(&memory_path(app))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(key, value)| value.as_f64().map(|at| (key, at)))
        .collect()
}

fn blocked_at(entries: &HashMap<String, f64>, id: &str, now: u64, ttl: u64) -> bool {
    ttl != 0
        && entries
            .get(id)
            .is_some_and(|refused| now as f64 - *refused < ttl as f64)
}

pub(super) fn blocked_id(app: &Shared, id: &str) -> bool {
    let ttl = minutes(app).saturating_mul(60);
    blocked_at(&read_refusals(app), id, now_seconds(), ttl)
}

pub(super) fn blocked(app: &Shared, route: &Route) -> bool {
    blocked_id(app, &route.id)
}

pub(super) fn remember(app: &Shared, route: &Route) {
    remember_id(app, &route.id);
}

pub(super) fn remember_id(app: &Shared, id: &str) {
    let ttl = minutes(app).saturating_mul(60);
    if ttl == 0 {
        return;
    }
    let now = now_seconds();
    let path = memory_path(app);
    let _ = crate::runtime_store::update_document(&path, |entries| {
        let cutoff = now as f64 - (MAX_MINUTES * 60) as f64;
        entries.retain(|_, at| at.as_f64().is_some_and(|at| at > cutoff));
        entries.insert(id.to_owned(), json!(now));
    });
}

pub(super) fn all_refused(
    app: &Shared,
    cfg: &Config,
    model: &str,
    refused: &HashSet<String>,
) -> bool {
    let ids = cfg
        .routes
        .iter()
        .filter(|route| route.name == model)
        .map(|route| route.id.clone())
        .collect::<Vec<_>>();
    all_ids_refused(app, &ids, refused)
}

pub(super) fn all_ids_refused(app: &Shared, ids: &[String], refused: &HashSet<String>) -> bool {
    if ids.is_empty() {
        return false;
    }
    let entries = read_refusals(app);
    let ttl = minutes(app).saturating_mul(60);
    let now = now_seconds();
    ids.iter()
        .all(|id| refused.contains(id) || blocked_at(&entries, id, now, ttl))
}

fn unavailable_payload_with_id(body: &Value, response_id: Option<&str>) -> Value {
    json!({
        "id":response_id
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("resp_{}",uuid::Uuid::new_v4().simple())),
        "object":"response",
        "created_at":now_seconds(),
        "status":"completed",
        "model":body["model"].as_str().unwrap_or_default(),
        "output":[{
            "id":format!("msg_{}",uuid::Uuid::new_v4().simple()),
            "type":"message",
            "role":"assistant",
            "status":"completed",
            "phase":"final_answer",
            "content":[{
                "type":"output_text",
                "text":UNAVAILABLE_MESSAGE,
                "annotations":[]
            }]
        }],
        "usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}
    })
}

fn unavailable_payload(body: &Value) -> Value {
    unavailable_payload_with_id(body, None)
}

fn event(kind: &str, mut value: Value, sequence: &mut u64) -> String {
    *sequence += 1;
    value["type"] = Value::String(kind.to_owned());
    value["sequence_number"] = json!(*sequence);
    format!("event: {kind}\ndata: {value}\n\n")
}

fn unavailable_event_bodies(payload: &Value) -> Vec<(&'static str, Value)> {
    let item = payload["output"][0].clone();
    let mut created = payload.clone();
    created["status"] = "in_progress".into();
    created["output"] = json!([]);
    let mut added = item.clone();
    added["status"] = "in_progress".into();
    added["content"] = json!([]);
    let empty_part = json!({"type":"output_text","text":"","annotations":[]});
    let full_part = item["content"][0].clone();
    vec![
        ("response.created", json!({"response":created})),
        (
            "response.output_item.added",
            json!({"output_index":0,"item":added}),
        ),
        (
            "response.content_part.added",
            json!({"item_id":item["id"],"output_index":0,"content_index":0,"part":empty_part}),
        ),
        (
            "response.output_text.delta",
            json!({"item_id":item["id"],"output_index":0,"content_index":0,"delta":UNAVAILABLE_MESSAGE}),
        ),
        (
            "response.output_text.done",
            json!({"item_id":item["id"],"output_index":0,"content_index":0,"text":UNAVAILABLE_MESSAGE}),
        ),
        (
            "response.content_part.done",
            json!({"item_id":item["id"],"output_index":0,"content_index":0,"part":full_part}),
        ),
        (
            "response.output_item.done",
            json!({"output_index":0,"item":item}),
        ),
        ("response.completed", json!({"response":payload})),
    ]
}

fn encode_unavailable(payload: &Value, skip_opening: bool) -> Vec<Vec<u8>> {
    let mut sequence = 0;
    let mut frames = Vec::new();
    for (kind, value) in unavailable_event_bodies(payload) {
        if skip_opening && matches!(kind, "response.created" | "response.in_progress") {
            continue;
        }
        frames.push(event(kind, value, &mut sequence).into_bytes());
    }
    frames
}

fn unavailable_stream(payload: &Value) -> Vec<Vec<u8>> {
    encode_unavailable(payload, false)
}

pub(super) fn unavailable_frames(
    model: &str,
    response_id: Option<&str>,
    skip_opening: bool,
) -> Vec<Vec<u8>> {
    let body = json!({"model":model,"stream":true});
    let payload = unavailable_payload_with_id(&body, response_id);
    encode_unavailable(&payload, skip_opening)
}

pub(super) fn unavailable_response(body: &Value, wire: Wire) -> Response {
    let payload = unavailable_payload(body);
    if body["stream"] == true && wire == Wire::Responses {
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from(unavailable_stream(&payload).concat()))
            .unwrap()
    } else {
        axum::Json(payload).into_response()
    }
}

pub(super) fn failure_response(
    body: &Value,
    wire: Wire,
    streaming: bool,
    message: &str,
) -> Response {
    if streaming && wire == Wire::Responses {
        let model = body["model"].as_str().unwrap_or_default();
        let event = super::responses_terminal::failed_event(
            model,
            "invalid_request_error",
            "invalid_prompt",
            message.to_owned(),
        );
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from(format!(
                "event: response.failed\ndata: {event}\n\n"
            )))
            .unwrap()
    } else {
        (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "error":{
                    "type":"invalid_request_error",
                    "code":"invalid_prompt",
                    "message":message
                }
            })),
        )
            .into_response()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamFailure {
    Refusal,
    Unreadable,
}

fn error_status(error: &Value) -> Option<u16> {
    for key in ["status_code", "status"] {
        if let Some(value) = error.get(key) {
            if let Some(status) = value.as_u64().and_then(|value| u16::try_from(value).ok()) {
                return Some(status);
            }
            if let Some(status) = value
                .as_str()
                .and_then(|value| value.trim().parse::<u16>().ok())
            {
                return Some(status);
            }
        }
    }
    let error_type = error.get("type").and_then(Value::as_str);
    let error_code = error.get("code").and_then(Value::as_str);
    (error_type == Some("invalid_request_error")
        || error_code == Some("invalid_request_error")
        || error_code == Some("invalid_audio_data"))
    .then_some(400)
}

fn error_text(error: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(text) = error.as_str() {
        parts.push(text.to_owned());
    }
    for key in ["message", "detail"] {
        if let Some(text) = error.get(key).and_then(Value::as_str) {
            parts.push(text.to_owned());
        }
    }
    for key in ["type", "code"] {
        if let Some(text) = error.get(key).and_then(Value::as_str) {
            parts.push(text.to_owned());
        }
    }
    if parts.is_empty() {
        parts.push(error.to_string());
    }
    parts.join(" ").to_ascii_lowercase()
}

pub(super) fn stream_failure(event: &Value) -> Option<StreamFailure> {
    if event["type"] != "response.failed" {
        return None;
    }
    let error = &event["response"]["error"];
    if error.is_null() || error_status(error) != Some(400) {
        return None;
    }
    let text = error_text(error);
    if text.contains("invalid_audio_data") || text.contains("we couldn't read the audio input") {
        return Some(StreamFailure::Unreadable);
    }
    if text.contains("audio input is not supported by this model")
        || (text.contains("user subscription sharing supports text, image, and file input")
            && text.contains("remove unsupported content"))
    {
        return Some(StreamFailure::Refusal);
    }
    None
}

pub(super) struct StreamState {
    route_id: String,
    group_routes: Vec<String>,
    refused: Arc<Mutex<HashSet<String>>>,
    compaction: bool,
}

impl StreamState {
    pub(super) fn new(
        route_id: String,
        group_routes: Vec<String>,
        refused: Arc<Mutex<HashSet<String>>>,
        compaction: bool,
    ) -> Self {
        Self {
            route_id,
            group_routes,
            refused,
            compaction,
        }
    }

    pub(super) fn compaction(&self) -> bool {
        self.compaction
    }

    pub(super) fn observe(&self, app: &Shared, event: &Value) -> Option<StreamFailure> {
        let failure = stream_failure(event)?;
        if failure == StreamFailure::Refusal {
            remember_id(app, &self.route_id);
            self.refused.lock().unwrap().insert(self.route_id.clone());
        }
        Some(failure)
    }

    pub(super) fn all_routes_refused(&self, app: &Shared) -> bool {
        let refused = self.refused.lock().unwrap().clone();
        all_ids_refused(app, &self.group_routes, &refused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_current_and_historical_audio_and_repairs_wav_previews() {
        let wav = base64::engine::general_purpose::STANDARD.encode([
            82, 73, 70, 70, 4, 0, 0, 0, 87, 65, 86, 69, 102, 109, 116, 32,
        ]);
        let mut body = json!({
            "input":[
                {"role":"user","type":"message","content":"listen"},
                {"type":"custom_tool_call_output","call_id":"preview","output":[
                    {"type":"input_text","text":"Preview generated"},
                    {"type":"input_audio","audio_url":format!("data:audio/mpeg;base64,{wav}")}
                ]},
                {"role":"user","type":"message","content":"continue"}
            ]
        });
        assert!(has_audio(&body));
        correct_wav_preview_type(&mut body);
        assert!(
            body["input"][1]["output"][1]["audio_url"]
                .as_str()
                .unwrap()
                .starts_with("data:audio/wav;base64,")
        );
        let adapted = historical_without_audio(&body, &axum::http::HeaderMap::new());
        // No Codex evidence: historical repair is intentionally not applied.
        assert!(adapted.is_none());
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("originator", "Codex Desktop".parse().unwrap());
        let adapted = historical_without_audio(&body, &headers).unwrap();
        assert!(!has_audio(&adapted));
        assert_eq!(adapted["input"][1]["output"][1]["text"], EARLIER_PREVIEW);
        assert_eq!(adapted["input"][2], body["input"][2]);
    }

    #[test]
    fn preview_header_uses_the_original_sixteen_base64_character_probe() {
        let mut body = json!({
            "input":[{"type":"function_call_output","output":[
                {"type":"input_audio","audio_url":"data:audio/mpeg;base64,UklGRgQAAABXQVZF!!!!"}
            ]}]
        });
        correct_wav_preview_type(&mut body);
        assert_eq!(
            body["input"][0]["output"][0]["audio_url"],
            "data:audio/wav;base64,UklGRgQAAABXQVZF!!!!"
        );
    }

    #[test]
    fn codex_compaction_detection_follows_structured_metadata_and_marker_rules() {
        let headers = HeaderMap::new();
        let structured = json!({
            "input":[{"type":"compaction_trigger"}]
        });
        assert!(is_codex_compaction(&headers, &structured));
        let metadata = json!({
            "input":[{"role":"user","content":"continue"}],
            "client_metadata":{"x-codex-turn-metadata":"{\"request_kind\":\"compaction\"}"}
        });
        assert!(is_codex_compaction(&headers, &metadata));
        let marker = json!({
            "input":[{"role":"user","type":"message","content":[{
                "type":"input_text","text":"You are performing a CONTEXT CHECKPOINT COMPACTION."
            }]}],
            "client_metadata":{"x-codex-turn-metadata":"probe"}
        });
        assert!(is_codex_compaction(&headers, &marker));
        let explicit_turn = json!({
            "input":[{"role":"user","content":"CONTEXT CHECKPOINT COMPACTION"}],
            "client_metadata":{"x-codex-turn-metadata":"{\"request_kind\":\"turn\"}"}
        });
        assert!(!is_codex_compaction(&headers, &explicit_turn));
        let mut codex_headers = HeaderMap::new();
        codex_headers.insert("originator", "Codex Desktop".parse().unwrap());
        let structured_audio = json!({
            "input":[
                {"type":"custom_tool_call_output","output":[
                    {"type":"input_audio","audio_url":"data:audio/mpeg;base64,ZmFrZQ=="}
                ]},
                {"type":"compaction_trigger"}
            ]
        });
        assert!(historical_without_audio(&structured_audio, &codex_headers).is_none());
    }

    #[test]
    fn stream_failure_classification_requires_the_original_400_evidence() {
        let refusal = json!({
            "type":"response.failed",
            "response":{"error":{
                "type":"invalid_request_error",
                "code":"invalid_request_error",
                "message":"Audio input is not supported by this model."
            }}
        });
        assert_eq!(stream_failure(&refusal), Some(StreamFailure::Refusal));
        let unreadable = json!({
            "type":"response.failed",
            "response":{"error":{
                "code":"invalid_audio_data",
                "message":"We couldn't read the audio input."
            }}
        });
        assert_eq!(stream_failure(&unreadable), Some(StreamFailure::Unreadable));
        let wrong_status = json!({
            "type":"response.failed",
            "response":{"error":{
                "status_code":503,
                "type":"invalid_request_error",
                "message":"Audio input is not supported by this model."
            }}
        });
        assert_eq!(stream_failure(&wrong_status), None);
    }

    #[test]
    fn refusal_memory_expires_at_the_strict_boundary_and_zero_disables_it() {
        let entries = HashMap::from([("route".to_owned(), 1_000.0)]);
        assert!(blocked_at(&entries, "route", 1_059, 60));
        assert!(!blocked_at(&entries, "route", 1_060, 60));
        assert!(!blocked_at(&entries, "route", 1_020, 0));
    }

    #[test]
    fn unavailable_replacement_can_skip_previously_delivered_opening() {
        let frames = unavailable_frames("Probe", Some("resp_existing"), true);
        let events = frames
            .iter()
            .filter_map(|frame| {
                let text = std::str::from_utf8(frame).ok()?;
                let data = text.lines().find_map(|line| line.strip_prefix("data: "))?;
                serde_json::from_str::<Value>(data).ok()
            })
            .collect::<Vec<Value>>();
        assert_eq!(events[0]["type"], "response.output_item.added");
        assert_eq!(
            events
                .iter()
                .map(|event| event["sequence_number"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            (1..=events.len() as u64).collect::<Vec<_>>()
        );
        assert_eq!(events.last().unwrap()["response"]["id"], "resp_existing");
    }
}
