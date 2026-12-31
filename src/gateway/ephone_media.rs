use super::upstream_key;
use crate::{
    Shared,
    config::{ModelMode, Route},
    media::Upload,
};
use axum::{
    Json,
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use reqwest::Url;
use serde_json::{Map, Value, json};
use std::{net::IpAddr, time::Duration};

const TASK_TIMEOUT: Duration = Duration::from_secs(600);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_secs(3);
const MAX_TASK_JSON: usize = 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

pub(super) fn enabled(route: &Route, operation: &str) -> bool {
    route.info["media_task_protocol"] == "ephone"
        && matches!(
            (route.model_mode, operation),
            (Some(ModelMode::Video), "videos")
                | (
                    Some(ModelMode::Image),
                    "images/generations" | "images/edits"
                )
        )
}

fn error(status: StatusCode, message: &'static str) -> Response {
    let kind = match status {
        StatusCode::BAD_REQUEST => "invalid_request_error",
        StatusCode::UNAUTHORIZED => "authentication_error",
        _ => "api_error",
    };
    (
        status,
        Json(json!({"error":{"type":kind,"message":message}})),
    )
        .into_response()
}

fn invalid(message: &'static str) -> Response {
    error(StatusCode::BAD_REQUEST, message)
}

pub(super) fn allows_promptless(
    cfg: &crate::config::Config,
    operation: &str,
    body: &Value,
) -> bool {
    let Some(name) = body["model"].as_str().and_then(|model| cfg.resolve(model)) else {
        return false;
    };
    let mut matched = false;
    for route in cfg.routes.iter().filter(|route| route.name == name) {
        if !enabled(route, operation) {
            return false;
        }
        matched = true;
    }
    matched
        && [
            "input",
            "task_id",
            "draft_id",
            "contents",
            "first_frame",
            "image",
            "images",
        ]
        .iter()
        .any(|field| !body[*field].is_null())
}

fn bad_task() -> Response {
    error(StatusCode::BAD_GATEWAY, "Invalid ePhone task response")
}

fn task_url(route: &Route, segment: &str) -> Option<Url> {
    let base = route.base.trim_end_matches('/');
    let base = base
        .strip_suffix("/v1/task/submit")
        .or_else(|| base.strip_suffix("/v1/task"))
        .map_or_else(
            || crate::wire::endpoint_for(base, "task"),
            |base| format!("{base}/v1/task"),
        );
    let mut url = Url::parse(&base).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    url.path_segments_mut().ok()?.push(segment);
    Some(url)
}

fn rename(input: &mut Map<String, Value>, from: &str, to: &str) {
    if let Some(value) = input.remove(from) {
        input.entry(to).or_insert(value);
    }
}

fn as_array(value: Value) -> Value {
    if value.is_array() {
        value
    } else {
        json!([value])
    }
}

fn image_source(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value["image_url"].as_str())
        .or_else(|| value["image_url"]["url"].as_str())
        .or_else(|| value["url"].as_str())
}

fn move_settings(input: &mut Map<String, Value>, fields: &[&str]) -> Result<(), Response> {
    let mut settings = match input.remove("settings") {
        Some(Value::Object(settings)) => settings,
        Some(_) => return Err(invalid("settings must be an object")),
        None => Map::new(),
    };
    for field in fields {
        if let Some(value) = input.remove(*field) {
            settings.entry(*field).or_insert(value);
        }
    }
    integer(&mut settings, "duration")?;
    integer(&mut settings, "n")?;
    if !settings.is_empty() {
        input.insert("settings".into(), Value::Object(settings));
    }
    Ok(())
}

fn integer(input: &mut Map<String, Value>, field: &str) -> Result<(), Response> {
    if let Some(value) = input.get_mut(field) {
        let number = value
            .as_i64()
            .or_else(|| value.as_str()?.trim().parse().ok())
            .ok_or_else(|| invalid("Expected an integer media parameter"))?;
        *value = json!(number);
    }
    Ok(())
}

