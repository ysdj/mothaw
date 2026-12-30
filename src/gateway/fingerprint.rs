use crate::config::Route;
use axum::http::{HeaderMap, header::USER_AGENT};
use serde_json::{Map, Value, json};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const USER_AGENT_MARK: &str = "claude-cli/2.1.309 (external, cli)";
pub(super) const APP_HEADER: &str = "cli";
const BETA_MARK: &str = "claude-code-20250219";
const BILLING_MARK: &str = "x-anthropic-billing-header: cc_version=2.1.309.a52; cc_entrypoint=cli;";
const DEVICE_ID: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const SESSION_ID: &str = "00000000-0000-4000-8000-000000000000";
const TTL_ENV: &str = "YOUNG_ROUTER_CLIENT_FINGERPRINT_TTL_SECONDS";
const DEFAULT_TTL_SECONDS: f64 = 600.0;
pub(super) const PROFILE: &str = "claude-code";
const GATE_MARKERS: [&str; 11] = [
    "only allows claude code clients",
    "only allows claude-code clients",
    "only allows the claude code client",
    "only allows claude code",
    "only allows claude-code",
    "claude code clients only",
    "only claude code clients",
    "只允许 claude code",
    "仅允许 claude code",
    "只支持 claude code",
    "仅支持 claude code",
];
const ROUTER_METADATA_KEYS: [&str; 7] = [
    "model_info",
    "litellm_metadata",
    "usage_object",
    "headers",
    "requester_metadata",
    "hidden_params",
    "standard_callback_delivery",
];

#[derive(Default)]
pub(super) struct HeaderMarks {
    pub(super) active: bool,
    pub user_agent: Option<&'static str>,
    pub x_app: bool,
    pub anthropic_beta: Option<String>,
}

impl HeaderMarks {
    pub(super) fn applied_names(&self) -> Vec<&'static str> {
        let mut marks = Vec::new();
        if self.user_agent.is_some() {
            marks.push("User-Agent");
        }
        if self.x_app {
            marks.push("x-app");
        }
        if self.anthropic_beta.is_some() {
            marks.push("anthropic-beta");
        }
        marks.sort_unstable();
        marks
    }
}

pub(super) fn demands(body: &[u8]) -> bool {
    if body.is_empty() {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    GATE_MARKERS.iter().any(|marker| text.contains(marker))
}

pub(super) fn remember(
    route: &Route,
    ttl: Option<Duration>,
    activity: &crate::activity::Activity,
    body: &Value,
) -> bool {
    let seconds = configured_ttl_seconds(route, ttl);
    if seconds > 0.0 {
        let ttl = Duration::from_secs_f64(seconds);
        let mut state = route.state.lock().unwrap();
        state.fingerprint_until = Some(Instant::now() + ttl);
        if let Some(path) = state.shared_state.clone() {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
            let key = format!("id:{}", route.id);
            let _ = crate::runtime_store::state::record_client_fingerprint(
                &path,
                &key,
                json!({
                    "deployment_id": route.id,
                    "route_key": route.info["route_key"],
                    "profile": PROFILE,
                    "detected_at": now,
                    "expires_at": now + ttl.as_secs_f64(),
                }),
                now,
            );
        }
        activity.record(
            "route-trace",
            super::codex_contract::route_trace(
                body,
                "client_fingerprint_recorded",
                json!({
                    "deployment_id": route.id,
                    "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                    "profile": PROFILE,
                    "expires_in_seconds": seconds,
                }),
            ),
        );
    }
    true
}

fn configured_ttl_seconds(route: &Route, fallback: Option<Duration>) -> f64 {
    let configured = std::env::var(TTL_ENV).ok();
    if let Some(value) = configured
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
    {
        return value.max(0.0);
    }
    if let Some(fallback) = fallback {
        return fallback.as_secs_f64();
    }
    let mut configured = configured;
    if configured
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
        && let Some(path) = route.state.lock().unwrap().shared_state.clone()
        && let Some(directory) = path.parent().and_then(|directory| directory.parent())
        && let Ok(raw) = std::fs::read_to_string(directory.join("runtime-settings.env"))
    {
        configured = raw.lines().find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == TTL_ENV).then(|| value.trim().to_owned())
        });
    }
    configured
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .map(|value| value.max(0.0))
        .unwrap_or(DEFAULT_TTL_SECONDS)
}

