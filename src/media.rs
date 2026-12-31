use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
#[derive(Clone)]
struct Field {
    name: String,
    filename: Option<String>,
    mime: Option<String>,
    data: Bytes,
}
#[derive(Clone)]
pub struct Upload {
    fields: Vec<Field>,
}
impl Upload {
    pub async fn parse(content_type: &str, body: Bytes) -> Result<(Self, Value)> {
        Self::parse_inner(content_type, body, true).await
    }

    pub async fn parse_optional_model(content_type: &str, body: Bytes) -> Result<(Self, Value)> {
        Self::parse_inner(content_type, body, false).await
    }

    async fn parse_inner(
        content_type: &str,
        body: Bytes,
        require_model: bool,
    ) -> Result<(Self, Value)> {
        let boundary = multer::parse_boundary(content_type)?;
        let mut parts = multer::Multipart::new(
            futures_util::stream::once(async move { Ok::<_, std::io::Error>(body) }),
            boundary,
        );
        let mut fields = Vec::new();
        let mut model = None;
        while let Some(field) = parts.next_field().await? {
            let name = field.name().context("missing field name")?.to_owned();
            let filename = field.file_name().map(str::to_owned);
            let mime = field.content_type().map(ToString::to_string);
            ensure!(
                !name.contains(['\r', '\n'])
                    && filename
                        .as_deref()
                        .is_none_or(|s| !s.contains(['\r', '\n'])),
                "invalid part header"
            );
            let data = field.bytes().await?;
            if name == "model" {
                ensure!(model.is_none() && filename.is_none(), "duplicate model");
                model = Some(std::str::from_utf8(&data)?.to_owned());
            }
            fields.push(Field {
                name,
                filename,
                mime,
                data,
            });
        }
        let parsed_model = if require_model {
            json!({"model":model.context("missing model")?})
        } else {
            model.map_or_else(|| json!({}), |model| json!({"model":model}))
        };
        Ok((Self { fields }, parsed_model))
    }
    pub fn has_file(&self) -> bool {
        self.fields.iter().any(|field| field.name == "file")
    }
    pub fn form(&self, model: &str) -> Result<Form> {
        let mut form = Form::new();
        for f in &self.fields {
            let mut p = if f.name == "model" {
                Part::text(model.to_owned())
            } else {
                Part::stream_with_length(f.data.clone(), f.data.len() as u64)
            };
            if let Some(name) = &f.filename {
                p = p.file_name(name.clone());
            }
            if let Some(mime) = &f.mime {
                p = p.mime_str(mime)?;
            }
            form = form.part(f.name.clone(), p);
        }
        Ok(form)
    }
    pub(crate) fn task_body(&self) -> Value {
        use base64::Engine;
        let mut body = serde_json::Map::new();
        for field in &self.fields {
            if field.name == "model" {
                continue;
            }
            let name = if field.name == "image[]" {
                "image"
            } else {
                field.name.as_str()
            };
            let file = field.filename.is_some()
                || matches!(
                    name,
                    "image"
                        | "input_reference"
                        | "first_frame"
                        | "last_frame"
                        | "file"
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
            let value = if file {
                let mime = field.mime.as_deref().unwrap_or_else(|| {
                    if field.data.starts_with(b"\xff\xd8\xff") {
                        "image/jpeg"
                    } else if field.data.starts_with(b"\x89PNG") {
                        "image/png"
                    } else if field.data.starts_with(b"GIF8") {
                        "image/gif"
                    } else if field.data.starts_with(b"RIFF")
                        && field.data.get(8..12) == Some(b"WEBP")
                    {
                        "image/webp"
                    } else {
                        "application/octet-stream"
                    }
                });
                Value::String(format!(
                    "data:{mime};base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(&field.data)
                ))
            } else {
                Value::String(String::from_utf8_lossy(&field.data).into_owned())
            };
            match body.get_mut(name) {
                None => {
                    body.insert(name.to_owned(), value);
                }
                Some(existing) if existing.is_array() => {
                    existing.as_array_mut().unwrap().push(value);
                }
                Some(existing) => {
                    let previous = existing.take();
                    *existing = json!([previous, value]);
                }
            }
        }
        Value::Object(body)
    }

    pub(crate) fn has_field(&self, name: &str) -> bool {
        self.fields.iter().any(|field| field.name == name)
    }

    /// The text fields of a multipart upload as JSON, for routing/validation.
    ///
    /// Binary parts are intentionally omitted: this preview is not the body
    /// sent upstream, only the metadata the gateway needs before dispatch.
    pub(crate) fn preview_body(&self) -> Value {
        let mut body = serde_json::Map::new();
        for field in &self.fields {
            if binary_field(field) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&field.data) else {
                continue;
            };
            body.insert(field.name.clone(), Value::String(text.to_owned()));
        }
        Value::Object(body)
    }