fn video_input(input: &mut Map<String, Value>, model: &str) -> Result<(), Response> {
    rename(input, "seconds", "duration");
    integer(input, "duration")?;
    let (family, variant) = model.split_once('/').unwrap_or((model, ""));
    let kling = matches!(
        family,
        "kling-4.5-preview" | "kling-4.0" | "kling-4.0-flash"
    );
    let wan = matches!(
        family,
        "happywan" | "happywan-prime" | "wan3.0-video" | "wan3.0-video-prime"
    );
    let minimax = family == "MiniMax-H3";
    if let Some(size) = input.remove("size") {
        if let Some((width, height)) = size
            .as_str()
            .and_then(|s| s.split_once('x'))
            .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
            .filter(|(w, h)| *w > 0 && *h > 0)
        {
            let (mut a, mut b) = (width, height);
            while b != 0 {
                (a, b) = (b, a % b);
            }
            input
                .entry("aspect_ratio")
                .or_insert_with(|| json!(format!("{}:{}", width / a, height / a)));
            if !minimax {
                input
                    .entry("resolution")
                    .or_insert_with(|| json!(format!("{}p", width.min(height))));
            }
        } else if size != "auto" {
            return Err(invalid("size must be width x height or auto"));
        }
    }
    if wan || minimax {
        rename(input, "aspect_ratio", "ratio");
        rename(input, "generate_audio", "audio");
        if let Some(resolution) = input.get("resolution").and_then(Value::as_str) {
            input.insert("resolution".into(), json!(resolution.to_ascii_uppercase()));
        }
    } else {
        rename(input, "ratio", "aspect_ratio");
    }
    if let Some(reference) = input.remove("input_reference") {
        input.entry("first_frame").or_insert(reference);
    }
    if !kling {
        for (alias, field) in [
            ("images", "reference_images"),
            ("videos", "reference_videos"),
            ("audios", "reference_audio"),
        ] {
            if let Some(value) = input.remove(alias) {
                input.entry(field).or_insert_with(|| as_array(value));
            }
        }
        return Ok(());
    }
    if let Some(resolution) = input.get("resolution").and_then(Value::as_str) {
        input.insert("resolution".into(), json!(resolution.to_ascii_lowercase()));
    }
    let mut fields = vec!["resolution"];
    if variant != "draft-to-video" {
        fields.push("duration");
        if family == "kling-4.5-preview" {
            fields.push("prompt_mode");
        } else if family == "kling-4.0" {
            fields.push("dynamic_range");
        } else if variant == "omni-video" {
            fields.push("audio");
        }
        if variant == "image-to-video" {
            // Image-to-video derives its aspect ratio from the first frame.
            input.remove("aspect_ratio");
        } else {
            fields.push("aspect_ratio");
        }
    }
    move_settings(input, &fields)?;
    if matches!(variant, "image-to-video" | "omni-video") && !input.contains_key("contents") {
        pack_contents(input, false)?;
    }
    Ok(())
}

fn pack_contents(input: &mut Map<String, Value>, image: bool) -> Result<(), Response> {
    let mut contents = Vec::new();
    if let Some(prompt) = input.remove("prompt") {
        contents.push(json!({"type":"prompt", "text":prompt}));
    }
    for field in ["first_frame", "middle_frame", "last_frame"] {
        if !image && let Some(value) = input.remove(field) {
            let url = image_source(&value).ok_or_else(|| invalid("Invalid video frame"))?;
            contents.push(json!({"type":field, "url":url}));
        }
    }
    if image && let Some(Value::Array(images)) = input.remove("images") {
        contents.extend(
            images
                .into_iter()
                .map(|url| json!({"type":"refer_image", "url":url})),
        );
    }
    input.insert("contents".into(), json!(contents));
    Ok(())
}

