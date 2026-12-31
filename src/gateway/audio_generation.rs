use super::{auth_error_response, auth_value, authorized, method_not_allowed, upstream_key};
use crate::{
    Shared,
    config::{Config, Route},
};
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use futures_util::StreamExt;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_AUDIO_BYTES: usize = 128 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const TASK_ID_PREFIX: &str = "aud_";

/// RFC 3986 unreserved characters survive quoting; everything else is escaped.
const QUOTE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Create,
    Status(String),
    Content(String),
}

fn valid_segment(value: &str) -> bool {
    !value.is_empty() && !value.contains('/')
}

fn decoded_segment(value: &str) -> Option<String> {
    let decoded = percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned();
    valid_segment(&decoded).then_some(decoded)
}

pub(super) fn parse_operation(operation: &str) -> Option<Action> {
    let rest = operation.strip_prefix("audio/generations")?;
    if rest.is_empty() {
        return Some(Action::Create);
    }
    let rest = rest.strip_prefix('/')?;
    if let Some(id) = rest.strip_suffix("/content") {
        return valid_segment(id)
            .then(|| decoded_segment(id))
            .flatten()
            .map(Action::Content);
    }
    valid_segment(rest)
        .then(|| decoded_segment(rest))
        .flatten()
        .map(Action::Status)
}

pub(super) fn canonical_path(path: &str) -> bool {
    if matches!(path, "/v1/audio/generations" | "/audio/generations") {
        return true;
    }
    let rest = path
        .strip_prefix("/v1/audio/generations/")
        .or_else(|| path.strip_prefix("/audio/generations/"));
    let Some(rest) = rest else {
        return false;
    };
    if let Some(id) = rest.strip_suffix("/content") {
        valid_segment(id)
    } else {
        valid_segment(rest)
    }
}

#[derive(Clone, Debug)]
struct DecodedTask {
    deployment: String,
    model: String,
    upstream: String,
}

fn encode_task_id(deployment: &str, model: &str, upstream: &str) -> String {
    let encoded = format!(
        "{{\"v\":1,\"d\":{},\"m\":{},\"i\":{}}}",
        serde_json::to_string(deployment).expect("JSON string"),
        serde_json::to_string(model).expect("JSON string"),
        serde_json::to_string(upstream).expect("JSON string"),
    );
    format!(
        "{TASK_ID_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(encoded.as_bytes())
    )
}

fn value_equals_one(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_i64() == Some(1) || number.as_f64() == Some(1.0),
        // Python's equality makes True == 1, which the original decoder accepts.
        Value::Bool(value) => *value,
        _ => false,
    }
}

fn decode_task_id(task_id: &str) -> Option<DecodedTask> {
    let encoded = task_id.strip_prefix(TASK_ID_PREFIX)?;
    if encoded.is_empty() || encoded.contains('=') {
        return None;
    }
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()?;
    let payload: Value = serde_json::from_slice(&raw).ok()?;
    let object = payload.as_object()?;
    if !value_equals_one(object.get("v")?) {
        return None;
    }
    let field = |name: &str| {
        object
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    Some(DecodedTask {
        deployment: field("d")?,
        model: field("m")?,
        upstream: field("i")?,
    })
}

fn audio_models(cfg: &Config) -> Vec<String> {
    let mut seen = HashSet::new();
    cfg.routes
        .iter()
        .filter(|route| route.audio)
        .filter_map(|route| seen.insert(route.name.clone()).then(|| route.name.clone()))
        .collect()
}

fn scalar_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        _ => String::new(),
    }
}

fn header_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        Value::Number(value) => value.to_string(),
        other => other.to_string(),
    }
}

fn model_row<'a>(cfg: &'a Config, route: &Route) -> Option<&'a Value> {
    let rows = cfg.doc["model_list"].as_array()?;
    if let Some(row) = rows
        .iter()
        .find(|row| scalar_string(&row["model_info"]["id"]) == route.id)
    {
        return Some(row);
    }
    let index = route.id.strip_prefix("route-")?.parse::<usize>().ok()?;
    rows.get(index)
}

fn upstream_model_name(model: &str) -> String {
    model
        .split_once('/')
        .map_or(model, |(_, rest)| rest)
        .to_owned()
}

