//! Runtime merge layer for gateway-owned media generation tools.

use axum::{
    body::Body,
    http::{StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};

use super::generation_requests::{self, FollowupPlan, GenerationCall, MediaRoutes, Protocol};
use super::generation_wires::{CompleteStep, FollowupAnswer};

pub(super) use super::generation_stream::{FollowupDispatch, FollowupFailure};

pub(super) struct StreamAdapter {
    pub protocol: Protocol,
    pub routes: MediaRoutes,
    pub request: Value,
    pub followup: FollowupDispatch,
}

fn build_error(error: generation_requests::FollowupBuildError) -> FollowupFailure {
    FollowupFailure::message(StatusCode::BAD_GATEWAY, error.to_string())
}

async fn resolve_followup(
    calls: &[GenerationCall],
    routes: &MediaRoutes,
    request: &Value,
    protocol: Protocol,
    followup: &FollowupDispatch,
) -> Result<FollowupAnswer, FollowupFailure> {
    let plan = generation_requests::build_followup(calls, routes, request, protocol)
        .map_err(build_error)?;
    match plan {
        FollowupPlan::Manual(text) => Ok(FollowupAnswer::Text(text)),
        FollowupPlan::Request(plan) => {
            let mut payload = followup(plan.body).await?;
            if protocol == Protocol::Responses {
                super::generation_restore::Restoration::from_request(request)
                    .restore_response(&mut payload);
            }
            Ok(FollowupAnswer::Payload(payload))
        }
    }
}

fn responses_message(text: &str) -> Value {
    json!({
        "type": "message",
        "id": format!("msg_{}", uuid::Uuid::new_v4().simple()),
        "role": "assistant",
        "status": "completed",
        "content": [{
            "type": "output_text",
            "text": text,
            "annotations": [],
        }],
    })
}

fn merge_responses_result(payload: &Value, kept: Vec<Value>, result: &Value) -> Value {
    let mut updated = payload.clone();
    let mut output = kept;
    output.extend(result["output"].as_array().cloned().unwrap_or_default());
    updated["output"] = Value::Array(output);
    for key in ["status", "error", "incomplete_details"] {
        if let Some(value) = result.get(key) {
            updated[key] = value.clone();
        }
    }
    updated
}

async fn execute_payload(
    payload: Value,
    protocol: Protocol,
    routes: &MediaRoutes,
    request: &Value,
    followup: &FollowupDispatch,
) -> Result<Option<Value>, FollowupFailure> {
    if protocol == Protocol::Responses {
        let output = payload
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let calls: Vec<GenerationCall> = output
            .iter()
            .filter(|item| generation_requests::is_owned(item, routes))
            .filter_map(GenerationCall::from_value)
            .collect();
        if payload.get("status").and_then(Value::as_str) != Some("completed") || calls.is_empty() {
            return Ok(None);
        }
        let kept = output
            .into_iter()
            .filter(|item| !generation_requests::is_owned(item, routes))
            .collect();
        let answer = resolve_followup(&calls, routes, request, protocol, followup).await?;
        let result = match answer {
            FollowupAnswer::Text(text) => json!({"output":[responses_message(&text)]}),
            FollowupAnswer::Payload(result) => result,
        };
        return Ok(Some(merge_responses_result(&payload, kept, &result)));
    }

    let routes_set: super::generation_wires::RouteSet = routes.into();
    let CompleteStep::Followup { calls, pending } =
        super::generation_wires::prepare_complete(payload, protocol.into(), &routes_set)
    else {
        return Ok(None);
    };
    let calls: Vec<GenerationCall> = calls.into_iter().map(Into::into).collect();
    let answer = resolve_followup(&calls, routes, request, protocol, followup).await?;
    pending
        .finish(answer)
        .map(Some)
        .map_err(|error| FollowupFailure::message(StatusCode::BAD_GATEWAY, error.to_string()))
}

fn replace_body(mut parts: axum::http::response::Parts, body: Body) -> Response {
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, body)
}

fn error_body(protocol: Protocol, failure: &FollowupFailure) -> Value {
    let error = failure.error_for(protocol);
    match protocol {
        Protocol::Messages => json!({"type":"error","error":error}),
        _ => json!({"error":error}),
    }
}