fn image_input(input: &mut Map<String, Value>, model: &str) -> Result<(), Response> {
    if model.starts_with("midjourney-") {
        integer(input, "index")?;
        if input.get("n").is_some_and(|n| n == 1 || n == "1") {
            input.remove("n");
        }
        if matches!(
            model,
            "midjourney-edit" | "midjourney-retexture" | "midjourney-describe"
        ) {
            rename(input, "images", "image");
            let image = input
                .get("image")
                .and_then(|value| match value {
                    Value::Array(items) if items.len() == 1 => image_source(&items[0]),
                    other => image_source(other),
                })
                .ok_or_else(|| invalid("Expected a single image"))?;
            input.insert("image".into(), json!(image));
            return Ok(());
        }
        if !matches!(
            model,
            "midjourney-imagine" | "midjourney-blend" | "midjourney-upload"
        ) && !input
            .get("task_id")
            .and_then(Value::as_str)
            .is_some_and(crate::media::valid_id)
        {
            return Err(invalid("Expected the original Midjourney task_id"));
        }
    }
    rename(input, "image", "images");
    if let Some(images) = input.get_mut("images") {
        let items = as_array(images.take());
        *images = Value::Array(
            items
                .as_array()
                .unwrap()
                .iter()
                .map(|item| {
                    image_source(item)
                        .map(|url| json!(url))
                        .ok_or_else(|| invalid("Invalid image reference"))
                })
                .collect::<Result<_, _>>()?,
        );
    }
    integer(input, "n")?;
    if model.starts_with("flux-3.1-image") {
        if let Some(size) = input.remove("size")
            && size != "auto"
        {
            let (w, h) = size
                .as_str()
                .and_then(|s| s.split_once('x'))
                .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                .filter(|(w, h)| *w > 0 && *h > 0)
                .ok_or_else(|| invalid("Invalid image size"))?;
            input.entry("width").or_insert(json!(w));
            input.entry("height").or_insert(json!(h));
        }
        if let Some(quality) = input.remove("quality") {
            input
                .entry("mode")
                .or_insert(json!(if quality == "low" { "fast" } else { "quality" }));
        }
    }
    if matches!(
        model,
        "kling-4.0/image-generation" | "kling-4.0/long-image-generation"
    ) {
        if let Some(size) = input.remove("size")
            && size != "auto"
        {
            return Err(invalid(
                "Use Kling resolution or native input for image size",
            ));
        }
        move_settings(
            input,
            &[
                "aspect_ratio",
                "n",
                "resolution",
                "result_type",
                "series_amount",
                "length",
                "skill",
            ],
        )?;
        if !input.contains_key("contents") {
            pack_contents(input, true)?;
        }
    }
    Ok(())
}

fn request_body(
    route: &Route,
    video: bool,
    body: &Value,
    multipart: bool,
) -> Result<(Value, bool), Response> {
    let mut input = body
        .as_object()
        .cloned()
        .ok_or_else(|| invalid("Expected a JSON object"))?;
    let model = route.display_model();
    input.remove("model");
    let b64 = match input.remove("response_format") {
        Some(value) if !video => match value.as_str() {
            Some("b64_json") => true,
            Some("url") => false,
            _ => return Err(invalid("response_format must be url or b64_json")),
        },
        _ => false,
    };
    if let Some(native) = input.remove("input") {
        let native = if multipart {
            native
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(native)
        } else {
            native
        };
        input = match native {
            Value::Object(object) => object,
            _ => return Err(invalid("input must be an object")),
        };
    } else if video {
        video_input(&mut input, model)?;
    } else {
        image_input(&mut input, model)?;
    }
    Ok((json!({"model":model,"input":input}), b64))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Queued,
    Running,
    Completed,
    Failed,
}

