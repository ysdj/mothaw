use super::upstream_key;
use crate::{Shared, config::Route};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::Engine;
use reqwest::multipart::{Form, Part};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

pub(crate) fn tasks_url(base: &str) -> Option<String> {
    let url = reqwest::Url::parse(base).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    let mut path = url.path().trim_end_matches('/').to_owned();
    if path.ends_with("/api/v1/tasks") {
        return Some(format!("{origin}{path}"));
    }
    if path.ends_with("/v1") {
        path.truncate(path.len() - 3);
    }
    if path.ends_with("/susu") {
        path.truncate(path.len() - 5);
        path.push_str("/mnmx");
    }
    if path.ends_with("/mnmx") {
        path.push_str("/api/v1/tasks");
        return Some(format!("{origin}{path}"));
    }
    None
}

fn invalid(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": {
            "message": message.into(),
            "type": "invalid_request_error"
        }})),
    )
        .into_response()
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

fn merged_args(body: &Value) -> Map<String, Value> {
    let mut args = Map::new();
    for key in ["extra_body", "parameters"] {
        if let Some(values) = body[key].as_object() {
            args.extend(values.clone());
        }
    }
    if let Some(values) = body.as_object() {
        args.extend(values.clone());
    }
    args
}

fn ratio(width: u64, height: u64) -> String {
    match (width, height) {
        (1344, 768) => "16:9".into(),
        (768, 1344) => "9:16".into(),
        (854, 480) => "16:9".into(),
        (480, 854) => "9:16".into(),
        _ => {
            fn gcd(mut a: u64, mut b: u64) -> u64 {
                while b != 0 {
                    (a, b) = (b, a % b);
                }
                a
            }
            let divisor = gcd(width, height).max(1);
            format!("{}:{}", width / divisor, height / divisor)
        }
    }
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

fn fields(
    route: &Route,
    operation: &str,
    body: &Value,
) -> Result<(BTreeMap<String, String>, Map<String, Value>), Response> {
    let name = route.upstream.trim_start_matches("openai/").to_owned();
    let prompt = body["prompt"]
        .as_str()
        .ok_or_else(|| invalid("prompt must be a string"))?;
    let image = operation.starts_with("images/");
    let args = merged_args(body);
    let mut result = BTreeMap::from([
        ("task_name".to_owned(), name.clone()),
        ("prompt".to_owned(), prompt.to_owned()),
    ]);
    let mut ratio_value = args
        .get("aspect_ratio")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut resolution = args
        .get("resolution")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(size) = args.get("size").and_then(Value::as_str)
        && size != "auto"
    {
        let (width, height) = size
            .split_once('x')
            .and_then(|(width, height)| {
                if width.len() > 5
                    || height.len() > 5
                    || !width.bytes().all(|byte| byte.is_ascii_digit())
                    || !height.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return None;
                }
                Some((width.parse::<u64>().ok()?, height.parse::<u64>().ok()?))
            })
            .filter(|(width, height)| *width > 0 && *height > 0)
            .ok_or_else(|| invalid("Expected size WIDTHxHEIGHT"))?;
        if image && name != "gpt_image" {
            result.insert("width".into(), width.to_string());
            result.insert("height".into(), height.to_string());
        } else {
            if ratio_value.is_none() {
                ratio_value = Some(ratio(width, height));
            }
            if !image && resolution.is_none() {
                resolution = Some(
                    if width.min(height) <= 480 {
                        "480p"
                    } else if width.min(height) <= 768 {
                        "768p"
                    } else {
                        "1080p"
                    }
                    .into(),
                );
            }
        }
    }
    if image {
        if let Some(count) = args.get("n")
            && count != &json!(1)
            && count != &json!("1")
        {
            return Err(invalid("One image per task"));
        }
        for key in ["width", "height"] {
            if let Some(value) = args.get(key).and_then(scalar) {
                result.insert(key.to_owned(), value);
            }
        }
        if let Some(value) = ratio_value {
            result.insert("aspect_ratio".into(), value);
        }
    } else {
        if let Some(value) = args
            .get("seconds")
            .or_else(|| args.get("duration"))
            .and_then(scalar)
        {
            result.insert("duration".into(), value);
        }
        if let Some(value) = resolution {
            let lowered = value.to_ascii_lowercase();
            let code = match lowered.as_str() {
                "480p" => "0.4",
                "768p" => "1",
                "1080p" => "2",
                code if matches!(code, "0.4" | "1" | "2") => code,
                _ => {
                    return Err(invalid(
                        "Unsupported video resolution; use 480p, 768p or 1080p",
                    ));
                }
            };
            result.insert("resolution".into(), code.to_owned());
        }
        if name == "minimax_h3_video_ref" {
            result.insert(
                "video_orientation".into(),
                args.get("video_orientation")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| {
                        if ratio_value.as_deref() == Some("9:16") {
                            "portrait"
                        } else {
                            "landscape"
                        }
                    })
                    .to_owned(),
            );
        } else if let Some(value) = ratio_value {
            let label = match value.as_str() {
                "21:9" => Some("Ultrawide"),
                "16:9" => Some("Widescreen"),
                "4:3" => Some("Standard"),
                "1:1" => Some("Square"),
                "3:4" => Some("Portrait Standard"),
                "9:16" => Some("Portrait Widescreen"),
                _ => None,
            };
            result.insert(
                "aspect_ratio".into(),
                label.map_or_else(|| value.clone(), |label| format!("{value} ({label})")),
            );
        }
    }
    Ok((result, args))
}

