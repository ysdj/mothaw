use axum::{
    body::Body,
    extract::{
        ConnectInfo, FromRequestParts, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    time::Duration,
};

fn requested_subprotocol(headers: &HeaderMap) -> Option<String> {
    headers
        .get("sec-websocket-protocol")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .split(',')
                .map(str::trim)
                .find(|value| !value.is_empty())
        })
        .map(str::to_owned)
}

fn query_model(uri: &axum::http::Uri) -> Option<String> {
    let query = uri.query()?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "model" {
            let value = value.replace('+', " ");
            let decoded = percent_encoding::percent_decode_str(&value)
                .decode_utf8_lossy()
                .into_owned();
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

fn session_limit_seconds(config: &crate::config::Config) -> Duration {
    let raw = config
        .doc
        .get("general_settings")
        .and_then(Value::as_object)
        .and_then(|settings| settings.get("responses_websocket_session_limit_seconds"));
    let parsed = match raw {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    match parsed {
        Some(value) if value.is_finite() && (60.0..=7200.0).contains(&value) => {
            Duration::from_secs_f64(value)
        }
        _ => Duration::from_secs(3600),
    }
}

fn event_source(event: &Value) -> Option<&serde_json::Map<String, Value>> {
    let object = event.as_object()?;
    match object.get("response").and_then(Value::as_object) {
        Some(nested) if !nested.is_empty() => Some(nested),
        _ => Some(object),
    }
}

fn extract_event_model(event: &Value) -> Option<String> {
    event_source(event)?
        .get("model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn is_warmup(event: &Value) -> bool {
    event_source(event)
        .and_then(|source| source.get("generate"))
        .is_some_and(|value| value == &Value::Bool(false))
}

fn response_create_body(event: &Value) -> Value {
    let source = event_source(event).cloned().unwrap_or_default();
    let mut body = Value::Object(source);
    if let Some(object) = body.as_object_mut() {
        object.remove("type");
        object.insert("stream".into(), Value::Bool(true));
    }
    body
}

fn decoded_response_id(response_id: &str) -> String {
    let cleaned = response_id.replace("resp_", "");
    let decoded = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(cleaned.as_bytes())
            .or_else(|_| {
                base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned.as_bytes())
            })
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
    };
    let Some(decoded) = decoded else {
        return response_id.to_owned();
    };
    if !decoded.contains(';') {
        return response_id.to_owned();
    }
    decoded
        .split(';')
        .find_map(|part| part.strip_prefix("response_id:"))
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| response_id.to_owned())
}

fn is_warmup_response_id(response_id: &str) -> bool {
    decoded_response_id(response_id).starts_with("resp_warmup_")
}

fn input_messages(input: Option<&Value>) -> Vec<Value> {
    match input {
        Some(Value::String(text)) => vec![json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": text}],
        })],
        Some(Value::Array(items)) => items
            .iter()
            .filter(|item| item.is_object())
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

fn answered_approval_ids(items: &[Value]) -> HashSet<String> {
    items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("mcp_approval_response"))
        .filter_map(|item| item.get("approval_request_id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn call_ids(items: &[Value]) -> HashSet<String> {
    items
        .iter()
        .filter_map(|item| item.get("call_id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn unanswered_call_ids(items: &[Value]) -> HashSet<String> {
    let ids = items
        .iter()
        .filter_map(|item| item.get("call_id").and_then(Value::as_str))
        .collect::<Vec<_>>();
    ids.iter()
        .filter(|call_id| ids.iter().filter(|other| *other == *call_id).count() == 1)
        .map(|call_id| (*call_id).to_owned())
        .collect()
}

fn has_call_id_in(item: &Value, call_ids: &HashSet<String>) -> bool {
    item.get("call_id")
        .and_then(Value::as_str)
        .is_some_and(|call_id| call_ids.contains(call_id))
}

fn is_replayed_call_item(item: &Value, answered_approvals: &HashSet<String>) -> bool {
    if item.get("call_id").is_some_and(Value::is_string) {
        return true;
    }
    let kind = item.get("type").and_then(Value::as_str);
    if kind.is_some_and(|kind| {
        matches!(
            kind,
            "function_call"
                | "custom_tool_call"
                | "mcp_approval_request"
                | "computer_call"
                | "local_shell_call"
                | "shell_call"
                | "apply_patch_call"
        )
    }) {
        return true;
    }
    kind == Some("mcp_call")
        && item
            .get("approval_request_id")
            .and_then(Value::as_str)
            .is_some_and(|id| answered_approvals.contains(id))
}

fn output_history_messages(event: &Value, answered_approvals: &HashSet<String>) -> Vec<Value> {
    let Some(output) = event
        .get("response")
        .and_then(Value::as_object)
        .and_then(|response| response.get("output"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for item in output {
        let Some(item) = item.as_object() else {
            continue;
        };
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                let text = item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|part| {
                        matches!(
                            part.get("type").and_then(Value::as_str),
                            Some("output_text" | "text")
                        )
                    })
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<String>();
                if !text.is_empty() {
                    messages.push(json!({
                        "type": "message",
                        "role": item.get("role").and_then(Value::as_str).unwrap_or("assistant"),
                        "content": [{"type": "output_text", "text": text}],
                    }));
                }
            }
            _ if is_replayed_call_item(&Value::Object(item.clone()), answered_approvals) => {
                messages.push(Value::Object(item.clone()));
            }
            _ => {}
        }
    }
    messages
}

fn terminal_response_id(event: &Value) -> Option<String> {
    event
        .get("response")
        .and_then(Value::as_object)
        .and_then(|response| response.get("id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(decoded_response_id)
}

fn history_terminal(event: &Value) -> bool {
    matches!(
        event.get("type").and_then(Value::as_str),
        Some("response.completed" | "response.incomplete")
    )
}

fn prepare_session_history(
    body: &mut Value,
    history: &HashMap<String, Vec<Value>>,
    cut_off_call_ids: &HashMap<String, HashSet<String>>,
) -> (Vec<Value>, Vec<Value>) {
    let current = input_messages(body.get("input"));
    let mut prior = Vec::new();
    let previous = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(previous) = previous {
        if is_warmup_response_id(&previous) {
            if let Some(object) = body.as_object_mut() {
                object.remove("previous_response_id");
            }
        } else if let Some(stored) = history.get(&decoded_response_id(&previous)) {
            let skipped = cut_off_call_ids
                .get(&decoded_response_id(&previous))
                .map(|ids| {
                    let supplied = call_ids(&current);
                    ids.difference(&supplied).cloned().collect::<HashSet<_>>()
                })
                .unwrap_or_default();
            let visible = stored
                .iter()
                .filter(|item| !has_call_id_in(item, &skipped))
                .cloned()
                .collect::<Vec<_>>();
            if !visible.is_empty() {
                prior = visible.clone();
                let mut combined = visible;
                combined.extend(current.iter().cloned());
                if let Some(object) = body.as_object_mut() {
                    object.insert("input".into(), Value::Array(combined));
                    object.remove("previous_response_id");
                }
            }
        }
    }
    (prior, current)
}

fn store_session_history(
    history: &mut HashMap<String, Vec<Value>>,
    cut_off_call_ids: &mut HashMap<String, HashSet<String>>,
    event: &Value,
    prior: &[Value],
    current: &[Value],
) {
    let Some(response_id) = terminal_response_id(event) else {
        return;
    };
    let mut combined = Vec::with_capacity(prior.len() + current.len());
    combined.extend(prior.iter().cloned());
    combined.extend(current.iter().cloned());
    let answered_approvals = answered_approval_ids(&combined);
    let output = output_history_messages(event, &answered_approvals);
    let unanswered = unanswered_call_ids(&output);
    combined.extend(output);
    if event.get("type").and_then(Value::as_str) == Some("response.incomplete") {
        cut_off_call_ids.insert(response_id.clone(), unanswered);
    }
    history.insert(response_id, combined);
}

fn error_type(status: u16) -> &'static str {
    if status == 429 {
        "rate_limit_exceeded"
    } else if (400..500).contains(&status) {
        "invalid_request_error"
    } else {
        "server_error"
    }
}

fn error_frame(status: u16, kind: &str, message: &str) -> Value {
    json!({
        "type": "error",
        "status": status,
        "error": {"type": kind, "message": message},
    })
}

async fn send_json(socket: &mut WebSocket, value: &Value) -> bool {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .is_ok()
}

async fn send_simple_error(socket: &mut WebSocket, status: u16, message: &str) -> bool {
    send_json(socket, &error_frame(status, error_type(status), message)).await
}

async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

async fn warmup_ack(socket: &mut WebSocket, event: &Value, model: &str) -> bool {
    let source = event_source(event).unwrap_or_else(|| empty_object());
    let wire_model = source
        .get("model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(model)
        .to_owned();
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_secs());
    let response = json!({
        "id": format!("resp_warmup_{}", uuid::Uuid::new_v4().simple()),
        "object": "response",
        "created_at": created_at,
        "status": "completed",
        "model": wire_model,
        "output": [],
        "usage": {"input_tokens": 0, "output_tokens": 0, "total_tokens": 0},
    });
    let mut created = response.clone();
    created["status"] = "in_progress".into();
    if !send_json(
        socket,
        &json!({"type":"response.created","response":created}),
    )
    .await
    {
        return false;
    }
    send_json(
        socket,
        &json!({"type":"response.completed","response":response}),
    )
    .await
}

fn empty_object() -> &'static serde_json::Map<String, Value> {
    static EMPTY: std::sync::LazyLock<serde_json::Map<String, Value>> =
        std::sync::LazyLock::new(serde_json::Map::new);
    &EMPTY
}

fn message_from_error_body(bytes: &[u8]) -> String {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        if let Some(message) = value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
        {
            return message.to_owned();
        }
        if let Some(message) = value.get("message").and_then(Value::as_str) {
            return message.to_owned();
        }
    }
    let text = String::from_utf8_lossy(bytes);
    if text.trim().is_empty() {
        "Request failed".into()
    } else {
        text.trim().to_owned()
    }
}

fn take_sse_payload(line: &[u8]) -> Option<&[u8]> {
    let line = line
        .strip_suffix(b"\n")
        .unwrap_or(line)
        .strip_suffix(b"\r")
        .unwrap_or_else(|| line.strip_suffix(b"\n").unwrap_or(line));
    let payload = line.strip_prefix(b"data:")?;
    Some(payload.strip_prefix(b" ").unwrap_or(payload))
}

async fn relay_response(socket: &mut WebSocket, response: Response) -> Option<Value> {
    let status = response.status();
    if !status.is_success() {
        let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let message = message_from_error_body(&bytes);
        send_simple_error(socket, status.as_u16(), &message).await;
        return None;
    }
    let mut terminal = None;
    let mut stream = response.into_body().into_data_stream();
    let mut buffered = Vec::<u8>::new();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            send_simple_error(socket, 502, "Upstream connection failed").await;
            return terminal;
        };
        buffered.extend_from_slice(&chunk);
        while let Some(index) = buffered.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffered.drain(..=index).collect();
            let Some(payload) = take_sse_payload(&line) else {
                continue;
            };
            if payload == b"[DONE]" || payload.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(payload) else {
                continue;
            };
            if history_terminal(&value) && terminal.is_none() {
                terminal = Some(value.clone());
            }
            if !send_json(socket, &value).await {
                return terminal;
            }
        }
    }
    if !buffered.is_empty()
        && let Some(payload) = take_sse_payload(&buffered)
        && payload != b"[DONE]"
        && let Ok(value) = serde_json::from_slice::<Value>(payload)
    {
        if history_terminal(&value) && terminal.is_none() {
            terminal = Some(value.clone());
        }
        send_json(socket, &value).await;
    }
    terminal
}