fn mode_upstream_model(model: &str, mode: Option<&Value>) -> String {
    let Some(mode) = mode.and_then(Value::as_str) else {
        return model.to_owned();
    };
    let suffix = match mode.trim() {
        "voice_video" => "-Video",
        "voice_text" => "-Text",
        "voice_translation" => "-Translation",
        _ => return model.to_owned(),
    };
    if !model.to_ascii_lowercase().contains("seedaudio") {
        return model.to_owned();
    }
    for current in ["-Video", "-Text", "-Translation"] {
        if let Some(base) = model.strip_suffix(current) {
            return format!("{base}{suffix}");
        }
    }
    model.to_owned()
}

#[derive(Clone, Debug)]
struct RouteParams {
    deployment_id: String,
    api_base: String,
    api_key: String,
    model: String,
    extra_headers: Vec<(String, String)>,
    ephone_task: bool,
}

impl RouteParams {
    fn status_url(&self, task_id: &str) -> String {
        let path = if self.ephone_task {
            "task"
        } else {
            "audio/generations"
        };
        format!("{}/{}/{}", self.api_base, path, quote_component(task_id))
    }
}

fn ephone_request(mut body: Map<String, Value>, model: &str) -> Option<Map<String, Value>> {
    let input = if let Some(input) = body.remove("input") {
        input.as_object()?.clone()
    } else {
        if !has_prompt(&body) {
            return None;
        }
        body.remove("model");
        body.remove("mode");
        body
    };
    Some(Map::from_iter([
        ("model".into(), model.into()),
        ("input".into(), Value::Object(input)),
    ]))
}

fn has_prompt(body: &Map<String, Value>) -> bool {
    body.get("prompt")
        .and_then(Value::as_str)
        .is_some_and(|prompt| !prompt.trim().is_empty())
}

fn normalize_ephone_output(payload: &mut Map<String, Value>) {
    let result = payload
        .get("outputs")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .find(|url| url.starts_with("https://") || url.starts_with("http://"))
        })
        .map(str::to_owned);
    if let Some(url) = result {
        payload.insert("result_url".into(), url.into());
    }
}

fn json_result(status: u16, payload: &Value, headers: &[(&str, &str)]) -> Response {
    let bytes = serde_json::to_vec(payload).expect("JSON response serializes");
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
        .header(header::CONTENT_TYPE, "application/json");
    for (key, value) in headers {
        builder = builder.header(*key, *value);
    }
    builder
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn error_result(
    status: u16,
    message: impl Into<String>,
    kind: &str,
    code: &str,
    param: Option<&str>,
    headers: &[(&str, &str)],
) -> Response {
    json_result(
        status,
        &json!({
            "type": "error",
            "error": {
                "type": kind,
                "message": message.into(),
                "param": param,
                "code": code,
            }
        }),
        headers,
    )
}

fn audio_client(seconds: u64) -> Result<reqwest::Client, Response> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(seconds))
        .build()
        .map_err(|error| {
            error_result(
                500,
                format!("Audio HTTP client could not start: {error}"),
                "server_error",
                "audio_client_error",
                None,
                &[],
            )
        })
}

fn request_headers(params: &RouteParams, json_body: bool) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {}", params.api_key)) {
        headers.insert(header::AUTHORIZATION, value);
    }
    if json_body {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    for (key, value) in &params.extra_headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }
    headers
}