fn upload(value: &Value, field: &str) -> Result<(String, String, Vec<u8>), Response> {
    let value = value
        .as_str()
        .or_else(|| {
            value
                .get("image_url")
                .and_then(|value| value.as_str().or_else(|| value.get("url")?.as_str()))
        })
        .or_else(|| value.get("url").and_then(Value::as_str))
        .ok_or_else(|| invalid(format!("{field} requires an upload or base64 data URL")))?;
    let (header, raw) = value
        .split_once(',')
        .ok_or_else(|| invalid(format!("{field} requires an upload or base64 data URL")))?;
    let mime = header
        .strip_prefix("data:")
        .and_then(|header| header.strip_suffix(";base64"))
        .ok_or_else(|| invalid(format!("{field} requires an upload or base64 data URL")))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|_| invalid(format!("Invalid base64 in {field}")))?;
    let extension = match mime {
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "video/mp4" => ".mp4",
        "audio/mpeg" => ".mp3",
        "audio/wav" => ".wav",
        _ => ".bin",
    };
    Ok((format!("{field}{extension}"), mime.to_owned(), bytes))
}

fn add_upload(
    mut form: Form,
    uploads: &mut BTreeSet<String>,
    field: &str,
    value: &Value,
) -> Result<Form, Response> {
    if !uploads.insert(field.to_owned()) {
        return Err(invalid(format!("Duplicate {field}")));
    }
    let (filename, mime, bytes) = upload(value, field)?;
    let part = Part::bytes(bytes)
        .file_name(filename)
        .mime_str(&mime)
        .map_err(|_| invalid(format!("Invalid MIME type for {field}")))?;
    form = form.part(field.to_owned(), part);
    Ok(form)
}

fn form(route: &Route, operation: &str, body: &Value) -> Result<Form, Response> {
    let (fields, args) = fields(route, operation, body)?;
    let name = route.upstream.trim_start_matches("openai/");
    let mut form = Form::new();
    for (key, value) in fields {
        form = form.text(key, value);
    }
    let mut uploads = BTreeSet::new();
    for (key, value) in &args {
        let is_file = matches!(
            key.as_str(),
            "first_frame"
                | "last_frame"
                | "ref_0"
                | "ref_1"
                | "ref_2"
                | "ref_3"
                | "ref_4"
                | "ref_5"
                | "ref_audio_0"
                | "ref_audio_1"
                | "ref_audio_2"
                | "ref_video_0"
                | "ref_video_1"
                | "ref_video_2"
        );
        if is_file && !value.is_null() {
            form = add_upload(form, &mut uploads, key, value)?;
        }
    }
    if let Some(value) = args.get("image").filter(|value| !value.is_null()) {
        for item in value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(value))
        {
            form = add_upload(form, &mut uploads, "file", item)?;
        }
    }
    if let Some(value) = args.get("input_reference").filter(|value| !value.is_null()) {
        let field = match name {
            "minimax_h3_multi_ref" => "ref_0",
            "minimax_h3_video_ref" => "ref_video_0",
            _ => "first_frame",
        };
        form = add_upload(form, &mut uploads, field, value)?;
    }
    if let Some(items) = args.get("frame_images").and_then(Value::as_array) {
        if items.len() > 2 {
            return Err(invalid("At most two frames"));
        }
        for (index, value) in items.iter().enumerate() {
            form = add_upload(
                form,
                &mut uploads,
                if index == 0 {
                    "first_frame"
                } else {
                    "last_frame"
                },
                value,
            )?;
        }
    }
    for (group, prefix, limit) in [
        ("input_references", "ref_", 6),
        ("ref_audio", "ref_audio_", 3),
        ("ref_video", "ref_video_", 3),
    ] {
        if let Some(items) = args.get(group).and_then(Value::as_array) {
            if items.len() > limit {
                return Err(invalid(format!("At most {limit} {group}")));
            }
            for (index, value) in items.iter().enumerate() {
                form = add_upload(form, &mut uploads, &format!("{prefix}{index}"), value)?;
            }
        }
    }
    if let Some(required) = match name {
        "threeview" => Some("file"),
        "minimax_h3_multi_ref" => Some("ref_0"),
        "minimax_h3_video_ref" => Some("ref_video_0"),
        _ => None,
    } && !uploads.contains(required)
    {
        return Err(invalid(format!("{name} requires {required}")));
    }
    if uploads.contains("last_frame") && !uploads.contains("first_frame") {
        return Err(invalid("last_frame requires first_frame"));
    }
    Ok(form)
}

