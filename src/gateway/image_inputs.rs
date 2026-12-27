use serde_json::{Map, Value, json};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ImageInputStats {
    pub(super) image_count: u64,
    pub(super) inline_image_count: u64,
    pub(super) inline_image_bytes: u64,
    pub(super) largest_inline_image_bytes: u64,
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

fn first_truthy_reference<'a>(object: &'a Map<String, Value>) -> Option<&'a Value> {
    for key in ["image_url", "url", "file_id"] {
        if let Some(value) = object.get(key)
            && python_truthy(value)
        {
            return Some(value);
        }
    }
    None
}

fn image_reference_string(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) if !text.trim().is_empty() => Some(text.as_str()),
        Value::Object(object) => object
            .get("url")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty()),
        _ => None,
    }
}

pub(super) fn value_has_image_input(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            if object
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| matches!(kind, "input_image" | "image_url"))
            {
                return true;
            }
            if matches!(
                object.get("image_url"),
                Some(Value::String(_)) | Some(Value::Object(_))
            ) {
                return true;
            }
            object.values().any(value_has_image_input)
        }
        Value::Array(items) => items.iter().any(value_has_image_input),
        _ => false,
    }
}

pub(super) fn request_has_image_input(body: &Value) -> bool {
    value_has_image_input(body.get("input").unwrap_or(&Value::Null))
        || value_has_image_input(body.get("messages").unwrap_or(&Value::Null))
}

fn collect_request_image_references(value: &Value, references: &mut HashSet<String>) {
    match value {
        Value::Object(object) => {
            if object
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| matches!(kind, "input_image" | "image_url"))
                && let Some(reference) =
                    first_truthy_reference(object).and_then(image_reference_string)
            {
                references.insert(reference.to_owned());
            }
            if let Some(reference) = object.get("image_url").and_then(image_reference_string) {
                references.insert(reference.to_owned());
            }
            if let Some(reference) = object.get("file_id").and_then(image_reference_string) {
                references.insert(reference.to_owned());
            }
            for child in object.values() {
                collect_request_image_references(child, references);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_request_image_references(child, references);
            }
        }
        _ => {}
    }
}

pub(super) fn request_image_references(body: &Value) -> HashSet<String> {
    let mut references = HashSet::new();
    if let Some(value) = body.get("input") {
        collect_request_image_references(value, &mut references);
    }
    if let Some(value) = body.get("messages") {
        collect_request_image_references(value, &mut references);
    }
    references
}

fn dict_is_echoed_request_image(value: &Value, references: &HashSet<String>) -> bool {
    let Value::Object(object) = value else {
        return false;
    };
    let Some(reference) = first_truthy_reference(object).and_then(image_reference_string) else {
        return false;
    };
    if !references.contains(reference) {
        return false;
    }
    match object.get("type") {
        Some(Value::String(kind)) => matches!(kind.as_str(), "input_image" | "image_url"),
        None | Some(Value::Null) => object
            .keys()
            .all(|key| matches!(key.as_str(), "image_url" | "url" | "file_id" | "detail")),
        _ => true,
    }
}

enum Stripped {
    Omit,
    Value(Value),
}

fn strip_echoed_request_images(value: &Value, references: &HashSet<String>) -> Stripped {
    match value {
        Value::Array(items) => {
            let mut changed = false;
            let mut output = Vec::with_capacity(items.len());
            for item in items {
                match strip_echoed_request_images(item, references) {
                    Stripped::Omit => changed = true,
                    Stripped::Value(updated) => {
                        if updated != *item {
                            changed = true;
                        }
                        output.push(updated);
                    }
                }
            }
            if changed {
                Stripped::Value(Value::Array(output))
            } else {
                Stripped::Value(value.clone())
            }
        }
        Value::Object(object) => {
            if dict_is_echoed_request_image(value, references) {
                return Stripped::Omit;
            }
            let mut changed = false;
            let mut output = Map::new();
            for (key, item) in object {
                match strip_echoed_request_images(item, references) {
                    Stripped::Omit => changed = true,
                    Stripped::Value(updated) => {
                        if updated != *item {
                            changed = true;
                        }
                        output.insert(key.clone(), updated);
                    }
                }
            }
            if changed {
                Stripped::Value(Value::Object(output))
            } else {
                Stripped::Value(value.clone())
            }
        }
        _ => Stripped::Value(value.clone()),
    }
}

pub(super) fn sanitize_with_image_references(
    response: &mut Value,
    references: &HashSet<String>,
) -> bool {
    if references.is_empty() {
        return false;
    }
    match strip_echoed_request_images(response, references) {
        Stripped::Omit => {
            *response = json!({});
            true
        }
        Stripped::Value(sanitized) => {
            let changed = sanitized != *response;
            if changed {
                *response = sanitized;
            }
            changed
        }
    }
}