fn upstream_object(bytes: &[u8]) -> Option<Map<String, Value>> {
    match serde_json::from_slice::<Value>(bytes).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn upstream_error(status: u16, bytes: &[u8], fallback: &str) -> Response {
    if let Some(map) = upstream_object(bytes)
        && (map.contains_key("error") || map.contains_key("detail"))
    {
        return json_result(status, &Value::Object(map), &[]);
    }
    let text = String::from_utf8_lossy(bytes);
    let message = if text.is_empty() {
        fallback.to_owned()
    } else {
        text.chars().take(2000).collect()
    };
    error_result(
        status,
        message,
        if (400..500).contains(&status) {
            "invalid_request_error"
        } else {
            "upstream_error"
        },
        "audio_upstream_error",
        None,
        &[],
    )
}

fn transport_class(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        if error.is_connect() {
            "ConnectTimeout"
        } else {
            "ReadTimeout"
        }
    } else if error.is_connect() {
        "ConnectError"
    } else if error.is_body() {
        "ReadError"
    } else {
        "TransportError"
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Context {
    Create,
    Status,
}

fn transport_failure(error: &reqwest::Error, context: Context) -> Response {
    if error.is_timeout() {
        if context == Context::Create {
            return error_result(
                504,
                "Audio task creation timed out. The provider may still have accepted it; do not submit a duplicate without checking the existing task or billing state.",
                "upstream_error",
                "audio_create_timeout",
                None,
                &[],
            );
        }
        return error_result(
            504,
            "The audio provider timed out; re-query the same task id.",
            "upstream_error",
            "audio_upstream_timeout",
            None,
            &[],
        );
    }
    let mut message = format!(
        "The audio provider could not be reached: {}",
        transport_class(error)
    );
    if context == Context::Create {
        message.push_str(
            ". The POST may still have reached the provider; do not submit a duplicate without checking task or billing state.",
        );
    }
    error_result(
        502,
        message,
        "upstream_error",
        "audio_upstream_unreachable",
        None,
        &[],
    )
}

async fn upstream_json_request(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    params: &RouteParams,
    context: Context,
    json_body: Option<&Map<String, Value>>,
) -> Result<(u16, Map<String, Value>), Response> {
    let mut request = client
        .request(method, url)
        .headers(request_headers(params, json_body.is_some()));
    if let Some(body) = json_body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| transport_failure(&error, context))?;
    let status = response.status().as_u16();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| transport_failure(&error, context))?;
    if status >= 400 {
        return Err(upstream_error(
            status,
            &bytes,
            &format!("Upstream HTTP {status}"),
        ));
    }
    let Some(payload) = upstream_object(&bytes) else {
        return Err(error_result(
            502,
            "The audio provider returned a non-JSON response.",
            "upstream_error",
            "audio_upstream_invalid_response",
            None,
            &[],
        ));
    };
    Ok((status, payload))
}

fn public_base(headers: &HeaderMap) -> String {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("http")
        .to_ascii_lowercase();
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            headers
                .get("x-forwarded-host")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(',').next())
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or("localhost");
    format!("{proto}://{host}/")
}

fn quote_component(value: &str) -> String {
    utf8_percent_encode(value, QUOTE_SET).to_string()
}

fn public_result_url(public_base: &str, task_id: &str) -> String {
    format!(
        "{}/v1/audio/generations/{}/content",
        public_base.trim_end_matches('/'),
        quote_component(task_id)
    )
}

async fn route_params(app: &Shared, cfg: &Config, route: &Route) -> Result<RouteParams, Response> {
    let deployment_id = route.id.clone();
    let api_base = route.base.trim_end_matches('/').to_owned();
    let api_key = upstream_key(app, route)
        .await
        .map(|(key, _)| key)
        .unwrap_or_default();
    let row = model_row(cfg, route);
    let raw_model = row
        .map(|row| scalar_string(&row["litellm_params"]["model"]))
        .filter(|model| !model.is_empty())
        .unwrap_or_else(|| route.upstream.clone());
    let model = if row.is_some() {
        upstream_model_name(&raw_model)
    } else {
        raw_model
    };
    let mut extra_headers = Vec::new();
    if let Some(headers) = row.and_then(|row| row["litellm_params"]["extra_headers"].as_object()) {
        for (key, value) in headers {
            extra_headers.push((key.clone(), header_string(value)));
        }
    }
    if deployment_id.is_empty() {
        return Err(error_result(
            502,
            "The selected audio route has no deployment id.",
            "server_error",
            "audio_route_misconfigured",
            None,
            &[],
        ));
    }
    if api_base.is_empty() || api_key.is_empty() || model.is_empty() {
        return Err(error_result(
            502,
            "The selected audio route is missing an upstream base URL, model, or credential.",
            "server_error",
            "audio_route_misconfigured",
            None,
            &[],
        ));
    }
    Ok(RouteParams {
        deployment_id,
        api_base,
        api_key,
        model,
        extra_headers,
        ephone_task: row.is_some_and(|row| row["model_info"]["audio_task_protocol"] == "ephone"),
    })
}