async fn run_turn(
    socket: &mut WebSocket,
    app: &crate::Shared,
    peer: SocketAddr,
    headers: &HeaderMap,
    body: &Value,
) -> Option<Value> {
    let mut request = axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .uri("/v1/responses")
        .body(Body::from(body.to_string()))
        .expect("websocket response request");
    request
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/event-stream".parse().unwrap());
    request.extensions_mut().insert(super::WebsocketBridgeTurn);
    for name in [
        header::AUTHORIZATION,
        header::USER_AGENT,
        header::ORIGIN,
        header::ACCEPT,
        header::ACCEPT_LANGUAGE,
    ] {
        if let Some(value) = headers.get(&name) {
            request.headers_mut().insert(name, value.clone());
        }
    }
    if let Some(value) = headers.get("x-api-key") {
        request.headers_mut().insert("x-api-key", value.clone());
    }
    let response = super::serve(State(app.clone()), ConnectInfo(peer), request).await;
    relay_response(socket, response).await
}

async fn run_session(
    socket: &mut WebSocket,
    app: crate::Shared,
    peer: SocketAddr,
    headers: HeaderMap,
    query_model: Option<String>,
) {
    let mut first = true;
    let mut session_model = query_model;
    let mut history = HashMap::<String, Vec<Value>>::new();
    let mut cut_off_call_ids = HashMap::<String, HashSet<String>>::new();
    loop {
        let Some(message) = socket.recv().await else {
            return;
        };
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                let text = error.to_string().to_lowercase();
                if text.contains("long") || text.contains("large") || text.contains("capacity") {
                    close(socket, 1009, "Message too large").await;
                }
                return;
            }
        };
        let text = match message {
            Message::Text(text) => text.to_string(),
            Message::Close(_) => return,
            _ => continue,
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => {
                if first {
                    send_simple_error(socket, 400, "First message is not valid JSON.").await;
                    close(socket, 1008, "Invalid JSON in first message").await;
                    return;
                }
                send_simple_error(socket, 400, "Invalid JSON in response.create event").await;
                continue;
            }
        };
        if value.get("type").and_then(Value::as_str) != Some("response.create") {
            if first {
                send_simple_error(
                    socket,
                    400,
                    "First message must be a response.create JSON object.",
                )
                .await;
                close(socket, 1008, "Invalid first message").await;
                return;
            }
            continue;
        }
        if first {
            if session_model.is_none() {
                session_model = extract_event_model(&value);
            }
            if session_model.is_none() {
                send_simple_error(
                    socket,
                    400,
                    "No model provided. Supply ?model=<model> in the URL or include 'model' in the first response.create event.",
                )
                .await;
                close(socket, 1008, "No model provided").await;
                return;
            }
            first = false;
        }
        let Some(model) = session_model.as_deref() else {
            ensure_no_model(socket).await;
            return;
        };
        if is_warmup(&value) {
            if !warmup_ack(socket, &value, model).await {
                return;
            }
            continue;
        }
        let mut body = response_create_body(&value);
        if let Some(object) = body.as_object_mut()
            && !object.contains_key("model")
        {
            object.insert("model".into(), Value::String(model.to_owned()));
        }
        let (prior, current) = prepare_session_history(&mut body, &history, &cut_off_call_ids);
        if let Some(event) = run_turn(socket, &app, peer, &headers, &body).await {
            store_session_history(
                &mut history,
                &mut cut_off_call_ids,
                &event,
                &prior,
                &current,
            );
        }
    }
}

