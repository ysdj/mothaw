//! Preserve JSON reference media and retry OpenAI-compatible video creation.
//!
//! Ports `young_router/proxy/video_json.py`: a request with JSON reference
//! fields stays JSON instead of being flattened into form fields, and a
//! multipart request refused for its format gets one JSON retry.

use crate::media::Upload;
use reqwest::multipart::{Form, Part};
use serde_json::{Map, Value, json};

const JSON_REFERENCE_FIELDS: [&str; 15] = [
    "first_frame",
    "last_frame",
    "image_url",
    "image_urls",
    "image_list",
    "images",
    "reference_images",
    "reference_image_urls",
    "video_url",
    "video_urls",
    "video_list",
    "videos",
    "reference_videos",
    "reference_video_urls",
    "audios",
];
const FORMAT_REFUSALS: [&str; 3] = [
    "requires json references",
    "video_json_invalid",
    "请提交 json 素材链接",
];
const OPENROUTER_VIDEO_FIELDS: [&str; 6] = [
    "duration",
    "aspect_ratio",
    "frame_images",
    "input_references",
    "generate_audio",
    "seed",
];
const MAX_FORM_DEPTH: usize = 100;

pub(super) struct Request {
    body: Value,
    input_reference: bool,
    serializable: bool,
}

impl Request {
    pub(super) fn new(client_body: &Value, upload: Option<&Upload>, upstream_model: &str) -> Self {
        if let Some(upload) = upload {
            let input_reference = upload.has_field("input_reference");
            let fields = upload.json_fields();
            let serializable = fields.is_some();
            let mut body = fields.unwrap_or_else(|| json!({}));
            if let Some(object) = body.as_object_mut() {
                object.insert("model".into(), upstream_model.into());
            }
            return Self {
                body,
                input_reference,
                serializable,
            };
        }
        let body = merged_body(client_body, upstream_model);
        let input_reference = body
            .get("input_reference")
            .is_some_and(|value| !value.is_null());
        Self {
            body,
            input_reference,
            serializable: true,
        }
    }

    pub(super) fn should_json_first(&self) -> bool {
        self.serializable
            && !self.input_reference
            && JSON_REFERENCE_FIELDS
                .iter()
                .any(|field| self.body.get(*field).is_some_and(|value| !value.is_null()))
    }

    pub(super) fn can_retry(&self) -> bool {
        self.serializable && !self.input_reference
    }

    pub(super) fn json_payload(&self) -> Option<&Value> {
        self.serializable.then_some(&self.body)
    }

    pub(super) fn multipart_form(&self) -> Result<Form, ()> {
        let object = self.body.as_object().ok_or(())?;
        let mut form = Form::new();
        for (key, value) in object {
            if key == "input_reference" {
                if !value.is_null() {
                    let bytes = match value {
                        Value::String(text) => text.as_bytes().to_vec(),
                        other => serde_json::to_vec(other).map_err(|_| ())?,
                    };
                    let part = Part::bytes(bytes)
                        .file_name("input_reference.png")
                        .mime_str("image/png")
                        .map_err(|_| ())?;
                    form = form.part("input_reference", part);
                }
                continue;
            }
            let mut fields = Vec::new();
            flatten_form_field(key, value, 0, &mut fields)?;
            for (name, value) in fields {
                form = form.text(name, value);
            }
        }
        Ok(form)
    }
}