/// Merge an owned media call found in a complete JSON answer. Status, headers
/// and untouched bytes are preserved whenever no owned call needs a followup.
pub(super) async fn execute_response(
    response: Response,
    protocol: Protocol,
    routes: &MediaRoutes,
    request: &Value,
    followup: &FollowupDispatch,
) -> Response {
    if routes.is_empty()
        || !response.status().is_success()
        || !response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"))
    {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024 * 1024).await else {
        return replace_body(parts, Body::empty());
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&bytes) else {
        return replace_body(parts, Body::from(bytes));
    };
    match execute_payload(payload, protocol, routes, request, followup).await {
        Ok(Some(updated)) => replace_body(parts, Body::from(updated.to_string())),
        Ok(None) => replace_body(parts, Body::from(bytes)),
        Err(failure) => {
            let mut parts = parts;
            parts.status = failure.status;
            parts.headers.insert(
                header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            );
            let generated = error_body(protocol, &failure);
            replace_body(parts, Body::from(generated.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn routes() -> MediaRoutes {
        MediaRoutes {
            image: vec!["image-model".into()],
            video: vec![],
            audio: vec![],
            ..Default::default()
        }
    }

    fn json_response(value: Value) -> Response {
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(value.to_string()))
            .unwrap()
    }

    fn callback(answer: Value) -> (FollowupDispatch, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let followup: FollowupDispatch = Arc::new(move |_| {
            let answer = answer.clone();
            let counter = counter.clone();
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(answer)
            })
        });
        (followup, calls)
    }

    #[tokio::test]
    async fn chat_manual_replaces_owned_call_and_keeps_client_call() {
        let payload = json!({
            "choices":[{
                "message":{
                    "content":null,
                    "tool_calls":[
                        {"index":0,"type":"function","function":{"name":"image_generation","arguments":"{}"}},
                        {"index":1,"type":"function","function":{"name":"lookup","arguments":"{}"}}
                    ]
                },
                "finish_reason":"tool_calls"
            }]
        });
        let (followup, calls) = callback(Value::Null);
        let request = json!({"model":"chat","messages":[]});
        let response = execute_response(
            json_response(payload),
            Protocol::Chat,
            &routes(),
            &request,
            &followup,
        )
        .await;
        let value: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            value["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "lookup"
        );
        assert!(
            value["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .contains("image-model")
        );
    }

    #[tokio::test]
    async fn responses_manual_becomes_an_assistant_message() {
        let payload = json!({
            "status":"completed",
            "output":[{"type":"function_call","name":"image_generation","call_id":"c1","arguments":"{}"}]
        });
        let (followup, calls) = callback(Value::Null);
        let response = execute_response(
            json_response(payload),
            Protocol::Responses,
            &routes(),
            &json!({"model":"chat","input":"draw"}),
            &followup,
        )
        .await;
        let value: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(value["output"][0]["type"], "message");
        assert!(
            value["output"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("image-model")
        );
    }

    #[tokio::test]
    async fn responses_followup_restores_codex_custom_and_search_tools() {
        let payload = json!({
            "status":"completed",
            "output":[{
                "type":"function_call",
                "name":"image_generation",
                "call_id":"guide",
                "arguments":"{}"
            }]
        });
        let answer = json!({
            "status":"completed",
            "output":[
                {
                    "type":"function_call",
                    "id":"fc_run",
                    "name":"exec",
                    "call_id":"run",
                    "arguments":"{\"input\":\"text(42)\"}"
                },
                {
                    "type":"function_call",
                    "name":"tool_search",
                    "call_id":"lookup",
                    "arguments":"{}"
                }
            ]
        });
        let (followup, calls) = callback(answer);
        let request = json!({
            "model":"Chat",
            "input":[
                {
                    "type":"additional_tools",
                    "tools":[
                        {
                            "type":"namespace",
                            "name":"functions",
                            "tools":[{"type":"custom","name":"exec"}]
                        },
                        {"type":"tool_search","execution":"client"}
                    ]
                },
                {"role":"user","content":"animate"}
            ]
        });
        let response = execute_response(
            json_response(payload),
            Protocol::Responses,
            &routes(),
            &request,
            &followup,
        )
        .await;
        let value: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(value["output"][0]["type"], "custom_tool_call");
        assert_eq!(value["output"][0]["id"], "ctc_run");
        assert_eq!(value["output"][0]["namespace"], "functions");
        assert_eq!(value["output"][0]["name"], "exec");
        assert_eq!(value["output"][0]["call_id"], "run");
        assert_eq!(value["output"][0]["input"], "text(42)");
        assert!(value["output"][0].get("arguments").is_none());
        assert_eq!(value["output"][1]["type"], "tool_search_call");
        assert_eq!(value["output"][1]["arguments"], json!({}));
        assert_eq!(value["output"][1]["call_id"], "lookup");
    }
}