pub(super) fn sanitize_response_echoed_request_images(
    response: &mut Value,
    request: &Value,
) -> bool {
    let references = request_image_references(request);
    if references.is_empty() {
        return false;
    }
    sanitize_with_image_references(response, &references)
}

/// Sanitize one serialized SSE frame produced for a non-Responses client
/// wire.  Returns the original bytes unless a request image echo was found.
pub(super) fn sanitize_sse_frame_bytes(frame: &[u8], references: &HashSet<String>) -> Vec<u8> {
    if references.is_empty() {
        return frame.to_vec();
    }
    let Ok(text) = std::str::from_utf8(frame) else {
        return frame.to_vec();
    };
    let data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n");
    let Ok(mut value) = serde_json::from_str::<Value>(&data) else {
        return frame.to_vec();
    };
    if !sanitize_with_image_references(&mut value, references) {
        return frame.to_vec();
    }
    let payload = value.to_string();
    let mut replaced = false;
    let mut lines = Vec::new();
    for line in text.split('\n') {
        if line.starts_with("data:") {
            if !replaced {
                lines.push(format!("data: {payload}"));
                replaced = true;
            }
        } else {
            lines.push(line.to_owned());
        }
    }
    lines.join("\n").into_bytes()
}

fn split_image_data_url(value: &str) -> Option<&str> {
    if !value.starts_with("data:image/") {
        return None;
    }
    let marker = ";base64,";
    let index = value.find(marker)?;
    Some(&value[index + marker.len()..])
}

fn base64_decoded_size(encoded: &str) -> u64 {
    let padding = if encoded.ends_with("==") {
        2
    } else if encoded.ends_with('=') {
        1
    } else {
        0
    };
    ((encoded.len() as u64 * 3) / 4).saturating_sub(padding)
}

fn image_data_url_size(value: Option<&str>) -> u64 {
    value
        .and_then(split_image_data_url)
        .map(base64_decoded_size)
        .unwrap_or(0)
}

fn record_inline_size(stats: &mut ImageInputStats, size: u64) {
    stats.inline_image_count += 1;
    stats.inline_image_bytes += size;
    stats.largest_inline_image_bytes = stats.largest_inline_image_bytes.max(size);
}

fn visit_image_input_stats(current: &Value, stats: &mut ImageInputStats) {
    match current {
        Value::Object(object) => {
            let item_type = object.get("type").and_then(Value::as_str);
            let mut is_image_part = matches!(item_type, Some("input_image" | "image_url"));
            let mut image_reference = first_truthy_reference(object);
            if !is_image_part
                && matches!(
                    object.get("image_url"),
                    Some(Value::String(_)) | Some(Value::Object(_))
                )
            {
                is_image_part = true;
                image_reference = object.get("image_url");
            }
            if is_image_part {
                stats.image_count += 1;
                let size = image_reference
                    .and_then(image_reference_string)
                    .map(|value| image_data_url_size(Some(value)))
                    .unwrap_or(0);
                if size > 0 {
                    record_inline_size(stats, size);
                }
                return;
            }
            if item_type == Some("image")
                && let Some(Value::Object(source)) = object.get("source")
                && source
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("base64"))
                && let Some(data) = source.get("data").and_then(Value::as_str)
                && !data.is_empty()
            {
                stats.image_count += 1;
                record_inline_size(stats, base64_decoded_size(data));
                return;
            }
            for child in object.values() {
                visit_image_input_stats(child, stats);
            }
        }
        Value::Array(items) => {
            for child in items {
                visit_image_input_stats(child, stats);
            }
        }
        _ => {}
    }
}

pub(super) fn image_input_stats(value: &Value) -> ImageInputStats {
    let mut stats = ImageInputStats::default();
    visit_image_input_stats(value, &mut stats);
    stats
}

fn value_has_encrypted_content(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|content| !content.is_empty())
                || object.values().any(value_has_encrypted_content)
        }
        Value::Array(items) => items.iter().any(value_has_encrypted_content),
        _ => false,
    }
}

fn image_budget_parts(value: &Value) -> (ImageInputStats, ImageInputStats) {
    if let Value::Array(items) = value {
        let last_encrypted = items
            .iter()
            .enumerate()
            .filter(|(_, item)| value_has_encrypted_content(item))
            .map(|(index, _)| index)
            .max();
        if let Some(index) = last_encrypted {
            return (
                image_input_stats(&Value::Array(items[..=index].to_vec())),
                image_input_stats(&Value::Array(items[index + 1..].to_vec())),
            );
        }
        return (
            ImageInputStats::default(),
            image_input_stats(&Value::Array(items.clone())),
        );
    }
    (ImageInputStats::default(), image_input_stats(value))
}