impl State {
    fn parse(task: &Value) -> Result<Self, Response> {
        match task["status"].as_str() {
            Some("queued" | "submitted" | "pending") => Ok(Self::Queued),
            Some("in_progress" | "processing" | "running") => Ok(Self::Running),
            Some("completed" | "succeeded") => Ok(Self::Completed),
            Some("failed" | "canceled" | "cancelled") => Ok(Self::Failed),
            _ => Err(bad_task()),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

fn video_result(route: &Route, id: &str, task: &Value, state: State, request: &Value) -> Value {
    let mut result = json!({"id":id,"object":"video","model":route.name,"status":state.as_str()});
    for field in ["progress", "created_at", "completed_at", "expires_at"] {
        if task[field].is_number() {
            result[field] = task[field].clone();
        }
    }
    let seconds = [
        &task["seconds"],
        &task["duration"],
        &task["usage"]["seconds"],
        &request["input"]["duration"],
        &request["input"]["settings"]["duration"],
    ];
    if let Some(seconds) = seconds.into_iter().find_map(|s| {
        if s.is_number() {
            Some(s.to_string())
        } else {
            s.as_str()
                .filter(|v| v.parse::<f64>().is_ok_and(f64::is_finite))
                .map(str::to_owned)
        }
    }) {
        result["seconds"] = json!(seconds);
    }
    if state == State::Completed && route.display_model().starts_with("kling-4.5-preview/") {
        let drafts: Vec<_> = task["outputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item.get("type").is_none_or(|kind| kind == "video"))
            .filter_map(|item| item["id"].as_str().filter(|id| crate::media::valid_id(id)))
            .map(|id| json!({"id":id}))
            .collect();
        if !drafts.is_empty() {
            result["outputs"] = Value::Array(drafts);
        }
    }
    if state == State::Failed {
        // Provider diagnostics may echo credentials or the submitted prompt.
        result["error"] = json!({"message":"ePhone video generation failed"});
    }
    result
}

async fn task_json(request: reqwest::RequestBuilder) -> Result<Value, Response> {
    let mut response = request
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|err| {
            error(
                if err.is_timeout() {
                    StatusCode::GATEWAY_TIMEOUT
                } else {
                    StatusCode::BAD_GATEWAY
                },
                "ePhone task request failed",
            )
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(error(
            if status.is_client_error() {
                status
            } else {
                StatusCode::BAD_GATEWAY
            },
            "ePhone task request rejected",
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| bad_task())? {
        if bytes.len() + chunk.len() > MAX_TASK_JSON {
            return Err(bad_task());
        }
        bytes.extend_from_slice(&chunk);
    }
    let mut task: Value = serde_json::from_slice(&bytes).map_err(|_| bad_task())?;
    if task["success"] == false {
        return Err(bad_task());
    }
    if task["id"].is_null() && task["data"].is_object() {
        task = task["data"].take();
    }
    if !task["id"].as_str().is_some_and(crate::media::valid_id) {
        return Err(bad_task());
    }
    Ok(task)
}

async fn get_task(app: &Shared, route: &Route, key: &str, id: &str) -> Result<Value, Response> {
    let url = task_url(route, id).ok_or_else(bad_task)?;
    let task = task_json(app.client.get(url).bearer_auth(key)).await?;
    if task["id"].as_str() != Some(id) {
        return Err(bad_task());
    }
    Ok(task)
}

fn public_media_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && match url.host_str() {
            Some(host) => host.parse::<IpAddr>().map_or_else(
                |_| host.contains('.') && !host.trim_end_matches('.').ends_with(".localhost"),
                crate::search::pages::is_public_ip,
            ),
            None => false,
        }
}

fn outputs(task: &Value, video: bool) -> impl Iterator<Item = Result<Url, Response>> + '_ {
    task["outputs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |output| {
            output["type"]
                .as_str()
                .is_none_or(|kind| kind == if video { "video" } else { "image" })
        })
        .map(|output| {
            output
                .as_str()
                .or_else(|| output["url"].as_str())
                .and_then(|url| Url::parse(url).ok())
                .filter(public_media_url)
                .ok_or_else(|| {
                    error(
                        StatusCode::BAD_GATEWAY,
                        "Unsafe or invalid ePhone media URL",
                    )
                })
        })
}

async fn fetch_media(
    mut url: Url,
    range: Option<&axum::http::HeaderValue>,
    video: bool,
) -> Result<reqwest::Response, Response> {
    let unavailable = || error(StatusCode::BAD_GATEWAY, "ePhone media download failed");
    for _ in 0..=5 {
        if !public_media_url(&url) {
            return Err(unavailable());
        }
        let host = url
            .host_str()
            .ok_or_else(unavailable)?
            .trim_matches(['[', ']']);
        let addresses: Vec<_> =
            tokio::time::timeout(REQUEST_TIMEOUT, tokio::net::lookup_host((host, 443)))
                .await
                .map_err(|_| unavailable())?
                .map_err(|_| unavailable())?
                .collect();
        if addresses.is_empty()
            || !addresses
                .iter()
                .all(|a| crate::search::pages::is_public_ip(a.ip()))
        {
            return Err(unavailable());
        }
        // Do not send gateway or provider credentials. Pin vetted DNS for each hop.
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host, &addresses)
            .connect_timeout(REQUEST_TIMEOUT)
            .timeout(TASK_TIMEOUT)
            .build()
            .map_err(|_| unavailable())?;
        let mut request = client.get(url.clone());
        if let Some(range) = range {
            request = request.header(header::RANGE, range);
        }
        let upstream = request.send().await.map_err(|_| unavailable())?;
        if upstream.status().is_redirection() {
            url = upstream
                .headers()
                .get(header::LOCATION)
                .and_then(|h| h.to_str().ok())
                .and_then(|location| url.join(location).ok())
                .ok_or_else(unavailable)?;
            continue;
        }
        if upstream.status() == StatusCode::RANGE_NOT_SATISFIABLE && range.is_some() {
            return Err(StatusCode::RANGE_NOT_SATISFIABLE.into_response());
        }
        if !matches!(
            upstream.status(),
            StatusCode::OK | StatusCode::PARTIAL_CONTENT
        ) || upstream.content_length() == Some(0)
        {
            return Err(unavailable());
        }
        let mime = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .and_then(|mime| mime.split(';').next())
            .unwrap_or("application/octet-stream")
            .trim()
            .to_ascii_lowercase();
        let allowed = if video {
            mime.starts_with("video/")
        } else {
            matches!(
                mime.as_str(),
                "image/png"
                    | "image/jpeg"
                    | "image/webp"
                    | "image/gif"
                    | "image/avif"
                    | "image/bmp"
                    | "image/tiff"
            )
        };
        if !allowed && mime != "application/octet-stream" {
            return Err(unavailable());
        }
        return Ok(upstream);
    }
    Err(unavailable())
}

async fn image_result(
    app: &Shared,
    route: &Route,
    key: &str,
    id: &str,
    mut task: Value,
    b64: bool,
) -> Result<Value, Response> {
    loop {
        match State::parse(&task)? {
            State::Completed => break,
            State::Failed => {
                return Err(error(
                    StatusCode::BAD_GATEWAY,
                    "ePhone image generation failed",
                ));
            }
            _ => {}
        }
        tokio::time::sleep(POLL_INTERVAL).await;
        task = match get_task(app, route, key, id).await {
            Ok(task) => task,
            Err(err) if err.status() == StatusCode::TOO_MANY_REQUESTS => continue,
            Err(err) => return Err(err),
        };
    }
    let mut data = Vec::new();
    let mut remaining = MAX_IMAGE_BYTES;
    for url in outputs(&task, false) {
        let url = url?;
        if b64 {
            let mut response = fetch_media(url, None, false).await?;
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| bad_task())? {
                remaining = remaining.checked_sub(chunk.len()).ok_or_else(|| {
                    error(StatusCode::BAD_GATEWAY, "ePhone image result is too large")
                })?;
                bytes.extend_from_slice(&chunk);
            }
            if bytes.is_empty() {
                return Err(bad_task());
            }
            data.push(json!({"b64_json":base64::engine::general_purpose::STANDARD.encode(bytes)}));
        } else {
            data.push(json!({"url":url.as_str()}));
        }
    }
    if data.is_empty() {
        return Err(bad_task());
    }
    let timestamp = task["created_at"]
        .as_i64()
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    Ok(json!({"created":timestamp,"task_id":id,"data":data}))
}

pub(super) async fn create(
    app: &Shared,
    route: &Route,
    operation: &str,
    body: &Value,
    upload: Option<&Upload>,
) -> Response {
    let Some(url) = task_url(route, "submit") else {
        return bad_task();
    };
    let Some((key, _)) = upstream_key(app, route)
        .await
        .filter(|(key, _)| !key.is_empty())
    else {
        return error(
            StatusCode::UNAUTHORIZED,
            "Provider credential is unavailable",
        );
    };
    let video = operation == "videos";
    let uploaded = upload.map(Upload::task_body);
    let (request, b64) = match request_body(
        route,
        video,
        uploaded.as_ref().unwrap_or(body),
        upload.is_some(),
    ) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let task = match task_json(app.client.post(url).bearer_auth(&key).json(&request)).await {
        Ok(task) => task,
        Err(response) => return response,
    };
    let id = task["id"].as_str().unwrap();
    let result = if video {
        State::parse(&task).and_then(|state| {
            let mut result = video_result(route, id, &task, state, &request);
            app.videos
                .register_exact(route, &mut result)
                .map_err(|_| bad_task())?;
            Ok(result)
        })
    } else {
        tokio::time::timeout(
            TASK_TIMEOUT,
            image_result(app, route, &key, id, task.clone(), b64),
        )
        .await
        .unwrap_or_else(|_| {
            Err(error(
                StatusCode::GATEWAY_TIMEOUT,
                "ePhone image task timed out",
            ))
        })
    };
    result
        .map(|value| Json(value).into_response())
        .unwrap_or_else(|response| response)
}

pub(super) async fn task(
    app: &Shared,
    route: &Route,
    id: &str,
    content: bool,
    headers: &HeaderMap,
) -> Response {
    let Some((key, _)) = upstream_key(app, route)
        .await
        .filter(|(key, _)| !key.is_empty())
    else {
        return error(
            StatusCode::UNAUTHORIZED,
            "Provider credential is unavailable",
        );
    };
    let task = match get_task(app, route, &key, id).await {
        Ok(task) => task,
        Err(response) => return response,
    };
    let state = match State::parse(&task) {
        Ok(state) => state,
        Err(response) => return response,
    };
    if !content {
        return Json(video_result(route, id, &task, state, &Value::Null)).into_response();
    }
    if state != State::Completed {
        return invalid(if state == State::Failed {
            "ePhone video generation failed"
        } else {
            "Video is not ready"
        });
    }
    let url = match outputs(&task, true)
        .next()
        .unwrap_or_else(|| Err(bad_task()))
    {
        Ok(url) => url,
        Err(response) => return response,
    };
    let upstream = match fetch_media(url, headers.get(header::RANGE), true).await {
        Ok(upstream) => upstream,
        Err(response) => return response,
    };
    let mut response = Response::builder()
        .status(upstream.status())
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=video.mp4",
        )
        .header("x-content-type-options", "nosniff");
    for field in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(value) = upstream.headers().get(&field) {
            response = response.header(field, value);
        }
    }
    response
        .body(Body::from_stream(upstream.bytes_stream()))
        .unwrap_or_else(|_| bad_task())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_video_options_map_to_kling_settings_and_happywan_fields() {
        let mut kling = json!({"prompt":"scene", "seconds":"10", "aspect_ratio":"9:16", "resolution":"1080p", "prompt_mode":"director"}).as_object().unwrap().clone();
        video_input(&mut kling, "kling-4.5-preview/text-to-video").unwrap();
        assert_eq!(
            kling["settings"],
            json!({"duration":10,"aspect_ratio":"9:16","resolution":"1080p","prompt_mode":"director"})
        );
        assert_eq!(kling["prompt"], "scene");

        let mut wan = json!({"prompt":"scene", "seconds":8, "aspect_ratio":"16:9", "generate_audio":true, "resolution":"720p", "reference_images":["https://images.example/a.jpg"]}).as_object().unwrap().clone();
        video_input(&mut wan, "happywan").unwrap();
        assert_eq!(wan["duration"], 8);
        assert_eq!(wan["ratio"], "16:9");
        assert_eq!(wan["audio"], true);
        assert_eq!(wan["resolution"], "720P");
        assert_eq!(wan["reference_images"][0], "https://images.example/a.jpg");
    }

    #[test]
    fn native_input_is_preserved_and_exact_task_state_is_normalized() {
        let route = test_route("Video", ModelMode::Video, "kling-4.5-preview/text-to-video");
        let (native, _) = request_body(&route, true, &json!({"model":"Video", "input":{"prompt":"scene", "settings":{"duration":7,"seed":42},"options":{"callback_url":"https://callback.example/hook"}}}), false).unwrap();
        assert_eq!(native["input"]["settings"]["seed"], 42);
        assert_eq!(
            native["input"]["options"]["callback_url"],
            "https://callback.example/hook"
        );
        assert_eq!(
            State::parse(&json!({"id":"task exact", "status":"succeeded"})).unwrap(),
            State::Completed
        );
        assert_eq!(
            State::parse(&json!({"id":"task exact", "status":"RUNNING"}))
                .unwrap_err()
                .status(),
            StatusCode::BAD_GATEWAY
        );
        assert!(!public_media_url(
            &Url::parse("https://127.0.0.1/media.mp4").unwrap()
        ));
        assert!(!public_media_url(
            &Url::parse("http://media.example/media.mp4").unwrap()
        ));
    }

    fn test_route(name: &str, mode: ModelMode, model: &str) -> Route {
        Route {
            id: "ephone-test-route".into(),
            name: name.into(),
            stored_model: format!("openai/{model}"),
            custom_provider: String::new(),
            upstream: model.into(),
            gate_model: model.into(),
            base: "https://api.ephone.test/v1".into(),
            managed_provider: None,
            key: "fixture-key".into(),
            order: 1.0,
            retry_order: None,
            context: None,
            info: json!({"media_task_protocol":"ephone"}),
            model_mode: Some(mode),
            wire: crate::wire::Wire::Chat,
            fixed: false,
            media: std::sync::atomic::AtomicU8::new(
                mode.media_kind().0 as u8 | ((mode.media_kind().1 as u8) << 1),
            ),
            audio: false,
            slots: std::sync::Arc::new(crate::concurrency::Slots::new(None)),
            state: std::sync::Mutex::new(crate::config::Health::default()),
            search_rejected_at: std::sync::Arc::new(std::sync::Mutex::new(None)),
            native_gemini: false,
        }
    }
}