fn status(status: &str) -> Option<&'static str> {
    match status {
        "queued" => Some("queued"),
        "processing" => Some("in_progress"),
        "completed" => Some("completed"),
        "failed" => Some("failed"),
        _ => None,
    }
}

fn video(
    route: &Route,
    task_id: &str,
    data: &Value,
    seconds: Option<&str>,
) -> Result<Value, Response> {
    let task_status = data["status"]
        .as_str()
        .and_then(status)
        .ok_or_else(|| invalid("Invalid task response"))?;
    let mut result = json!({
        "id": task_id,
        "object": "video",
        "model": route.upstream,
        "status": task_status
    });
    if !data["progress"].is_null() {
        result["progress"] = data["progress"].clone();
    }
    if let Some(seconds) = seconds {
        result["seconds"] = json!(seconds);
    }
    if let Some(error) = data["error"].as_str().filter(|error| !error.is_empty()) {
        result["error"] = json!({"message": error});
    }
    Ok(result)
}

async fn remote_error(response: reqwest::Response, key: &str) -> Response {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let body = body.replace(key, "***");
    (
        status,
        Json(json!({"error": {"message": body.chars().take(500).collect::<String>(), "type": "api_error"}})),
    )
        .into_response()
}

async fn read(app: &Shared, tasks: &str, key: &str, path: &str) -> Result<Value, Response> {
    for attempt in 0..3 {
        let response = app
            .client
            .get(format!("{tasks}{path}"))
            .header("X-Card-Key", key)
            .timeout(Duration::from_secs(600))
            .send()
            .await
            .map_err(|_| {
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error":{"message":"Task API request failed","type":"api_error"}})),
                )
                    .into_response()
            })?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS && attempt < 2 {
            tokio::time::sleep(Duration::from_secs(3 + attempt)).await;
            continue;
        }
        if !response.status().is_success() {
            return Err(remote_error(response, key).await);
        }
        let envelope = response
            .json::<Value>()
            .await
            .map_err(|_| invalid("Invalid task response"))?;
        if envelope["success"] != true || !envelope["data"].is_object() {
            return Err(invalid("Invalid task response"));
        }
        return Ok(envelope["data"].clone());
    }
    Err(invalid("Invalid task response"))
}

fn task_id(data: &Value) -> Result<String, Response> {
    let id = data["task_id"]
        .as_str()
        .filter(|id| valid_id(id))
        .ok_or_else(|| invalid("Invalid task id"))?;
    Ok(id.to_owned())
}

async fn result_url(
    app: &Shared,
    tasks: &str,
    key: &str,
    id: &str,
) -> Result<reqwest::Url, Response> {
    let info = read(app, tasks, key, &format!("/{id}/file-url")).await?;
    let url = info["url"]
        .as_str()
        .and_then(|url| reqwest::Url::parse(url).ok())
        .filter(|url| {
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        })
        .ok_or_else(|| invalid("Invalid task result URL"))?;
    Ok(url)
}

async fn download(app: &Shared, mut url: reqwest::Url) -> Result<(String, Vec<u8>), Response> {
    url.query_pairs_mut().append_pair("download", "1");
    let response = app
        .client
        .get(url)
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .map_err(|_| {
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error":{"message":"Task media download failed","type":"api_error"}})),
            )
                .into_response()
        })?;
    if !response.status().is_success() {
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":{"message":format!("Task media download failed ({})", response.status()),"type":"api_error"}})),
        )
            .into_response());
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let bytes = response.bytes().await.map_err(|_| {
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":{"message":"Task media download failed","type":"api_error"}})),
        )
            .into_response()
    })?;
    if bytes.is_empty() {
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":{"message":"Task media download was empty","type":"api_error"}})),
        )
            .into_response());
    }
    Ok((content_type, bytes.to_vec()))
}