fn add_count_pair(total: &mut u64, left: &mut u64, right: &mut u64, a: u64, b: u64) {
    *left += a;
    *right += b;
    *total += a + b;
}

fn add_largest_pair(total: &mut u64, left: &mut u64, right: &mut u64, a: u64, b: u64) {
    *left = (*left).max(a);
    *right = (*right).max(b);
    *total = (*total).max(a).max(b);
}

pub(super) fn image_input_budget(body: &Value) -> Option<Value> {
    let mut total = ImageInputStats::default();
    let mut prefix_total = ImageInputStats::default();
    let mut suffix_total = ImageInputStats::default();
    for key in ["input", "messages"] {
        let value = body.get(key).unwrap_or(&Value::Null);
        let (prefix, suffix) = image_budget_parts(value);
        add_count_pair(
            &mut total.image_count,
            &mut prefix_total.image_count,
            &mut suffix_total.image_count,
            prefix.image_count,
            suffix.image_count,
        );
        add_count_pair(
            &mut total.inline_image_count,
            &mut prefix_total.inline_image_count,
            &mut suffix_total.inline_image_count,
            prefix.inline_image_count,
            suffix.inline_image_count,
        );
        add_count_pair(
            &mut total.inline_image_bytes,
            &mut prefix_total.inline_image_bytes,
            &mut suffix_total.inline_image_bytes,
            prefix.inline_image_bytes,
            suffix.inline_image_bytes,
        );
        add_largest_pair(
            &mut total.largest_inline_image_bytes,
            &mut prefix_total.largest_inline_image_bytes,
            &mut suffix_total.largest_inline_image_bytes,
            prefix.largest_inline_image_bytes,
            suffix.largest_inline_image_bytes,
        );
    }
    if total.image_count == 0 {
        return None;
    }
    Some(json!({
        "image_count": total.image_count,
        "inline_image_count": total.inline_image_count,
        "inline_image_bytes": total.inline_image_bytes,
        "largest_inline_image_bytes": total.largest_inline_image_bytes,
        "encrypted_prefix_image_count": prefix_total.image_count,
        "encrypted_prefix_inline_image_count": prefix_total.inline_image_count,
        "encrypted_prefix_inline_image_bytes": prefix_total.inline_image_bytes,
        "encrypted_prefix_largest_inline_image_bytes": prefix_total.largest_inline_image_bytes,
        "new_suffix_image_count": suffix_total.image_count,
        "new_suffix_inline_image_count": suffix_total.inline_image_count,
        "new_suffix_inline_image_bytes": suffix_total.inline_image_bytes,
        "new_suffix_largest_inline_image_bytes": suffix_total.largest_inline_image_bytes,
        "encrypted_boundary_present": value_has_encrypted_content(
            body.get("input").unwrap_or(&Value::Null)
        ) || value_has_encrypted_content(body.get("messages").unwrap_or(&Value::Null)),
    }))
}

pub(super) fn deployment_allows_responses_image_input(deployment: &Value) -> bool {
    // Original deployments nest this flag under `model_info`; this app's
    // Route.info is the model_info object itself.
    let model_info = deployment.get("model_info").unwrap_or(deployment);
    !matches!(
        model_info.get("supports_responses_image_input"),
        Some(Value::Bool(false))
    )
}