fn merged_body(client_body: &Value, upstream_model: &str) -> Value {
    let source = client_body.as_object();
    let nested_kwargs = source
        .and_then(|values| values.get("kwargs"))
        .and_then(Value::as_object);
    let mut params = Map::new();
    if let Some(values) = source {
        for (key, value) in values {
            if matches!(key.as_str(), "kwargs" | "extra_body" | "prompt" | "model")
                || value.is_null()
                || OPENROUTER_VIDEO_FIELDS.contains(&key.as_str())
            {
                continue;
            }
            params.insert(key.clone(), value.clone());
        }
    }
    if let Some(values) = nested_kwargs {
        for (key, value) in values {
            if key == "extra_body"
                || value.is_null()
                || OPENROUTER_VIDEO_FIELDS.contains(&key.as_str())
            {
                continue;
            }
            params.insert(key.clone(), value.clone());
        }
    }

    let mut extra_body = Map::new();
    for source in [
        source.and_then(|values| values.get("extra_body")),
        nested_kwargs.and_then(|values| values.get("extra_body")),
    ] {
        if let Some(values) = source.and_then(Value::as_object) {
            for (key, value) in values {
                if !value.is_null() {
                    extra_body.insert(key.clone(), value.clone());
                }
            }
        }
    }
    for (key, value) in &extra_body {
        if !OPENROUTER_VIDEO_FIELDS.contains(&key.as_str()) {
            params.insert(key.clone(), value.clone());
        }
    }
    for (key, value) in extra_body {
        params.insert(key, value);
    }
    params.remove("prompt");
    params.remove("model");
    params.remove("extra_headers");
    params.remove("timeout");

    let mut merged = Map::new();
    merged.insert("model".into(), upstream_model.into());
    if let Some(prompt) = source
        .and_then(|values| values.get("prompt"))
        .filter(|value| !value.is_null())
    {
        merged.insert("prompt".into(), prompt.clone());
    }
    merged.extend(params);
    Value::Object(merged)
}

fn flatten_form_field(
    key: &str,
    value: &Value,
    depth: usize,
    out: &mut Vec<(String, String)>,
) -> Result<(), ()> {
    if depth > MAX_FORM_DEPTH {
        return Err(());
    }
    match value {
        Value::Null => {}
        Value::Object(values) => {
            for (child, value) in values {
                flatten_form_field(&format!("{key}[{child}]"), value, depth + 1, out)?;
            }
        }
        Value::Array(values) => {
            for value in values {
                flatten_form_field(&format!("{key}[]"), value, depth + 1, out)?;
            }
        }
        Value::String(value) => {
            if !value.is_empty() {
                out.push((key.to_owned(), value.clone()));
            }
        }
        Value::Bool(value) => out.push((key.to_owned(), value.to_string())),
        Value::Number(value) => out.push((key.to_owned(), value.to_string())),
    }
    Ok(())
}

pub(super) fn refusal_text(bytes: &[u8]) -> String {
    let raw = String::from_utf8_lossy(bytes);
    let mut text = raw.to_string();
    if let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(bytes)
        && let Some(message) = payload
            .get("error")
            .and_then(Value::as_object)
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
    {
        text.push(' ');
        text.push_str(message);
    }
    text.to_lowercase()
}