pub(super) async fn create(
    app: &Shared,
    route: &Route,
    operation: &str,
    body: &Value,
    upload: Option<&crate::media::Upload>,
) -> Response {
    let Some(tasks) = tasks_url(&route.base) else {
        return invalid("Missing task API base");
    };
    let Some((key, _)) = upstream_key(app, route).await else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":{"message":"Provider account is signed out or expired","type":"authentication_error"}})),
        )
            .into_response();
    };
    let uploaded = upload.map(crate::media::Upload::task_body);
    let body = uploaded.as_ref().unwrap_or(body);
    let form = match form(route, operation, body) {
        Ok(form) => form,
        Err(response) => return response,
    };
    let response = match app
        .client
        .post(&tasks)
        .header("X-Card-Key", &key)
        .multipart(form)
        .timeout(Duration::from_secs(600))
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error":{"message":"Task API request failed","type":"api_error"}})),
            )
                .into_response();
        }
    };
    if !response.status().is_success() {
        return remote_error(response, &key).await;
    }
    let envelope = match response.json::<Value>().await {
        Ok(envelope) if envelope["success"] == true && envelope["data"].is_object() => envelope,
        _ => return invalid("Invalid task response"),
    };
    let data = &envelope["data"];
    let id = match task_id(data) {
        Ok(id) => id,
        Err(response) => return response,
    };
    if operation.starts_with("images/") {
        let started = Instant::now();
        let mut task = data.clone();
        while task["status"]
            .as_str()
            .is_some_and(|status| matches!(status, "queued" | "processing"))
        {
            if started.elapsed() >= Duration::from_secs(600) {
                return invalid("Image generation failed");
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            task = match read(app, &tasks, &key, &format!("/{id}")).await {
                Ok(task) => task,
                Err(response) => return response,
            };
        }
        if task["status"] != "completed" {
            return invalid(
                task["error"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .unwrap_or("Image generation failed"),
            );
        }
        let url = match result_url(app, &tasks, &key, &id).await {
            Ok(url) => url,
            Err(response) => return response,
        };
        let item = if body["response_format"] == "url" {
            json!({"url": url.to_string()})
        } else {
            match download(app, url).await {
                Ok((_, bytes)) => json!({
                    "b64_json": base64::engine::general_purpose::STANDARD.encode(bytes)
                }),
                Err(response) => return response,
            }
        };
        return Json(json!({
            "created": chrono::Utc::now().timestamp(),
            "data": [item]
        }))
        .into_response();
    }
    let seconds = data.get("seconds").and_then(scalar).or_else(|| {
        body.get("seconds")
            .or_else(|| body.get("duration"))
            .and_then(scalar)
    });
    let mut result = match video(route, &id, data, seconds.as_deref()) {
        Ok(result) => result,
        Err(response) => return response,
    };
    if app.videos.register(route, &mut result).is_err() {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    Json(result).into_response()
}

pub(super) async fn task(app: &Shared, route: &Route, upstream: &str, content: bool) -> Response {
    let Some(tasks) = tasks_url(&route.base) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some((key, _)) = upstream_key(app, route).await else {
        return (
            StatusCode::UNAUTHORIZED,
            "Provider account is signed out or expired",
        )
            .into_response();
    };
    if content {
        let url = match result_url(app, &tasks, &key, upstream).await {
            Ok(url) => url,
            Err(response) => return response,
        };
        return match download(app, url).await {
            Ok((content_type, bytes)) => {
                ([(axum::http::header::CONTENT_TYPE, content_type)], bytes).into_response()
            }
            Err(response) => response,
        };
    }
    let data = match read(app, &tasks, &key, &format!("/{upstream}")).await {
        Ok(data) => data,
        Err(response) => return response,
    };
    match video(route, upstream, &data, None) {
        Ok(result) => Json(result).into_response(),
        Err(response) => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_explicit_task_roots() {
        assert_eq!(
            tasks_url("https://www.example.test/mnmx/v1"),
            Some("https://www.example.test/mnmx/api/v1/tasks".into())
        );
        assert_eq!(
            tasks_url("https://www.example.test/susu/"),
            Some("https://www.example.test/mnmx/api/v1/tasks".into())
        );
        assert_eq!(
            tasks_url("https://www.example.test/api/v1/tasks"),
            Some("https://www.example.test/api/v1/tasks".into())
        );
        assert_eq!(tasks_url("https://www.example.test/v1"), None);
    }
}