/// Add the optional `image_budget` field to a request trace summary, as the
/// original `_trace_request_summary` does when the request carries images.
pub(super) fn attach_image_budget(mut summary: Value, body: &Value) -> Value {
    if let Some(budget) = image_input_budget(body)
        && let Some(object) = summary.as_object_mut()
    {
        object.insert("image_budget".into(), budget);
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    fn inline_image(byte_count: usize) -> Value {
        let encoded = base64::engine::general_purpose::STANDARD.encode(vec![0u8; byte_count]);
        json!({"type": "input_image", "image_url": format!("data:image/png;base64,{encoded}")})
    }

    fn messages_image(byte_count: usize) -> Value {
        let encoded = base64::engine::general_purpose::STANDARD.encode(vec![0u8; byte_count]);
        json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/png",
                "data": encoded,
            }
        })
    }

    #[test]
    fn largest_inline_image_is_a_maximum_across_both_request_keys() {
        let budget = image_input_budget(&json!({
            "input": [inline_image(300)],
            "messages": [inline_image(1200)],
        }))
        .unwrap();
        assert_eq!(budget["inline_image_bytes"], 1500);
        assert_eq!(budget["largest_inline_image_bytes"], 1200);
        assert_eq!(budget["new_suffix_largest_inline_image_bytes"], 1200);
    }

    #[test]
    fn a_messages_picture_counts_toward_the_budget() {
        let budget = image_input_budget(&json!({
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "look"}, messages_image(1200)],
            }]
        }))
        .unwrap();
        assert_eq!(budget["image_count"], 1);
        assert_eq!(budget["inline_image_count"], 1);
        assert_eq!(budget["inline_image_bytes"], 1200);
    }

    #[test]
    fn largest_inline_image_is_a_maximum_across_the_encrypted_boundary() {
        let budget = image_input_budget(&json!({
            "input": [
                inline_image(900),
                {"type": "reasoning", "encrypted_content": "signed"},
                inline_image(600),
            ],
        }))
        .unwrap();
        assert_eq!(budget["image_count"], 2);
        assert_eq!(budget["largest_inline_image_bytes"], 900);
        assert_eq!(budget["encrypted_prefix_largest_inline_image_bytes"], 900);
        assert_eq!(budget["new_suffix_largest_inline_image_bytes"], 600);
        assert_eq!(budget["encrypted_boundary_present"], true);
    }

    #[test]
    fn an_echoed_image_with_a_malformed_type_is_still_stripped() {
        let request = json!({
            "model": "default-chat",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_image", "image_url": "data:image/png;base64,abc"}],
            }],
        });
        for malformed in [json!([]), json!({}), json!(["input_image"])] {
            let mut response = json!({
                "id": "resp_1",
                "output": [{
                    "type": "message",
                    "content": [{"type": malformed, "image_url": "data:image/png;base64,abc"}],
                }],
            });
            assert!(sanitize_response_echoed_request_images(
                &mut response,
                &request
            ));
            assert!(
                !serde_json::to_string(&response)
                    .unwrap()
                    .contains("data:image")
            );
        }
    }

    #[test]
    fn echoed_request_images_are_stripped_but_other_images_remain() {
        let request = json!({
            "input": [{"type": "input_image", "image_url": "data:image/png;base64,abc"}],
        });
        let mut response = json!({
            "output": [{
                "type": "message",
                "content": [
                    {"type": "input_image", "image_url": "data:image/png;base64,abc"},
                    {"type": "input_image", "image_url": "data:image/png;base64,other"},
                    {"type": "output_text", "text": "seen"},
                ],
            }],
        });
        assert!(sanitize_response_echoed_request_images(
            &mut response,
            &request
        ));
        let text = serde_json::to_string(&response).unwrap();
        assert!(!text.contains("base64,abc"));
        assert!(text.contains("base64,other"));
        assert!(text.contains("seen"));
    }

    #[test]
    fn a_top_level_echoed_image_becomes_an_empty_object() {
        let request =
            json!({"input": [{"type": "input_image", "image_url": "https://example.test/a.png"}]});
        let mut response =
            json!({"type": "input_image", "image_url": "https://example.test/a.png"});
        assert!(sanitize_response_echoed_request_images(
            &mut response,
            &request
        ));
        assert_eq!(response, json!({}));
    }

    #[test]
    fn text_only_requests_leave_the_response_untouched() {
        let request = json!({"input": "hello"});
        let mut response =
            json!({"output": [{"type": "input_image", "image_url": "https://example.test/a.png"}]});
        let before = response.clone();
        assert!(!sanitize_response_echoed_request_images(
            &mut response,
            &request
        ));
        assert_eq!(response, before);
    }

    #[test]
    fn request_image_references_collects_input_and_messages_spellings() {
        let request = json!({
            "input": [{"type": "input_image", "image_url": {"url": "https://example.test/a.png"}}],
            "messages": [{"content": [{"type": "image_url", "url": "https://example.test/b.png"}]}],
        });
        let references = request_image_references(&request);
        assert!(references.contains("https://example.test/a.png"));
        assert!(references.contains("https://example.test/b.png"));
    }

    #[test]
    fn image_input_detection_and_deployment_gate() {
        assert!(request_has_image_input(
            &json!({"input": [{"type": "input_image", "image_url": "x"}]})
        ));
        assert!(request_has_image_input(
            &json!({"messages": [{"content": [{"image_url": "x"}]}]})
        ));
        assert!(!request_has_image_input(&json!({"input": "hello"})));
        assert!(!deployment_allows_responses_image_input(&json!({
            "model_info": {"supports_responses_image_input": false}
        })));
        assert!(deployment_allows_responses_image_input(&json!({
            "model_info": {"supports_responses_image_input": true}
        })));
        assert!(deployment_allows_responses_image_input(&json!({})));
    }

    #[test]
    fn attach_image_budget_only_adds_the_field_when_images_exist() {
        let body = json!({"input": [inline_image(3)]});
        let summary = attach_image_budget(json!({"model": "m"}), &body);
        assert_eq!(summary["image_budget"], image_input_budget(&body).unwrap());
        let summary = attach_image_budget(json!({"model": "m"}), &json!({"input": "hi"}));
        assert!(summary.get("image_budget").is_none());
    }
}