pub(super) fn format_refusal(status: u16, bytes: &[u8]) -> bool {
    status == 400 && {
        let text = refusal_text(bytes);
        FORMAT_REFUSALS.iter().any(|refusal| text.contains(refusal))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_reference_fields_cover_all_media_names() {
        for field in JSON_REFERENCE_FIELDS {
            let body = json!({field:"https://example.com/reference"});
            let request = Request::new(&body, None, "upstream");
            assert!(request.should_json_first(), "{field}");
            assert_eq!(request.json_payload().unwrap()["model"], "upstream");
        }
        for body in [
            json!({"images":null}),
            json!({"images":["https://example.com/a.png"],"input_reference":"frame"}),
            json!({"extra_body":{"input_reference":"frame"},"images":["a"]}),
        ] {
            assert!(!Request::new(&body, None, "upstream").should_json_first());
        }
        let nested = json!({
            "model":"Video",
            "prompt":"animate",
            "seconds":"5",
            "images":["https://example.com/top.png"],
            "ignored":null,
            "extra_body":{
                "images":["https://example.com/a.png"],
                "seconds":"10",
                "frame_images":[{"type":"image_url","image_url":{"url":"https://example.com/frame.png"}}],
                "prompt":"wrong",
                "model":"wrong",
                "ignored":null
            },
            "parameters":{"audios":["https://example.com/a.mp3"]}
        });
        let request = Request::new(&nested, None, "upstream");
        assert!(request.should_json_first());
        let payload = request.json_payload().unwrap();
        assert_eq!(payload["images"][0], "https://example.com/a.png");
        assert_eq!(payload["seconds"], "10");
        assert_eq!(payload["model"], "upstream");
        assert_eq!(payload["prompt"], "animate");
        assert_eq!(
            payload["parameters"]["audios"][0],
            "https://example.com/a.mp3"
        );
        assert!(payload.get("ignored").is_none());
        assert!(payload.get("extra_body").is_none());
        assert!(payload["frame_images"].is_array());

        let nested_kwargs = json!({
            "model":"Video",
            "prompt":"animate",
            "extra_body":{"images":["https://example.com/top.png"]},
            "kwargs":{"extra_body":{"images":["https://example.com/nested.png"]}}
        });
        let request = Request::new(&nested_kwargs, None, "upstream");
        assert!(request.should_json_first());
        assert_eq!(
            request.json_payload().unwrap()["images"][0],
            "https://example.com/nested.png"
        );

        let parameters_only = json!({
            "model":"Video",
            "prompt":"animate",
            "parameters":{"images":["https://example.com/a.png"]}
        });
        let request = Request::new(&parameters_only, None, "upstream");
        assert!(!request.should_json_first());
        assert_eq!(
            request.json_payload().unwrap()["parameters"]["images"][0],
            "https://example.com/a.png"
        );
    }

    #[test]
    fn multipart_fields_flatten_arrays_and_objects_like_openai() {
        let mut fields = Vec::new();
        flatten_form_field("model", &json!("test-video"), 0, &mut fields).unwrap();
        flatten_form_field(
            "images",
            &json!(["https://example.com/a.png", "https://example.com/b.png"]),
            0,
            &mut fields,
        )
        .unwrap();
        flatten_form_field(
            "character",
            &json!({"name":"Alice","enabled":true}),
            0,
            &mut fields,
        )
        .unwrap();
        assert_eq!(
            fields,
            vec![
                ("model".into(), "test-video".into()),
                ("images[]".into(), "https://example.com/a.png".into()),
                ("images[]".into(), "https://example.com/b.png".into()),
                ("character[name]".into(), "Alice".into()),
                ("character[enabled]".into(), "true".into()),
            ]
        );
    }

    #[test]
    fn refusal_matching_covers_all_forms_and_json_decoded_messages() {
        for refusal in [
            "this video model requires JSON references",
            "VIDEO_JSON_INVALID: invalid JSON body",
            "请提交 JSON 素材链接 (request id: abc)",
        ] {
            let body = json!({"error":{"message":refusal}}).to_string();
            assert!(format_refusal(400, body.as_bytes()), "{refusal}");
            assert!(!format_refusal(502, body.as_bytes()), "{refusal}");
        }
        let escaped =
            br#"{"error":{"message":"\u8bf7\u63d0\u4ea4 JSON \u7d20\u6750\u94fe\u63a5"}}"#;
        assert!(!String::from_utf8_lossy(escaped).contains("请提交"));
        assert!(format_refusal(400, escaped));
        assert!(!format_refusal(
            400,
            br#"{"error":{"message":"reference_image_urls requires public HTTPS URLs"}}"#
        ));
        assert!(!format_refusal(
            400,
            br#"{"error":{"message":"unsupported video reference field"}}"#
        ));
        assert!(!format_refusal(400, b"plain failure"));
    }

    #[test]
    fn input_reference_blocks_retry_and_becomes_a_file_part() {
        let body = json!({
            "model":"Video",
            "prompt":"animate",
            "input_reference":"data:image/png;base64,AAAA"
        });
        let request = Request::new(&body, None, "test-video");
        assert!(!request.should_json_first());
        assert!(!request.can_retry());
        assert!(request.multipart_form().is_ok());
    }
}