async fn ensure_no_model(socket: &mut WebSocket) {
    send_simple_error(
        socket,
        400,
        "No model provided. Supply ?model=<model> in the URL or include 'model' in the first response.create event.",
    )
    .await;
    close(socket, 1008, "No model provided").await;
}

async fn handle_socket(
    mut socket: WebSocket,
    app: crate::Shared,
    peer: SocketAddr,
    headers: HeaderMap,
    query_model: Option<String>,
    limit: Duration,
) {
    let outcome = tokio::time::timeout(
        limit,
        run_session(&mut socket, app, peer, headers, query_model),
    )
    .await;
    if outcome.is_err() {
        close(&mut socket, 1000, "Session duration limit reached").await;
    }
}

pub(crate) async fn upgrade_or_serve(
    State(app): State<crate::Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: axum::extract::Request,
) -> Response {
    let (mut parts, body) = request.into_parts();
    let headers = parts.headers.clone();
    let query_model = query_model(&parts.uri);
    let Ok(upgrade) =
        <WebSocketUpgrade as FromRequestParts<crate::Shared>>::from_request_parts(&mut parts, &app)
            .await
    else {
        return super::serve(
            State(app),
            ConnectInfo(peer),
            axum::extract::Request::from_parts(parts, body),
        )
        .await;
    };
    let config = app.current();
    if !super::authorized(&config, &super::auth_value(&headers)) {
        return super::auth_error_response(&headers);
    }
    let limit = session_limit_seconds(&config);
    let max_frame = crate::launcher_settings::websocket_max_frame_bytes();
    let mut upgrade = upgrade
        .max_message_size(max_frame)
        .max_frame_size(max_frame);
    if let Some(protocol) = requested_subprotocol(&headers) {
        upgrade = upgrade.protocols(vec![protocol]);
    }
    upgrade.on_upgrade(move |socket| handle_socket(socket, app, peer, headers, query_model, limit))
}