    /// A JSON representation of the upload, or `None` when it contains
    /// binary media that cannot be represented as reference JSON.
    pub(crate) fn json_fields(&self) -> Option<Value> {
        let mut body = serde_json::Map::new();
        for field in &self.fields {
            if binary_field(field) {
                return None;
            }
            let text = std::str::from_utf8(&field.data).ok()?;
            body.insert(field.name.clone(), Value::String(text.to_owned()));
        }
        Some(Value::Object(body))
    }
}

fn binary_field(field: &Field) -> bool {
    if field.filename.is_some() {
        return true;
    }
    if let Some(mime) = field.mime.as_deref() {
        let mime = mime
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let textual = mime.is_empty()
            || mime.starts_with("text/")
            || mime == "application/json"
            || mime.ends_with("+json");
        if !textual {
            return true;
        }
    }
    std::str::from_utf8(&field.data).is_err()
}

pub async fn multipart_field_presence(content_type: &str, body: Bytes) -> Result<(bool, bool)> {
    let boundary = multer::parse_boundary(content_type)?;
    let mut parts = multer::Multipart::new(
        futures_util::stream::once(async move { Ok::<_, std::io::Error>(body) }),
        boundary,
    );
    let mut purpose = false;
    let mut file = false;
    while let Some(field) = parts.next_field().await? {
        let name = field.name().context("missing field name")?.to_owned();
        purpose |= name == "purpose";
        file |= name == "file";
        field.bytes().await?;
    }
    Ok((purpose, file))
}