async fn pick_route<'a>(app: &Shared, cfg: &'a Config, model: &str) -> Result<&'a Route, Response> {
    let gate = crate::relay::balance::Gate::load(app);
    let now = Instant::now();
    let matching: Vec<&Route> = cfg
        .routes
        .iter()
        .filter(|route| route.name == model && route.audio)
        .collect();
    let mut candidates: Vec<&Route> = matching
        .iter()
        .copied()
        .filter(|route| {
            !gate.blocks(cfg, route)
                && !route
                    .state
                    .lock()
                    .unwrap()
                    .until
                    .is_some_and(|until| until > now)
        })
        .collect();
    if candidates.is_empty() {
        let message = if matching.is_empty() {
            format!("No audio deployment is configured for model '{model}'.")
        } else {
            format!("No audio deployment is currently available for model '{model}'.")
        };
        return Err(error_result(
            503,
            message,
            "service_unavailable",
            "audio_route_unavailable",
            None,
            &[],
        ));
    }
    if candidates.len() > 1 {
        let turn = {
            let mut cursors = cfg.cursors.lock().unwrap();
            let slot = cursors.entry(model.to_owned()).or_default();
            let turn = *slot;
            *slot = slot.wrapping_add(1);
            turn
        };
        let len = candidates.len();
        candidates.rotate_left(turn % len);
    }
    Ok(candidates[0])
}

async fn read_json_body(request: &mut Request) -> Result<Map<String, Value>, Response> {
    let body = std::mem::replace(request.body_mut(), Body::empty());
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(_) => {
                return Err(error_result(
                    400,
                    "Request body must be valid JSON.",
                    "invalid_request_error",
                    "invalid_json",
                    None,
                    &[],
                ));
            }
        };
        if bytes.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
            return Err(error_result(
                413,
                "Request body exceeds the 2 MiB limit.",
                "invalid_request_error",
                "request_too_large",
                None,
                &[],
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(error_result(
            400,
            "Request body must be a JSON object.",
            "invalid_request_error",
            "invalid_json",
            None,
            &[],
        )),
        Err(_) => Err(error_result(
            400,
            "Request body must be valid JSON.",
            "invalid_request_error",
            "invalid_json",
            None,
            &[],
        )),
    }
}