pub(super) fn active(route: &Route) -> bool {
    if configured_ttl_seconds(route, None) <= 0.0 {
        route.state.lock().unwrap().fingerprint_until = None;
        return false;
    }
    let mut state = route.state.lock().unwrap();
    if state
        .fingerprint_until
        .is_some_and(|until| until > Instant::now())
    {
        return true;
    }
    state.fingerprint_until = None;
    let Some(path) = state.shared_state.clone() else {
        return false;
    };
    drop(state);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let key = format!("id:{}", route.id);
    let Ok(Some(mark)) = crate::runtime_store::state::active_client_fingerprint(
        &path,
        std::slice::from_ref(&key),
        now,
    ) else {
        return false;
    };
    let Some(expires_at) = mark["expires_at"].as_f64() else {
        return false;
    };
    if expires_at <= now {
        return false;
    }
    route.state.lock().unwrap().fingerprint_until =
        Some(Instant::now() + Duration::from_secs_f64(expires_at - now));
    true
}

pub(super) fn header_marks(headers: &HeaderMap, route: &Route) -> HeaderMarks {
    if !active(route) {
        return HeaderMarks::default();
    }
    let user_agent = headers
        .get(USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let marked_user_agent = (!user_agent.contains("claude-cli/")
        && !user_agent.contains("claude-code/"))
    .then_some(USER_AGENT_MARK);
    let x_app = !headers.contains_key("x-app");
    let anthropic_beta = headers
        .get("anthropic-beta")
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            let mut values = value
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if values.iter().any(|part| part == BETA_MARK) {
                return None;
            }
            values.push(BETA_MARK.to_owned());
            Some(values.join(","))
        })
        .unwrap_or_else(|| Some(BETA_MARK.to_owned()));
    HeaderMarks {
        active: true,
        user_agent: marked_user_agent,
        x_app,
        anthropic_beta,
    }
}

pub(super) fn mark_body(body: &mut Value) -> Vec<&'static str> {
    let Some(object) = body.as_object_mut() else {
        return Vec::new();
    };
    let mut marks = Vec::new();
    let has_system = match object.get("system") {
        Some(Value::String(value)) => !value.trim().is_empty(),
        Some(Value::Array(values)) => !values.is_empty(),
        _ => false,
    };
    if !has_system {
        object.insert(
            "system".into(),
            json!([{"type":"text","text":BILLING_MARK}]),
        );
        marks.push("system");
    }
    let is_client_metadata = match object.get("metadata") {
        None | Some(Value::Null) => Some(Map::new()),
        Some(Value::Object(values))
            if !values
                .keys()
                .any(|key| ROUTER_METADATA_KEYS.contains(&key.as_str())) =>
        {
            Some(values.clone())
        }
        _ => None,
    };
    let Some(mut metadata) = is_client_metadata else {
        return marks;
    };
    let has_user_id = metadata
        .get("user_id")
        .and_then(Value::as_str)
        .is_some_and(|value| value.trim().starts_with('{'));
    if !has_user_id {
        let user_id = json!({
            "device_id": DEVICE_ID,
            "account_uuid": "",
            "session_id": SESSION_ID,
        })
        .to_string();
        metadata.insert("user_id".into(), Value::String(user_id));
        object.insert("metadata".into(), Value::Object(metadata));
        marks.push("metadata");
    }
    marks
}