// Validate the entire batch before sending any part of it to a provider.
// Each public name must identify a single account and upstream model.
pub async fn batch_form<'a>(
    content_type: &str,
    bytes: Bytes,
    resources: &crate::resources::Resources,
    cfg: &'a Config,
    selected: Option<&'a str>,
) -> Result<Option<(&'a Route, Form)>> {
    let boundary = multer::parse_boundary(content_type)?;
    let mut parts = multer::Multipart::new(
        futures_util::stream::once(async move { Ok::<_, std::io::Error>(bytes) }),
        boundary,
    );
    let mut fields = Vec::new();
    let mut purpose = None;
    while let Some(field) = parts.next_field().await? {
        let name = field.name().context("missing name")?.to_owned();
        let filename = field.file_name().map(str::to_owned);
        let mime = field.content_type().map(ToString::to_string);
        let data = field.bytes().await?;
        if name == "purpose" {
            ensure!(purpose.is_none(), "duplicate purpose");
            purpose = Some(data == "batch");
        }
        fields.push(Field {
            name,
            filename,
            mime,
            data,
        });
    }
    if purpose != Some(true) {
        return Ok(None);
    }
    ensure!(
        fields.iter().filter(|f| f.name == "file").count() == 1,
        "one batch file required"
    );
    let mut form = Form::new();
    let mut account: Option<&Route> = None;
    for field in fields {
        let data = if field.name == "file" {
            // An attachment on a later line can disambiguate earlier rows.
            // Intersect eligible accounts before translating any model names.
            let source = std::str::from_utf8(&field.data)?;
            let mut possible: Option<Vec<&Route>> = None;
            let same = |a: &Route, b: &Route| {
                a.key == b.key
                    && crate::wire::endpoint_for(&a.base, "files")
                        == crate::wire::endpoint_for(&b.base, "files")
            };
            let mut mappings = std::collections::HashMap::new();
            for line in source.lines().filter(|line| !line.trim().is_empty()) {
                let mut row: Value = serde_json::from_str(line)?;
                let body = row
                    .get_mut("body")
                    .filter(|v| v.is_object())
                    .context("missing batch body")?;
                let owner = resources
                    .resolve_files(body)
                    .map_err(|_| anyhow::anyhow!("unknown or mixed attachment accounts"))?;
                let public = cfg
                    .resolve(body["model"].as_str().context("missing model")?)
                    .context("unknown model")?;
                ensure!(
                    selected.is_none_or(|name| name == public),
                    "batch model mismatch"
                );
                let routes = mappings.entry(public).or_insert_with(|| {
                    cfg.routes
                        .iter()
                        .filter(|r| {
                            r.name == public
                                && !r.image()
                                && !r.audio
                                && r.wire != crate::wire::Wire::Messages
                        })
                        .collect::<Vec<_>>()
                });
                let candidates = possible.get_or_insert_with(|| routes.clone());
                candidates.retain(|r| {
                    owner.as_ref().is_none_or(|o| o.matches(r))
                        && routes.iter().any(|other| same(r, other))
                });
                ensure!(!candidates.is_empty(), "incompatible batch accounts");
            }
            let candidates = possible.context("empty batch")?;
            let chosen = candidates[0];
            ensure!(
                candidates.iter().all(|r| same(r, chosen)),
                "ambiguous batch account"
            );
            account = Some(chosen);
            let mut translated = std::collections::HashMap::new();
            for (public, routes) in mappings {
                let mut matches = routes.into_iter().filter(|r| same(r, chosen));
                let route = matches.next().context("missing deployment")?;
                ensure!(
                    matches.all(|r| r.upstream == route.upstream),
                    "ambiguous batch deployment"
                );
                translated.insert(public, &route.upstream);
            }
            let mut output = Vec::new();
            for line in source.lines().filter(|line| !line.trim().is_empty()) {
                let mut row: Value = serde_json::from_str(line)?;
                let body = row.get_mut("body").context("missing batch body")?;
                let owner = resources
                    .resolve_files(body)
                    .map_err(|_| anyhow::anyhow!("unknown attachment"))?;
                ensure!(
                    owner.is_none_or(|o| o.matches(chosen)),
                    "attachment account changed"
                );
                let public = cfg
                    .resolve(body["model"].as_str().context("missing model")?)
                    .context("unknown model")?;
                body["model"] = json!(translated[public]);
                serde_json::to_writer(&mut output, &row)?;
                output.push(b'\n');
            }
            Bytes::from(output)
        } else {
            field.data
        };
        let mut part = Part::stream_with_length(data.clone(), data.len() as u64);
        if let Some(name) = field.filename {
            part = part.file_name(name);
        }
        if let Some(mime) = field.mime {
            part = part.mime_str(&mime)?;
        }
        form = form.part(field.name, part);
    }
    Ok(Some((account.context("empty batch")?, form)))
}
pub fn image_refusal(bytes: &[u8]) -> bool {
    let message = String::from_utf8_lossy(bytes).to_lowercase();
    [
        "images api",
        "images endpoint",
        "image model",
        "image generation",
        "image edit",
        "not supported for this platform",
    ]
    .iter()
    .any(|phrase| message.contains(phrase))
}