async fn create(
    app: &Shared,
    cfg: &Config,
    headers: &HeaderMap,
    request: &mut Request,
) -> Response {
    let mut body = match read_json_body(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
    else {
        return error_result(
            400,
            "`model` is required.",
            "invalid_request_error",
            "missing_model",
            Some("model"),
            &[],
        );
    };
    if !has_prompt(&body) && !body.get("input").is_some_and(Value::is_object) {
        return error_result(
            400,
            "`prompt` must be a non-empty string.",
            "invalid_request_error",
            "missing_prompt",
            Some("prompt"),
            &[],
        );
    }
    if !audio_models(cfg)
        .iter()
        .any(|configured| configured == &model)
    {
        return error_result(
            400,
            format!("Model '{model}' is not a configured audio-generation route."),
            "invalid_request_error",
            "not_audio_generation_model",
            Some("model"),
            &[],
        );
    }
    let route = match pick_route(app, cfg, &model).await {
        Ok(route) => route,
        Err(response) => return response,
    };
    let params = match route_params(app, cfg, route).await {
        Ok(params) => params,
        Err(response) => return response,
    };
    let path = if params.ephone_task {
        let Some(converted) = ephone_request(body, &params.model) else {
            return error_result(
                400,
                "Expected an input object or a non-empty prompt.",
                "invalid_request_error",
                "invalid_audio_input",
                Some("input"),
                &[],
            );
        };
        body = converted;
        "task/submit"
    } else {
        if !has_prompt(&body) {
            return error_result(
                400,
                "`prompt` must be a non-empty string.",
                "invalid_request_error",
                "missing_prompt",
                Some("prompt"),
                &[],
            );
        }
        let upstream_model = mode_upstream_model(&params.model, body.get("mode"));
        body.insert("model".into(), Value::String(upstream_model));
        "audio/generations"
    };
    let client = match audio_client(120) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let url = format!("{}/{path}", params.api_base);
    let (status, mut payload) = match upstream_json_request(
        &client,
        reqwest::Method::POST,
        &url,
        &params,
        Context::Create,
        Some(&body),
    )
    .await
    {
        Ok(result) => result,
        Err(response) => return response,
    };
    let Some(task_id) = payload
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    else {
        return error_result(
            502,
            "The audio provider returned no task id.",
            "upstream_error",
            "audio_upstream_invalid_response",
            None,
            &[],
        );
    };
    if params.ephone_task {
        normalize_ephone_output(&mut payload);
    }
    let public_id = encode_task_id(&params.deployment_id, &model, &task_id);
    payload.insert("id".into(), Value::String(public_id.clone()));
    if payload.contains_key("result_url") {
        payload.insert(
            "result_url".into(),
            Value::String(public_result_url(&public_base(headers), &public_id)),
        );
    }
    json_result(status, &Value::Object(payload), &[])
}

async fn task_context(
    app: &Shared,
    cfg: &Config,
    task_id: &str,
) -> Result<(DecodedTask, RouteParams), Response> {
    let Some(decoded) = decode_task_id(task_id) else {
        return Err(error_result(
            400,
            "Invalid audio task id.",
            "invalid_request_error",
            "invalid_audio_task_id",
            Some("task_id"),
            &[],
        ));
    };
    let Some(route) = cfg
        .routes
        .iter()
        .find(|route| route.id == decoded.deployment && route.name == decoded.model)
    else {
        return Err(error_result(
            404,
            "Audio task not found.",
            "invalid_request_error",
            "audio_task_not_found",
            Some("task_id"),
            &[],
        ));
    };
    let params = route_params(app, cfg, route).await?;
    Ok((decoded, params))
}

async fn status(app: &Shared, cfg: &Config, headers: &HeaderMap, task_id: &str) -> Response {
    let (decoded, params) = match task_context(app, cfg, task_id).await {
        Ok(context) => context,
        Err(response) => return response,
    };
    let client = match audio_client(60) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let url = params.status_url(&decoded.upstream);
    let (upstream_status, mut payload) = match upstream_json_request(
        &client,
        reqwest::Method::GET,
        &url,
        &params,
        Context::Status,
        None,
    )
    .await
    {
        Ok(result) => result,
        Err(response) => return response,
    };
    if params.ephone_task {
        normalize_ephone_output(&mut payload);
    }
    payload.insert("id".into(), Value::String(task_id.to_owned()));
    let completed = payload.get("status").and_then(Value::as_str) == Some("completed");
    if (completed && !params.ephone_task) || payload.contains_key("result_url") {
        payload.insert(
            "result_url".into(),
            Value::String(public_result_url(&public_base(headers), task_id)),
        );
    }
    json_result(upstream_status, &Value::Object(payload), &[])
}

fn origin(raw: &str) -> Option<(String, String)> {
    let url = reqwest::Url::parse(raw).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let netloc = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    };
    Some((url.scheme().to_ascii_lowercase(), netloc))
}

fn safe_media_url(url: &str, base_url: &str) -> Option<String> {
    let base = reqwest::Url::parse(base_url).ok()?;
    let resolved = base.join(url).ok()?;
    if !matches!(resolved.scheme(), "http" | "https") || resolved.host_str().is_none() {
        return None;
    }
    if !resolved.username().is_empty() || resolved.password().is_some() {
        return None;
    }
    if resolved.scheme() == "http" && origin(resolved.as_str()) != origin(base_url) {
        return None;
    }
    Some(resolved.to_string())
}