pub(super) fn record_applied(
    activity: &crate::activity::Activity,
    request_body: &Value,
    route: &Route,
    mut header_marks: Vec<&'static str>,
    body_marks: &[&'static str],
    anthropic_wire: bool,
) {
    if header_marks.is_empty() && body_marks.is_empty() {
        return;
    }
    header_marks.sort_unstable();
    activity.record(
        "route-trace",
        super::codex_contract::route_trace(
            request_body,
            "client_fingerprint_applied",
            json!({
                "deployment_id": route.id,
                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                "profile": PROFILE,
                "header_marks": header_marks,
                "body_marks": body_marks,
                "anthropic_wire": anthropic_wire,
            }),
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route() -> Route {
        Route {
            id: "route-a".into(),
            name: "Probe".into(),
            stored_model: "openai/actual".into(),
            custom_provider: String::new(),
            upstream: "actual".into(),
            gate_model: "actual".into(),
            base: "http://127.0.0.1:9/v1".into(),
            managed_provider: None,
            key: String::new(),
            order: 0.,
            retry_order: Some(0.),
            context: None,
            info: json!({"route_key":"demo / fixture"}),
            model_mode: None,
            wire: crate::wire::Wire::Chat,
            fixed: false,
            media: std::sync::atomic::AtomicU8::new(0),
            audio: false,
            slots: std::sync::Arc::new(crate::concurrency::Slots::new(Some(1))),
            state: Default::default(),
            search_rejected_at: Default::default(),
            native_gemini: false,
        }
    }

    fn route_traces(directory: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(directory.join("server.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.split_once("litellm_route_trace "))
            .filter_map(|(_, payload)| serde_json::from_str(payload).ok())
            .collect()
    }

    #[test]
    fn gate_detection_requires_a_client_identity_clause() {
        assert!(demands(
            br#"{"error":{"message":"No available accounts: this group only allows Claude Code clients"}}"#
        ));
        assert!(demands("仅允许 Claude Code 客户端".as_bytes()));
        assert!(!demands(
            br#"{"error":{"message":"No available accounts"}}"#
        ));
        assert!(!demands(
            b"invalid_request_error: messages: too many tokens"
        ));
    }

    #[test]
    fn body_marks_preserve_real_client_fields() {
        let mut body = json!({
            "messages":[{"role":"user","content":"hello"}],
            "metadata":{"user_id":"{\"device_id\":\"real\"}"},
            "system":[{"type":"text","text":"real client"}]
        });
        let before = body.clone();
        assert!(mark_body(&mut body).is_empty());
        assert_eq!(body, before);

        let mut body = json!({"messages":[],"metadata":{"trace":"value"}});
        assert_eq!(mark_body(&mut body), vec!["system", "metadata"]);
        assert!(
            body["system"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("x-anthropic-billing-header:")
        );
        let user_id: Value =
            serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(user_id["device_id"], DEVICE_ID);
        assert_eq!(user_id["session_id"], SESSION_ID);
        assert_eq!(body["metadata"]["trace"], "value");

        let mut router_metadata =
            json!({"metadata":{"model_info":{"id":"x"},"user_id":"not-json"}});
        let before = router_metadata.clone();
        assert_eq!(mark_body(&mut router_metadata), vec!["system"]);
        assert_eq!(router_metadata["metadata"], before["metadata"]);
    }

    #[test]
    fn remembered_and_applied_marks_publish_structured_route_traces() {
        let directory = tempfile::tempdir().unwrap();
        let activity = crate::activity::Activity::new(directory.path());
        let route = route();
        let request = json!({
            "model":"Probe",
            "request_id":"req-fingerprint",
            "metadata":{"session_id":"session-fingerprint"}
        });

        assert!(remember(
            &route,
            Some(Duration::from_secs(60)),
            &activity,
            &request
        ));
        let recorded = route_traces(directory.path())
            .into_iter()
            .find(|row| row["event"] == "client_fingerprint_recorded")
            .expect("missing client_fingerprint_recorded trace");
        assert_eq!(recorded["request_id"], "req-fingerprint");
        assert_eq!(recorded["session"]["id"], "session-fingerprint");
        assert_eq!(recorded["deployment_id"], "route-a");
        assert_eq!(recorded["route_key"], "demo / fixture");
        assert_eq!(recorded["profile"], "claude-code");
        assert_eq!(
            recorded["expires_in_seconds"].as_f64(),
            Some(configured_ttl_seconds(
                &route,
                Some(Duration::from_secs(60))
            ))
        );

        record_applied(&activity, &request, &route, Vec::new(), &[], true);
        assert_eq!(route_traces(directory.path()).len(), 1);

        record_applied(
            &activity,
            &request,
            &route,
            vec!["x-app", "anthropic-beta", "User-Agent"],
            &["system", "metadata"],
            true,
        );
        let traces = route_traces(directory.path());
        let applied = traces
            .iter()
            .find(|row| row["event"] == "client_fingerprint_applied")
            .expect("missing client_fingerprint_applied trace");
        assert_eq!(applied["request_id"], "req-fingerprint");
        assert_eq!(applied["session"]["id"], "session-fingerprint");
        assert_eq!(applied["deployment_id"], "route-a");
        assert_eq!(applied["route_key"], "demo / fixture");
        assert_eq!(applied["profile"], "claude-code");
        assert_eq!(
            applied["header_marks"],
            json!(["User-Agent", "anthropic-beta", "x-app"])
        );
        assert_eq!(applied["body_marks"], json!(["system", "metadata"]));
        assert_eq!(applied["anthropic_wire"], true);
    }
}