pub fn image_policy_refusal(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let value = serde_json::from_str::<Value>(&text).ok();
    let values = value.as_ref().map_or_else(
        || vec![text.as_ref()],
        |value| {
            ["code", "type", "message"]
                .into_iter()
                .filter_map(|key| value["error"][key].as_str().or_else(|| value[key].as_str()))
                .collect()
        },
    );
    values.into_iter().any(|value| {
        let value = value.to_ascii_lowercase();
        [
            "content_policy",
            "content policy",
            "safety policy",
            "safety_violation",
            "prohibited content",
            "内容政策",
            "安全策略",
        ]
        .iter()
        .any(|needle| value.contains(needle))
    })
}

pub fn image_request(
    body: &Value,
    upload: Option<&Upload>,
    wire: crate::wire::Wire,
    model: &str,
) -> Value {
    use base64::Engine;
    let mut prompt = body["prompt"].as_str().unwrap_or_default();
    let mut urls = Vec::new();
    if let Some(upload) = upload {
        for field in &upload.fields {
            if field.name == "prompt" {
                if let Ok(s) = std::str::from_utf8(&field.data) {
                    prompt = s;
                }
            } else if matches!(field.name.as_str(), "image" | "image[]") {
                let data = &field.data;
                let mime = if data.starts_with(b"\xff\xd8\xff") {
                    "image/jpeg"
                } else if data.starts_with(b"GIF8") {
                    "image/gif"
                } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
                    "image/webp"
                } else {
                    "image/png"
                };
                urls.push(format!(
                    "data:{mime};base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(data)
                ));
            }
        }
    } else {
        for image in body["image"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(&body["image"]))
        {
            if let Some(url) = image.as_str() {
                urls.push(url.to_owned());
            }
        }
    }
    if wire == crate::wire::Wire::Responses {
        let mut content = vec![json!({"type":"input_text","text":prompt})];
        content.extend(
            urls.into_iter()
                .map(|url| json!({"type":"input_image","image_url":url})),
        );
        json!({"model":model,"input":[{"role":"user","content":content}],"tools":[{"type":"image_generation"}],"tool_choice":{"type":"image_generation"}})
    } else {
        let content = if urls.is_empty() {
            json!(prompt)
        } else {
            let mut parts = vec![json!({"type":"text","text":prompt})];
            parts.extend(
                urls.into_iter()
                    .map(|url| json!({"type":"image_url","image_url":{"url":url}})),
            );
            Value::Array(parts)
        };
        json!({"model":model,"messages":[{"role":"user","content":content}]})
    }
}