#[allow(dead_code)]
fn _status_type_matches(status: StatusCode) -> &'static str {
    error_type(status.as_u16())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_limit_uses_original_range_and_default() {
        let mut config =
            crate::config::Config::parse("general_settings: {master_key: k}\nmodel_list: []\n")
                .unwrap();
        assert_eq!(session_limit_seconds(&config), Duration::from_secs(3600));
        config.doc["general_settings"]["responses_websocket_session_limit_seconds"] = json!(60.5);
        assert_eq!(
            session_limit_seconds(&config),
            Duration::from_secs_f64(60.5)
        );
        config.doc["general_settings"]["responses_websocket_session_limit_seconds"] = json!(59);
        assert_eq!(session_limit_seconds(&config), Duration::from_secs(3600));
    }

    #[test]
    fn response_create_accepts_flat_and_nested_events() {
        let flat = json!({"type":"response.create","model":"m","input":"hi","generate":false});
        let nested = json!({"type":"response.create","response":{"model":"m","input":"hi"}});
        assert_eq!(response_create_body(&flat)["model"], "m");
        assert_eq!(response_create_body(&flat)["stream"], true);
        assert_eq!(response_create_body(&nested)["model"], "m");
        assert!(is_warmup(&flat));
        assert!(!is_warmup(&nested));
    }

    #[test]
    fn sse_payload_handles_lf_and_crlf() {
        assert_eq!(take_sse_payload(b"data: {}\n"), Some(&b"{}"[..]));
        assert_eq!(take_sse_payload(b"data: {}\r\n"), Some(&b"{}"[..]));
        assert_eq!(take_sse_payload(b"event: x\n"), None);
    }

    #[test]
    fn response_ids_decode_litellm_encoded_response_ids() {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD
            .encode("litellm:custom_llm_provider:openai;model_id:gpt;response_id:resp_upstream");
        assert_eq!(
            decoded_response_id(&format!("resp_{encoded}")),
            "resp_upstream"
        );
        assert_eq!(decoded_response_id("resp_plain"), "resp_plain");
    }

    #[test]
    fn incomplete_response_call_ids_are_cut_off_until_the_next_turn_answers_them() {
        let output = vec![
            json!({"type":"function_call","call_id":"call_once","name":"f","arguments":"{}"}),
            json!({"type":"function_call","call_id":"call_twice","name":"f","arguments":"{}"}),
            json!({"type":"function_call","call_id":"call_twice","name":"f","arguments":"{}"}),
        ];
        assert_eq!(
            unanswered_call_ids(&output),
            HashSet::from(["call_once".to_string()])
        );

        let mut history = HashMap::new();
        history.insert(
            "resp_one".to_string(),
            vec![
                json!({"type":"message","role":"user","content":"first"}),
                json!({"type":"function_call","call_id":"call_once","name":"f","arguments":"{}"}),
            ],
        );
        let cut_off = HashMap::from([(
            "resp_one".to_string(),
            HashSet::from(["call_once".to_string()]),
        )]);
        let mut body = json!({"previous_response_id":"resp_one","input":"next"});
        let (prior, current) = prepare_session_history(&mut body, &history, &cut_off);
        assert_eq!(prior.len(), 1);
        assert_eq!(current.len(), 1);
        assert!(body["input"].to_string().contains("first"));
        assert!(!body["input"].to_string().contains("call_once"));
        assert!(body.get("previous_response_id").is_none());

        let mut supplied = json!({
            "previous_response_id":"resp_one",
            "input":[{"type":"function_call_output","call_id":"call_once","output":"done"}]
        });
        let (prior, _) = prepare_session_history(&mut supplied, &history, &cut_off);
        assert_eq!(
            prior.len(),
            2,
            "answering the call must restore the stored call item"
        );
    }

    #[test]
    fn mcp_call_history_requires_an_answered_approval_request() {
        let event = json!({"response":{"output":[
            {"type":"mcp_call","approval_request_id":"approval_yes"},
            {"type":"mcp_call","approval_request_id":"approval_no"}
        ]}});
        let answers = vec![json!({
            "type":"mcp_approval_response",
            "approval_request_id":"approval_yes"
        })];
        let answered = answered_approval_ids(&answers);
        let output = output_history_messages(&event, &answered);
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["approval_request_id"], "approval_yes");
        assert!(output_history_messages(&event, &HashSet::new()).is_empty());
    }
}