fn python_string(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        other => other.to_string(),
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn failed_task_message(payload: &Map<String, Value>) -> String {
    match payload.get("error") {
        Some(Value::Object(error)) => match error.get("message") {
            Some(message) => python_string(message),
            None => "None".into(),
        },
        Some(error) if python_truthy(error) => python_string(error),
        _ => "Audio generation failed.".into(),
    }
}

fn download_failure(error: &reqwest::Error) -> Response {
    error_result(
        502,
        format!("Audio download failed: {}", transport_class(error)),
        "upstream_error",
        "audio_download_failed",
        None,
        &[],
    )
}

fn download_headers(params: &RouteParams, same_origin: bool) -> HeaderMap {
    if same_origin {
        request_headers(params, false)
    } else {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
        headers
    }
}

fn too_large() -> Response {
    error_result(
        502,
        "The audio result exceeds the 128 MiB limit.",
        "upstream_error",
        "audio_result_too_large",
        None,
        &[],
    )
}

async fn finish_download(response: reqwest::Response) -> Response {
    let status = response.status().as_u16();
    if status >= 400 {
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => return download_failure(&error),
        };
        return upstream_error(status, &bytes, &format!("Audio download HTTP {status}"));
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .unwrap_or("application/octet-stream")
        .to_owned();
    if content_type
        .to_ascii_lowercase()
        .starts_with("application/json")
    {
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => return download_failure(&error),
        };
        return upstream_error(status, &bytes, "Audio download failed");
    }
    let declared_length = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse::<u128>().ok());
    if declared_length.is_some_and(|length| length > MAX_AUDIO_BYTES as u128) {
        return too_large();
    }
    let disposition = response
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .map(|value| value.as_bytes().to_vec());
    let mut stream = response.bytes_stream();
    let mut content = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => return download_failure(&error),
        };
        if content.len().saturating_add(chunk.len()) > MAX_AUDIO_BYTES {
            return too_large();
        }
        content.extend_from_slice(&chunk);
    }
    if content.is_empty() {
        return error_result(
            502,
            "The audio provider returned an empty file.",
            "upstream_error",
            "audio_result_empty",
            None,
            &[],
        );
    }
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CACHE_CONTROL, "private, max-age=0");
    if let Ok(content_type) = HeaderValue::from_str(&content_type) {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    } else {
        builder = builder.header(header::CONTENT_TYPE, "application/octet-stream");
    }
    if let Some(disposition) = disposition
        && let Ok(disposition) = HeaderValue::from_bytes(&disposition)
    {
        builder = builder.header(header::CONTENT_DISPOSITION, disposition);
    }
    builder
        .body(Body::from(content))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn content(app: &Shared, cfg: &Config, task_id: &str) -> Response {
    let (decoded, params) = match task_context(app, cfg, task_id).await {
        Ok(context) => context,
        Err(response) => return response,
    };
    let client = match audio_client(600) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let status_url = params.status_url(&decoded.upstream);
    let (_, mut status_payload) = match upstream_json_request(
        &client,
        reqwest::Method::GET,
        &status_url,
        &params,
        Context::Status,
        None,
    )
    .await
    {
        Ok(result) => result,
        Err(response) => return response,
    };
    if params.ephone_task {
        normalize_ephone_output(&mut status_payload);
    }
    match status_payload.get("status").and_then(Value::as_str) {
        Some("completed") => {}
        Some("failed") => {
            return error_result(
                409,
                failed_task_message(&status_payload),
                "invalid_request_error",
                "audio_task_failed",
                None,
                &[],
            );
        }
        other => {
            let status_text = status_payload
                .get("status")
                .filter(|value| python_truthy(value))
                .map(python_string)
                .unwrap_or_else(|| "unknown".into());
            let _ = other;
            return error_result(
                409,
                format!(
                    "Audio task is not complete yet (status: {status_text}). Poll the status endpoint again."
                ),
                "invalid_request_error",
                "audio_not_ready",
                None,
                &[("retry-after", "5")],
            );
        }
    }
    let Some(result_url) = status_payload
        .get("result_url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
    else {
        return error_result(
            502,
            "Completed audio task has no result_url.",
            "upstream_error",
            "audio_upstream_invalid_response",
            None,
            &[],
        );
    };
    let base_url = format!("{}/", params.api_base);
    let Some(mut current) = safe_media_url(&result_url, &base_url) else {
        return error_result(
            502,
            "The provider returned an unsafe audio download URL.",
            "upstream_error",
            "audio_download_url_invalid",
            None,
            &[],
        );
    };
    let base_origin = origin(&base_url);
    let mut final_response = None;
    for hop in 0..=MAX_REDIRECTS {
        let same_origin = origin(&current) == base_origin;
        let headers = download_headers(&params, same_origin);
        let response = match client.get(&current).headers(headers).send().await {
            Ok(response) => response,
            Err(error) => return download_failure(&error),
        };
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .filter(|location| !location.is_empty())
            .map(str::to_owned);
        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(location) = location
        {
            let Some(next) = safe_media_url(&location, &current) else {
                return error_result(
                    502,
                    "The provider redirected the audio download to an unsafe URL.",
                    "upstream_error",
                    "audio_download_url_invalid",
                    None,
                    &[],
                );
            };
            current = next;
            if hop == MAX_REDIRECTS {
                final_response = Some(response);
                break;
            }
            continue;
        }
        final_response = Some(response);
        break;
    }
    match final_response {
        Some(response) => finish_download(response).await,
        None => error_result(
            502,
            "Audio download failed: TransportError",
            "upstream_error",
            "audio_download_failed",
            None,
            &[],
        ),
    }
}

pub(super) async fn handle(
    app: &Shared,
    cfg: &Config,
    headers: &HeaderMap,
    request: &mut Request,
    action: Action,
) -> Response {
    match action {
        Action::Create => create(app, cfg, headers, request).await,
        Action::Status(task_id) => status(app, cfg, headers, &task_id).await,
        Action::Content(task_id) => content(app, cfg, &task_id).await,
    }
}

/// Entry point that enforces the endpoint's method, authentication and path rules.
pub(super) async fn dispatch(
    app: &Shared,
    cfg: &Config,
    method: &axum::http::Method,
    operation: &str,
    headers: &HeaderMap,
    request: &mut Request,
) -> Option<Response> {
    let action = parse_operation(operation)?;
    let allowed = match action {
        Action::Create => method == axum::http::Method::POST,
        Action::Status(_) | Action::Content(_) => method == axum::http::Method::GET,
    };
    if !allowed {
        return Some(method_not_allowed(match action {
            Action::Create => "POST",
            Action::Status(_) | Action::Content(_) => "GET",
        }));
    }
    if !authorized(cfg, &auth_value(headers)) {
        return Some(auth_error_response(headers));
    }
    Some(handle(app, cfg, headers, request, action).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephone_task_uses_native_input_and_normalizes_output() {
        let input = json!({"model":"public","input":{"text":"hello","voice_id":"v"}});
        let request = ephone_request(input.as_object().unwrap().clone(), "vendor/model").unwrap();
        assert_eq!(
            Value::Object(request),
            json!({"model":"vendor/model","input":{"text":"hello","voice_id":"v"}})
        );
        let flat = json!({"model":"public","prompt":"hello","mode":"text","duration":2});
        let request = ephone_request(flat.as_object().unwrap().clone(), "vendor/model").unwrap();
        assert_eq!(
            Value::Object(request),
            json!({"model":"vendor/model","input":{"prompt":"hello","duration":2}})
        );
        let mut payload = json!({"status":"completed","outputs":["https://example.com/song.mp3"]});
        normalize_ephone_output(payload.as_object_mut().unwrap());
        assert_eq!(payload["result_url"], "https://example.com/song.mp3");
        let mut transcript = json!({"status":"completed","outputs":["transcribed text"]});
        normalize_ephone_output(transcript.as_object_mut().unwrap());
        assert!(transcript.get("result_url").is_none());
        assert_eq!(transcript["outputs"][0], "transcribed text");
    }

    #[test]
    fn task_ids_round_trip_with_stable_payload_shape() {
        let id = encode_task_id("deploy-1", "seed-audio-1.5", "task_abc");
        assert!(id.starts_with("aud_"));
        assert!(!id.ends_with('='));
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(id.strip_prefix("aud_").unwrap())
            .unwrap();
        assert_eq!(
            String::from_utf8(raw).unwrap(),
            r#"{"v":1,"d":"deploy-1","m":"seed-audio-1.5","i":"task_abc"}"#
        );
        let decoded = decode_task_id(&id).unwrap();
        assert_eq!(decoded.deployment, "deploy-1");
        assert_eq!(decoded.model, "seed-audio-1.5");
        assert_eq!(decoded.upstream, "task_abc");
    }

    #[test]
    fn task_ids_reject_bad_prefixes_padding_and_shapes() {
        let encode = |value: &str| {
            format!(
                "aud_{}",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value)
            )
        };
        for value in [
            "",
            "not-a-task",
            "aud_",
            "aud_abcd=",
            &encode("[]"),
            &encode(r#"{"v":2,"d":"d","m":"m","i":"i"}"#),
            &encode(r#"{"v":1,"d":"","m":"m","i":"i"}"#),
            &encode(r#"{"v":1,"d":"d","m":"m"}"#),
        ] {
            assert!(decode_task_id(value).is_none(), "{value}");
        }
    }

    #[test]
    fn seed_audio_modes_switch_the_matching_upstream_suffix() {
        let mode = |value: &str| Some(Value::String(value.into()));
        assert_eq!(
            mode_upstream_model("MF-SeedAudio-1.5-Video", mode("voice_text").as_ref()),
            "MF-SeedAudio-1.5-Text"
        );
        assert_eq!(
            mode_upstream_model(
                "MF-SeedAudio-1.5-Text",
                mode(" voice_translation ").as_ref()
            ),
            "MF-SeedAudio-1.5-Translation"
        );
        assert_eq!(
            mode_upstream_model("MF-SeedAudio-1.5-Translation", mode("voice_video").as_ref()),
            "MF-SeedAudio-1.5-Video"
        );
        assert_eq!(
            mode_upstream_model("MF-SeedAudio-1.5", mode("voice_text").as_ref()),
            "MF-SeedAudio-1.5"
        );
        assert_eq!(
            mode_upstream_model("other-audio-Video", mode("voice_text").as_ref()),
            "other-audio-Video"
        );
        assert_eq!(
            mode_upstream_model("MF-SeedAudio-1.5-Video", mode("unknown").as_ref()),
            "MF-SeedAudio-1.5-Video"
        );
        assert_eq!(
            mode_upstream_model("MF-SeedAudio-1.5-Video", Some(&Value::Null)),
            "MF-SeedAudio-1.5-Video"
        );
    }

    #[test]
    fn download_urls_are_resolved_and_restricted() {
        let base = "https://provider.test/v1/";
        assert_eq!(
            safe_media_url("tasks/task/content", base).unwrap(),
            "https://provider.test/v1/tasks/task/content"
        );
        assert_eq!(
            safe_media_url("https://cdn.test/a.mp3", "https://provider.test/v1/").unwrap(),
            "https://cdn.test/a.mp3"
        );
        assert!(safe_media_url("http://cdn.test/a.mp3", base).is_none());
        assert!(safe_media_url("file:///tmp/audio.mp3", base).is_none());
        assert!(safe_media_url("https://user:pass@provider.test/a", base).is_none());
        assert!(safe_media_url("http://cdn.test/a.mp3", "http://provider.test/v1/").is_none());
        assert!(safe_media_url("http://provider.test:81/a", "http://provider.test/v1/").is_none());
    }

    #[test]
    fn cross_origin_download_hops_drop_provider_credentials() {
        let params = RouteParams {
            deployment_id: "deploy-1".into(),
            api_base: "https://provider.test/v1".into(),
            api_key: "upstream-secret".into(),
            model: "MF-SeedAudio-1.5-Video".into(),
            extra_headers: vec![("X-Provider-Marker".into(), "routing".into())],
            ephone_task: false,
        };
        let same = download_headers(&params, true);
        assert_eq!(
            same.get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer upstream-secret")
        );
        assert_eq!(
            same.get("x-provider-marker")
                .and_then(|value| value.to_str().ok()),
            Some("routing")
        );
        let cross = download_headers(&params, false);
        assert!(cross.get(header::AUTHORIZATION).is_none());
        assert!(cross.get("x-provider-marker").is_none());
        assert_eq!(
            cross
                .get(header::ACCEPT)
                .and_then(|value| value.to_str().ok()),
            Some("*/*")
        );
    }

    #[test]
    fn path_parsing_quotes_reserved_characters() {
        assert_eq!(quote_component("a b/c?d&中"), "a%20b%2Fc%3Fd%26%E4%B8%AD");
        assert_eq!(quote_component("aud_abc-DEF_.~123"), "aud_abc-DEF_.~123");
        assert_eq!(parse_operation("audio/generations"), Some(Action::Create));
        assert_eq!(
            parse_operation("audio/generations/aud_x"),
            Some(Action::Status("aud_x".into()))
        );
        assert_eq!(
            parse_operation("audio/generations/aud_x/content"),
            Some(Action::Content("aud_x".into()))
        );
        assert!(parse_operation("audio/generations/a/b").is_none());
        assert!(canonical_path("/v1/audio/generations"));
        assert!(canonical_path("/audio/generations/aud_x/content"));
        assert!(!canonical_path("/v1/audio/generations/aud_x/extra"));
    }
}