fn picture_url(url: &str, data: &mut Vec<Value>) {
    let url = url.trim();
    if let Some((_, encoded)) = url
        .strip_prefix("data:image/")
        .and_then(|s| s.split_once(";base64,"))
        && !encoded.is_empty()
    {
        data.push(json!({"b64_json":encoded}));
    } else if url.starts_with("https://") || url.starts_with("http://") {
        data.push(json!({"url":url}));
    }
}
fn pictures(value: &Value, data: &mut Vec<Value>) {
    if let Some(parts) = value.as_array() {
        for part in parts {
            pictures(part, data);
        }
        return;
    }
    if let Some(text) = value.as_str() {
        for token in text
            .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '<' | '>' | '"' | '\''))
        {
            let path = token
                .split('?')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if token.starts_with("data:image/")
                || [".png", ".jpeg", ".jpg", ".webp", ".gif"]
                    .iter()
                    .any(|ext| path.ends_with(ext))
            {
                picture_url(token, data);
            }
        }
        return;
    }
    if !value.is_object() {
        return;
    }
    if value["type"] == "image_generation_call" || value["type"] == "output_image" {
        for key in ["result", "b64_json", "base64"] {
            if let Some(s) = value[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                data.push(json!({"b64_json":s}));
                return;
            }
        }
    }
    if let Some(url) = value["image_url"]["url"]
        .as_str()
        .or_else(|| value["image_url"].as_str())
        .or_else(|| value["url"].as_str())
    {
        picture_url(url, data);
        return;
    }
    for key in ["content", "text"] {
        if let Some(part) = value.get(key) {
            pictures(part, data);
        }
    }
}
pub fn image_answer(answer: &Value, wire: crate::wire::Wire) -> Option<Value> {
    let mut data = vec![];
    if wire == crate::wire::Wire::Responses {
        pictures(&answer["output"], &mut data);
        if data.is_empty() {
            pictures(&answer["output_text"], &mut data);
        }
    } else {
        // Choices are alternative answers. Only collect the selected answer's
        // pictures, with structured image fields before links embedded in prose.
        let message = &answer["choices"][0]["message"];
        if let Some(images) = message["images"].as_array() {
            for image in images {
                if let Some(url) = image.as_str() {
                    picture_url(url, &mut data);
                } else {
                    pictures(image, &mut data);
                }
            }
        }
        let content = &message["content"];
        if let Some(parts) = content.as_array() {
            for part in parts.iter().filter(|part| part.get("image_url").is_some()) {
                pictures(part, &mut data);
            }
            for part in parts.iter().filter(|part| part.get("image_url").is_none()) {
                pictures(&part["text"], &mut data);
            }
        } else if content.is_string() {
            pictures(content, &mut data);
        }
    }
    (!data.is_empty()).then(|| json!({"created":chrono::Utc::now().timestamp(),"data":data}))
}
use crate::config::{Config, Route};
use std::{collections::HashMap, sync::Mutex, time::Instant};
struct Job {
    created: Instant,
    id: String,
    exact_deployment: Option<String>,
    base: String,
    model: String,
    upstream: String,
    key: String,
}
#[derive(Default)]
pub struct Videos(Mutex<HashMap<String, Job>>);
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
}
impl Videos {
    pub fn register(&self, route: &Route, body: &mut Value) -> Result<()> {
        self.register_inner(route, body, false)
    }

    pub(crate) fn register_exact(&self, route: &Route, body: &mut Value) -> Result<()> {
        self.register_inner(route, body, true)
    }

    fn register_inner(&self, route: &Route, body: &mut Value, exact: bool) -> Result<()> {
        let id = body["id"]
            .as_str()
            .filter(|id| valid_id(id))
            .context("missing video task id")?
            .to_owned();
        let mut jobs = self.0.lock().unwrap();
        jobs.retain(|_, j| j.created.elapsed().as_secs() < 86400);
        let public = if let Some(existing) = jobs.get(&id) {
            if exact {
                ensure!(
                    existing.exact_deployment.is_some() && existing.matches(route),
                    "video task id belongs to a different deployment"
                );
                id.clone()
            } else {
                format!("video_{}", uuid::Uuid::new_v4().simple())
            }
        } else {
            id.clone()
        };
        jobs.insert(
            public.clone(),
            Job {
                created: Instant::now(),
                id,
                exact_deployment: exact.then(|| route.id.clone()),
                base: route.base.clone(),
                upstream: route.upstream.clone(),
                model: route.name.clone(),
                key: route.key.clone(),
            },
        );
        body["id"] = public.into();
        Ok(())
    }
    pub fn lookup<'a>(&self, cfg: &'a Config, id: &str) -> Option<(&'a Route, String)> {
        let jobs = self.0.lock().unwrap();
        let job = jobs
            .get(id)
            .filter(|j| j.created.elapsed().as_secs() < 86400)?;
        let route = cfg.routes.iter().find(|r| r.video() && job.matches(r))?;
        Some((route, job.id.clone()))
    }
}

impl Job {
    fn matches(&self, route: &Route) -> bool {
        self.exact_deployment
            .as_ref()
            .is_none_or(|id| route.id == *id && route.info["media_task_protocol"] == "ephone")
            && route.base == self.base
            && route.upstream == self.upstream
            && route.name == self.model
            && route.key == self.key
    }
}
