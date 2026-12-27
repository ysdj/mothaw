//! Image-generation result delivery for Responses streams.
//!
//! Mirrors young_router/proxy/image_generation.py: validate provider image
//! results, persist them to the Codex generated-images directory, attach the
//! native saved_path, restore a missing response.output_item.added opening
//! frame, and point assistant-visible markdown links at the current file.

use base64::Engine as _;
use regex::{Captures, Regex};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

const OPENED_ITEM_LIMIT: usize = 64;
const FALLBACK_ATTEMPTS_METADATA_KEY: &str = "image_generation_tool_runtime_fallback_attempts";
const IMAGE_GENERATION_GUIDANCE_ENABLED_KEY: &str =
    "YOUNG_ROUTER_IMAGE_GENERATION_GUIDANCE_ENABLED";
const STREAM_FALLBACK_METADATA_KEY: &str = "litellm_image_generation_streaming_fallback_attempted";
const VERIFIED_FALLBACK_DEPLOYMENT_IDS_KEY: &str = "_young_router_verified_fallback_deployment_ids";
const FORCED_PAYLOAD_KEYS: &[&str] = &[
    "model",
    "input",
    "instructions",
    "tools",
    "temperature",
    "top_p",
    "max_output_tokens",
    "parallel_tool_calls",
    "truncation",
    "reasoning",
    "text",
    "include",
    "store",
    "previous_response_id",
    "litellm_metadata",
    "user",
    "service_tier",
    "stream_timeout",
    "_target_order",
    "_excluded_deployment_ids",
    "_young_router_verified_fallback_deployment_ids",
];

static UNSAFE_COMPONENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]+").unwrap());
static SESSION_KEY_SEPARATOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-z0-9]+").unwrap());
static MARKDOWN_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(!\[[^\]]*\]\()(?P<target><[^>]+>|[^)\s]+)(\))").unwrap());
static GENERATED_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:/[A-Za-z0-9._-]+)+/generated_images/[A-Za-z0-9._/-]+|generated_images/[A-Za-z0-9._/-]+")
        .unwrap()
});

fn starts_with_any(bytes: &[u8], prefixes: &[&[u8]]) -> bool {
    prefixes.iter().any(|prefix| bytes.starts_with(prefix))
}

fn decode_result_text(text: &str) -> Option<Vec<u8>> {
    let mut encoded = text.trim();
    if encoded.starts_with("data:image/") {
        let (header, rest) = encoded.split_once(',')?;
        if !header.to_ascii_lowercase().contains(";base64") {
            return None;
        }
        encoded = rest;
    }
    if encoded.is_empty() {
        return None;
    }
    let compact: String = encoded.chars().filter(|ch| !ch.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .ok()
}

/// Decode a provider image result without accepting arbitrary text.
pub(super) fn result_bytes(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::Object(object) => {
            for key in ["b64_json", "base64", "data", "result"] {
                if let Some(candidate) = object.get(key)
                    && let Some(decoded) = result_bytes(candidate)
                {
                    return Some(decoded);
                }
            }
            None
        }
        Value::String(text) => decode_result_text(text),
        _ => None,
    }
}

/// Return whether raw result bytes are a supported raster image.
pub(super) fn result_is_valid_bytes(image_bytes: &[u8]) -> bool {
    if image_bytes.is_empty() {
        return false;
    }
    if image_bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return image_bytes.len() >= 33
            && &image_bytes[12..16] == b"IHDR"
            && image_bytes[image_bytes.len() - 32..]
                .windows(4)
                .any(|window| window == b"IEND");
    }
    if starts_with_any(image_bytes, &[b"GIF87a", b"GIF89a"]) {
        return image_bytes.len() >= 14 && image_bytes.last() == Some(&b';');
    }
    if image_bytes.starts_with(b"\xff\xd8\xff") {
        return image_bytes.ends_with(b"\xff\xd9");
    }
    if image_bytes.starts_with(b"RIFF") && image_bytes.len() >= 12 && &image_bytes[8..12] == b"WEBP"
    {
        return image_bytes.len() >= 20;
    }
    if image_bytes.starts_with(b"BM") {
        return image_bytes.len() >= 26;
    }
    if starts_with_any(image_bytes, &[b"II*\x00", b"MM\x00*"]) {
        return image_bytes.len() >= 8;
    }
    false
}

pub(super) fn result_is_valid(value: &Value) -> bool {
    result_bytes(value).is_some_and(|bytes| result_is_valid_bytes(&bytes))
}

pub(super) fn result_extension_bytes(image_bytes: &[u8]) -> Option<&'static str> {
    if image_bytes.is_empty() {
        return None;
    }
    if image_bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if starts_with_any(image_bytes, &[b"GIF87a", b"GIF89a"]) {
        return Some("gif");
    }
    if image_bytes.starts_with(b"\xff\xd8\xff") {
        return Some("jpg");
    }
    if image_bytes.starts_with(b"RIFF") && image_bytes.len() >= 12 && &image_bytes[8..12] == b"WEBP"
    {
        return Some("webp");
    }
    if image_bytes.starts_with(b"BM") {
        return Some("bmp");
    }
    if starts_with_any(image_bytes, &[b"II*\x00", b"MM\x00*"]) {
        return Some("tiff");
    }
    None
}

pub(super) fn result_extension(value: &Value) -> Option<&'static str> {
    result_bytes(value).and_then(|bytes| result_extension_bytes(&bytes))
}

pub(super) fn result_is_present(value: &Value) -> bool {
    match value {
        Value::String(text) => !text.trim().is_empty(),
        Value::Null => false,
        _ => true,
    }
}

pub(super) fn safe_path_component(value: &str, fallback: &str) -> String {
    let replaced = UNSAFE_COMPONENT.replace_all(value.trim(), "-");
    let trimmed = replaced.trim_matches(|ch| ch == '.' || ch == '-');
    let limited: String = trimmed.chars().take(160).collect();
    if limited.is_empty() {
        fallback.to_owned()
    } else {
        limited
    }
}

fn text_candidate(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) if number.is_i64() || number.is_u64() => Some(number.to_string()),
        _ => None,
    }
}

fn normalized_session_key(key: &str) -> String {
    SESSION_KEY_SEPARATOR
        .replace_all(&key.to_ascii_lowercase(), "")
        .into_owned()
}

fn visit_session(value: &Value, depth: usize) -> Option<String> {
    if depth > 7 {
        return None;
    }
    match value {
        Value::Object(object) => {
            for (key, candidate) in object {
                let normalized = normalized_session_key(key);
                if matches!(
                    normalized.as_str(),
                    "threadid" | "sessionid" | "conversationid" | "taskid"
                ) && let Some(text) = text_candidate(candidate)
                    && !text.trim().is_empty()
                {
                    return Some(safe_path_component(&text, "unknown-session"));
                }
            }
            for nested in object.values() {
                if let Some(found) = visit_session(nested, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for nested in items.iter().take(32) {
                if let Some(found) = visit_session(nested, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Choose the Codex generated-image directory from request metadata.
pub(super) fn session_component(request_data: Option<&Value>) -> String {
    if let Some(Value::Object(object)) = request_data {
        for key in [
            "client_metadata",
            "litellm_metadata",
            "metadata",
            "litellm_params",
        ] {
            if let Some(preferred) = object.get(key)
                && let Some(found) = visit_session(preferred, 0)
            {
                return found;
            }
        }
    }
    request_data
        .and_then(|request| visit_session(request, 0))
        .unwrap_or_else(|| "unknown-session".to_owned())
}

pub(super) fn call_identifier(item: &Value) -> String {
    for key in ["call_id", "id"] {
        if let Some(text) = item.get(key).and_then(text_candidate)
            && !text.trim().is_empty()
        {
            return safe_path_component(&text, "image-generation");
        }
    }
    "image-generation".to_owned()
}

fn expand_home(text: &str) -> PathBuf {
    if text == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = text.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(text)
}

fn normalized_absolute(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut normalized = PathBuf::new();
    for component in base.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn absolute_key(text: &str) -> PathBuf {
    normalized_absolute(&expand_home(text))
}

fn read_header(path: &Path) -> Option<([u8; 32], usize)> {
    let mut file = fs::File::open(path).ok()?;
    let mut buffer = [0u8; 32];
    let mut total = 0usize;
    while total < buffer.len() {
        let read = file.read(&mut buffer[total..]).ok()?;
        if read == 0 {
            break;
        }
        total += read;
    }
    Some((buffer, total))
}

/// Whether an existing generated-image reference may stay in a payload.
pub(super) fn path_is_usable(value: &str, current_path: &str) -> bool {
    let path_text = value.strip_prefix("file://").unwrap_or(value);
    if path_text == current_path {
        return true;
    }
    let path = expand_home(path_text);
    let metadata = match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return false,
    };
    let (header, read) = match read_header(&path) {
        Some(header) => header,
        None => return false,
    };
    let header = &header[..read];
    if header.starts_with(b"\x89PNG\r\n\x1a\n") && header.len() >= 24 {
        let width = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);
        let height = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
        return width > 0 && height > 0 && u64::from(width) * u64::from(height) > 1;
    }
    if starts_with_any(header, &[b"GIF87a", b"GIF89a"]) && header.len() >= 10 {
        let width = u16::from_le_bytes([header[6], header[7]]);
        let height = u16::from_le_bytes([header[8], header[9]]);
        return width > 0 && height > 0 && u32::from(width) * u32::from(height) > 1;
    }
    metadata.len() > 256
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn boundary_allowed(text: &str, start: usize, absolute: bool) -> bool {
    match text[..start].chars().next_back() {
        None => true,
        Some(previous) if absolute => !is_word_char(previous),
        Some(previous) => !is_word_char(previous) && previous != '/',
    }
}

fn rewrite_path_candidates(text: &str, current_path: &str) -> (String, bool) {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    let mut changed = false;
    while search < text.len() {
        let Some(found) = GENERATED_PATH.find(&text[search..]) else {
            break;
        };
        let start = search + found.start();
        let end = search + found.end();
        let absolute = text[start..].starts_with('/');
        if !boundary_allowed(text, start, absolute) {
            search = text[start..]
                .char_indices()
                .nth(1)
                .map(|(offset, _)| start + offset)
                .unwrap_or(text.len());
            continue;
        }
        output.push_str(&text[cursor..start]);
        let candidate = &text[start..end];
        if path_is_usable(candidate, current_path) {
            output.push_str(candidate);
        } else {
            output.push_str(current_path);
            changed = true;
        }
        cursor = end;
        search = end;
    }
    output.push_str(&text[cursor..]);
    (output, changed)
}

fn rewrite_text(text: &str, current_path: &str) -> (String, bool) {
    let mut changed = false;
    let after_markdown = MARKDOWN_LINK
        .replace_all(text, |captures: &Captures<'_>| {
            let target = captures
                .name("target")
                .map(|m| m.as_str())
                .unwrap_or_default();
            let wrapped = target.starts_with('<') && target.ends_with('>');
            let unwrapped = if wrapped && target.len() >= 2 {
                &target[1..target.len() - 1]
            } else {
                target
            };
            if !unwrapped.contains("generated_images/") || path_is_usable(unwrapped, current_path) {
                return captures[0].to_owned();
            }
            changed = true;
            let replacement = if wrapped {
                format!("<{current_path}>")
            } else {
                current_path.to_owned()
            };
            format!(
                "{}{}{}",
                captures.get(1).map(|m| m.as_str()).unwrap_or_default(),
                replacement,
                captures.get(3).map(|m| m.as_str()).unwrap_or_default()
            )
        })
        .into_owned();
    if after_markdown.contains("generated_images/") {
        let (rewritten, path_changed) = rewrite_path_candidates(&after_markdown, current_path);
        if path_changed {
            return (rewritten, true);
        }
    }
    (after_markdown, changed)
}

fn walk_rewrite(node: &mut Value, current_path: &str, changed: &mut bool) {
    match node {
        Value::Object(object) => {
            for nested in object.values_mut() {
                if let Value::String(text) = nested {
                    let (rewritten, text_changed) = rewrite_text(text, current_path);
                    if text_changed {
                        *text = rewritten;
                        *changed = true;
                    }
                } else {
                    walk_rewrite(nested, current_path, changed);
                }
            }
        }
        Value::Array(items) => {
            for nested in items {
                walk_rewrite(nested, current_path, changed);
            }
        }
        _ => {}
    }
}

/// Point assistant-visible generated-image links at the current result.
pub(super) fn rewrite_generated_image_references(
    value: &mut Value,
    saved_paths: &[String],
) -> bool {
    let Some(current_path) = saved_paths.last() else {
        return false;
    };
    let mut changed = false;
    walk_rewrite(value, current_path, &mut changed);
    changed
}

fn path_matches(text: &str) -> Vec<&str> {
    let mut matches = Vec::new();
    for found in GENERATED_PATH.find_iter(text) {
        let start = found.start();
        let absolute = text[start..].starts_with('/');
        if boundary_allowed(text, start, absolute) {
            matches.push(found.as_str());
        }
    }
    matches
}

fn payload_walk_has_reference(node: &Value, current_key: &Path) -> bool {
    match node {
        Value::String(text) => path_matches(text).iter().any(|candidate| {
            let candidate = candidate.strip_prefix("file://").unwrap_or(candidate);
            absolute_key(candidate) == *current_key
        }),
        Value::Object(object) => object.iter().any(|(key, nested)| {
            !matches!(key.as_str(), "saved_path" | "result" | "id" | "call_id")
                && payload_walk_has_reference(nested, current_key)
        }),
        Value::Array(items) => items
            .iter()
            .any(|nested| payload_walk_has_reference(nested, current_key)),
        _ => false,
    }
}

pub(super) fn payload_has_current_reference(value: &Value, saved_paths: &[String]) -> bool {
    let Some(current_path) = saved_paths.last() else {
        return false;
    };
    payload_walk_has_reference(value, &absolute_key(current_path))
}

/// Append the generated-image markdown link to an assistant message item.
pub(super) fn append_reference_to_message(item: &mut Value, saved_path: &str) -> bool {
    if item.get("type").and_then(Value::as_str) != Some("message") {
        return false;
    }
    match item.get("role") {
        None => {}
        Some(Value::String(role)) if role == "assistant" => {}
        _ => return false,
    }
    let link = format!("![Generated image]({saved_path})");
    let Some(content) = item.get_mut("content") else {
        return false;
    };
    match content {
        Value::Array(parts) => {
            for part in parts.iter_mut().rev() {
                if part.get("type").and_then(Value::as_str) != Some("output_text") {
                    continue;
                }
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    let updated = format!("{}\n\n{}", text.trim_end(), link);
                    part["text"] = Value::String(updated);
                    return true;
                }
            }
            parts.push(json!({"type": "output_text", "text": link}));
            true
        }
        Value::String(text) => {
            let updated = format!("{}\n\n{}", text.trim_end(), link);
            *text = updated;
            true
        }
        _ => false,
    }
}

/// Add a reference to terminal payloads that do not already name the image.
pub(super) fn append_reference_to_terminal_payload(
    payload: &mut Value,
    saved_paths: &[String],
) -> bool {
    if saved_paths.is_empty() || payload_has_current_reference(payload, saved_paths) {
        return false;
    }
    let saved_path = &saved_paths[saved_paths.len() - 1];
    let Some(event_type) = payload
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return false;
    };
    match event_type.as_str() {
        "response.output_item.done" => payload
            .get_mut("item")
            .is_some_and(|item| append_reference_to_message(item, saved_path)),
        "response.completed" => {
            if let Some(response) = payload.get_mut("response").and_then(Value::as_object_mut) {
                if let Some(output) = response.get_mut("output").and_then(Value::as_array_mut) {
                    for item in output.iter_mut().rev() {
                        if append_reference_to_message(item, saved_path) {
                            return true;
                        }
                    }
                }
                if let Some(Value::String(output_text)) = response.get_mut("output_text") {
                    *output_text = format!(
                        "{}\n\n![Generated image]({saved_path})",
                        output_text.trim_end()
                    );
                    return true;
                }
            }
            false
        }
        "message" if payload.get("role").and_then(Value::as_str) == Some("assistant") => {
            append_reference_to_message(payload, saved_path)
        }
        _ => false,
    }
}

fn default_codex_home() -> PathBuf {
    if let Ok(configured) = std::env::var("CODEX_HOME") {
        let trimmed = configured.trim();
        if !trimmed.is_empty() {
            return expand_home(trimmed);
        }
    }
    std::env::var("HOME")
        .map(|home| PathBuf::from(home).join(".codex"))
        .unwrap_or_else(|_| PathBuf::from(".codex"))
}

fn materialize_result_in_home(
    item: &Value,
    request_data: Option<&Value>,
    codex_home: &Path,
) -> Option<PathBuf> {
    let result = item.get("result")?;
    let image_bytes = result_bytes(result)?;
    if !result_is_valid_bytes(&image_bytes) {
        return None;
    }
    let extension = result_extension_bytes(&image_bytes)?;
    let output_dir = codex_home
        .join("generated_images")
        .join(session_component(request_data));
    let output_path = output_dir.join(format!("{}.{}", call_identifier(item), extension));
    fs::create_dir_all(&output_dir).ok()?;
    let same = match fs::read(&output_path) {
        Ok(existing) => existing == image_bytes,
        Err(_) => false,
    };
    if !same {
        fs::write(&output_path, &image_bytes).ok()?;
    }
    Some(output_path)
}

/// Persist a valid image result under CODEX_HOME/generated_images.
pub(super) fn materialize_result(item: &Value, request_data: Option<&Value>) -> Option<PathBuf> {
    materialize_result_in_home(item, request_data, &default_codex_home())
}

fn walk_attach(
    value: &mut Value,
    request_data: Option<&Value>,
    discovered_paths: &mut Vec<String>,
    changed: &mut bool,
) {
    let is_image_call = value.get("type").and_then(Value::as_str) == Some("image_generation_call");
    if is_image_call && let Some(output_path) = materialize_result(value, request_data) {
        let path_text = output_path.to_string_lossy().into_owned();
        if value.get("saved_path").and_then(Value::as_str) != Some(path_text.as_str()) {
            value["saved_path"] = Value::String(path_text.clone());
            *changed = true;
        }
        if !discovered_paths.contains(&path_text) {
            discovered_paths.push(path_text);
        }
    }
    match value {
        Value::Object(object) => {
            for nested in object.values_mut() {
                walk_attach(nested, request_data, discovered_paths, changed);
            }
        }
        Value::Array(items) => {
            for nested in items {
                walk_attach(nested, request_data, discovered_paths, changed);
            }
        }
        _ => {}
    }
}

/// Materialize image call results and attach their saved paths in place.
pub(super) fn attach_paths_to_payload(
    payload: &mut Value,
    request_data: Option<&Value>,
    saved_paths: Option<&mut Vec<String>>,
) -> bool {
    let mut changed = false;
    let mut discovered_paths = Vec::new();
    walk_attach(payload, request_data, &mut discovered_paths, &mut changed);
    let active_paths = if let Some(saved_paths) = saved_paths {
        for path in &discovered_paths {
            if !saved_paths.contains(path) {
                saved_paths.push(path.clone());
            }
        }
        saved_paths.clone()
    } else {
        discovered_paths
    };
    if active_paths.is_empty() {
        return changed;
    }
    if rewrite_generated_image_references(payload, &active_paths) {
        changed = true;
    }
    if append_reference_to_terminal_payload(payload, &active_paths) {
        changed = true;
    }
    changed
}

/// The opening frame a completed image item never stated.
pub(super) fn item_opening_event(
    payload: &Value,
    opened_item_ids: Option<&mut HashSet<String>>,
) -> Option<Value> {
    if payload.get("type").and_then(Value::as_str) != Some("response.output_item.done") {
        return None;
    }
    let item = payload.get("item")?;
    if item.get("type").and_then(Value::as_str) != Some("image_generation_call") {
        return None;
    }
    if !item.get("result").is_some_and(result_is_present) {
        return None;
    }
    if let Some(opened) = opened_item_ids {
        let item_id = call_identifier(item);
        if opened.contains(&item_id) || opened.len() >= OPENED_ITEM_LIMIT {
            return None;
        }
        opened.insert(item_id);
    }
    let mut opening_item = item.clone();
    if let Some(object) = opening_item.as_object_mut() {
        object.insert("status".to_owned(), Value::String("in_progress".to_owned()));
        object.remove("result");
        object.remove("saved_path");
    }
    let mut opening = serde_json::Map::new();
    opening.insert(
        "type".to_owned(),
        Value::String("response.output_item.added".to_owned()),
    );
    opening.insert("item".to_owned(), opening_item);
    for key in ["output_index", "sequence_number", "model"] {
        if let Some(value) = payload.get(key) {
            opening.insert(key.to_owned(), value.clone());
        }
    }
    Some(Value::Object(opening))
}

/// Normalize image output status once its result payload is present.
pub(super) fn normalize_image_generation_result_status(value: &mut Value) -> bool {
    match value {
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= normalize_image_generation_result_status(item);
            }
            changed
        }
        Value::Object(object) => {
            let mut changed = false;
            let is_image_call =
                object.get("type").and_then(Value::as_str) == Some("image_generation_call");
            let valid_result = object.get("result").is_some_and(result_is_valid);
            let status = object
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if is_image_call
                && valid_result
                && matches!(status.as_str(), "generating" | "in_progress")
            {
                object.insert("status".to_owned(), Value::String("completed".to_owned()));
                changed = true;
            }
            for nested in object.values_mut() {
                changed |= normalize_image_generation_result_status(nested);
            }
            changed
        }
        _ => false,
    }
}

fn sse_payloads(text: &str) -> Vec<Value> {
    let mut payloads = Vec::new();
    for line in text.lines() {
        if !line.starts_with("data:") {
            continue;
        }
        let payload_text = line
            .split_once(':')
            .map(|(_, rest)| rest)
            .unwrap_or("")
            .trim();
        if payload_text == "[DONE]" {
            continue;
        }
        if let Ok(payload) = serde_json::from_str::<Value>(payload_text)
            && payload.is_object()
        {
            payloads.push(payload);
        }
    }
    payloads
}

pub(super) fn response_has_image_generation_result(response: &Value) -> bool {
    match response {
        Value::String(text) => sse_payloads(text)
            .iter()
            .any(response_has_image_generation_result),
        Value::Array(items) => items.iter().any(response_has_image_generation_result),
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("image_generation_call")
                && object.get("result").is_some_and(result_is_valid)
            {
                return true;
            }
            object.values().any(response_has_image_generation_result)
        }
        _ => false,
    }
}

fn response_types_contain(value: &Value, needle: &str) -> bool {
    match value {
        Value::Array(items) => items
            .iter()
            .any(|item| response_types_contain(item, needle)),
        Value::Object(object) => {
            if object
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.contains(needle))
            {
                return true;
            }
            object
                .values()
                .any(|nested| response_types_contain(nested, needle))
        }
        _ => false,
    }
}

pub(super) fn response_has_image_generation_activity(response: &Value) -> bool {
    match response {
        Value::String(text) => sse_payloads(text)
            .iter()
            .any(response_has_image_generation_activity),
        _ => response_types_contain(response, "image_generation_call"),
    }
}

fn collect_response_text(value: &Value, chunks: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            let fragments: Vec<String> = items
                .iter()
                .filter_map(stream_text_frame)
                .filter(|text| !text.is_empty())
                .collect();
            if !fragments.is_empty() {
                chunks.push(fragments.concat());
                return;
            }
            for item in items {
                collect_response_text(item, chunks);
            }
        }
        Value::Object(object) => {
            if let Some(text) = stream_text_frame(value) {
                if !text.is_empty() {
                    chunks.push(text);
                }
                return;
            }
            for key in ["output_text", "text", "content", "delta"] {
                if let Some(Value::String(text)) = object.get(key) {
                    chunks.push(text.clone());
                }
            }
            for nested in object.values() {
                collect_response_text(nested, chunks);
            }
        }
        _ => {}
    }
}

fn stream_text_frame(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    let kind = object.get("type")?.as_str()?;
    if !matches!(
        kind,
        "response.output_text.delta"
            | "response.output_text.done"
            | "response.refusal.delta"
            | "response.refusal.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
    ) {
        return None;
    }
    object
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| object.get("delta").and_then(Value::as_str))
        .map(str::to_owned)
}

fn response_text(response: &Value) -> String {
    let mut chunks = Vec::new();
    collect_response_text(response, &mut chunks);
    chunks.join("\n").to_ascii_lowercase()
}

/// The visible text one delivered Responses stream event states, for the
/// streaming image-generation gate (original ``_response_text``).
pub(super) fn response_text_for_stream_gate(value: &Value) -> String {
    response_text(value)
}

pub(super) fn response_is_image_generation_unavailable_refusal(response: &Value) -> bool {
    if response_has_image_generation_result(response) {
        return false;
    }
    let text = response_text(response);
    if text.is_empty() {
        return false;
    }
    let normalized = text.replace('`', "").replace('’', "'").replace('‘', "'");
    let compact: String = normalized.replace('\'', "").split_whitespace().collect();
    let mentions = text.contains("image_generation")
        || text.contains("image generation")
        || text.contains("image_gen")
        || text.contains("imagegen")
        || compact.contains("image_generation")
        || compact.contains("imagegeneration")
        || compact.contains("image_gen")
        || compact.contains("imagegen");
    if !mentions {
        return false;
    }
    text.contains("not available")
        || text.contains("isn't available")
        || text.contains("is not available")
        || text.contains("not directly available")
        || text.contains("not directly exposed")
        || compact.contains("notavailable")
        || compact.contains("isntavailable")
        || compact.contains("isnotavailable")
        || text.contains("don't have access")
        || text.contains("don’t have access")
        || text.contains("t have access")
        || text.contains("do not have access")
        || text.contains("no access")
        || compact.contains("donthaveaccess")
        || compact.contains("nothaveaccess")
        || compact.contains("noaccess")
        || text.contains("can't complete")
        || text.contains("cannot complete")
        || compact.contains("cantcomplete")
        || compact.contains("cannotcomplete")
        || (text.contains("no ") && text.contains("tool"))
        || (text.contains("没有")
            && (text.contains("工具") || text.contains("可用") || text.contains("调用")))
        || (compact.contains("没有")
            && (compact.contains("工具") || compact.contains("可用") || compact.contains("调用")))
        || (text.contains("无可用") && text.contains("工具"))
        || (compact.contains("无可用") && compact.contains("工具"))
        || (text.contains("不可用") && text.contains("工具"))
        || (compact.contains("不可用") && compact.contains("工具"))
        || (text.contains("无法生成") && text.contains("工具"))
        || (compact.contains("无法生成") && compact.contains("工具"))
        || compact.contains("imagegen_tool_unavailable")
        || compact.contains("image_generation_tool_unavailable")
        || compact.contains("builtin_imagegen_tool_unavailable")
        || (compact.contains("imagegen_result") && compact.contains("status=fail"))
        || (compact.contains("imagegen_result") && compact.contains("status:fail"))
        || (compact.contains("imagegen") && compact.contains("tool_unavailable"))
        || (compact.contains("imagegen") && compact.contains("toolunavailable"))
}

pub(super) fn response_is_image_generation_policy_refusal(response: &Value) -> bool {
    if response_has_image_generation_result(response) {
        return false;
    }
    let text = response_text(response);
    if text.is_empty() {
        return false;
    }
    const MARKERS: &[&str] = &[
        "content_policy",
        "content policy",
        "content-policy",
        "contentpolicy",
        "policy_violation",
        "policy violation",
        "safety policy",
        "safety violation",
        "violates our policy",
        "violates the policy",
        "blocked by safety",
        "blocked due to safety",
        "unsafe prompt",
        "unsafe content",
        "disallowed content",
        "disallowed prompt",
        "high risk",
        "high-risk request",
        "违反政策",
        "安全策略",
        "不符合政策",
    ];
    MARKERS.iter().any(|marker| text.contains(marker))
}

pub(super) fn response_should_trigger_image_generation_fallback(response: &Value) -> bool {
    !response_has_image_generation_result(response)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ImageGenerationResponseDecision {
    Continue,
    ForcedProbe,
    Rejected,
}

/// The non-stream response side of the original post-success hook: a real
/// result or a policy refusal is returned as-is; a forced-tool answer (or a
/// failed forced probe) rejects the route; anything else asks for the
/// one-shot forced probe.
pub(super) fn image_generation_response_decision(
    request: &Value,
    response: &Value,
    probe_attempted: bool,
) -> ImageGenerationResponseDecision {
    if !super::capability_state::request_has_image_generation_tool(request)
        || response_has_image_generation_result(response)
        || response_is_image_generation_policy_refusal(response)
    {
        return ImageGenerationResponseDecision::Continue;
    }
    if probe_attempted || request_forces_image_generation_tool(request) {
        ImageGenerationResponseDecision::Rejected
    } else {
        ImageGenerationResponseDecision::ForcedProbe
    }
}

pub(super) fn request_forces_image_generation_tool(request: &Value) -> bool {
    match request.get("tool_choice") {
        Some(Value::String(choice)) => choice == "image_generation",
        Some(Value::Object(choice)) => {
            choice.get("type").and_then(Value::as_str) == Some("image_generation")
        }
        _ => false,
    }
}

/// Original ``_request_already_attempted_streaming_fallback``: a forced
/// probe stream carries the fallback marker and must not re-enter the gate.
pub(super) fn request_already_attempted_streaming_fallback(request: &Value) -> bool {
    ["litellm_metadata", "metadata"].iter().any(|key| {
        request
            .get(*key)
            .and_then(Value::as_object)
            .and_then(|metadata| metadata.get(STREAM_FALLBACK_METADATA_KEY))
            == Some(&Value::Bool(true))
    })
}

fn image_generation_tool_enabled_value(value: Option<&str>) -> bool {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    !matches!(
        value.to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no" | "disabled"
    )
}

/// Original ``_image_generation_tool_enabled``: the settings/env value is
/// truthy unless it names one of the explicit false spellings; an absent or
/// empty value keeps the default (enabled).
pub(super) fn image_generation_tool_enabled(app: &crate::Shared) -> bool {
    let environment = std::env::var(IMAGE_GENERATION_GUIDANCE_ENABLED_KEY).ok();
    if environment
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return image_generation_tool_enabled_value(environment.as_deref());
    }
    image_generation_tool_enabled_value(
        app.settings
            .get(IMAGE_GENERATION_GUIDANCE_ENABLED_KEY)
            .as_deref(),
    )
}

/// Original ``_image_generation_models``: public route names whose deployment
/// model ids (or own name) the context registry states as image generators.
pub(super) fn image_generation_models(
    app: &crate::Shared,
    cfg: &crate::config::Config,
) -> Vec<String> {
    let mut metadata = crate::model_contexts::ListingMetadata::new(&cfg.doc, Some(&app.file));
    metadata.image_generation_models()
}

/// Original ``_image_generation_tool_unavailable_message``: when image tools
/// are enabled and some image model is configured, point at the images API.
pub(super) fn image_generation_tool_unavailable_message(
    app: &crate::Shared,
    cfg: &crate::config::Config,
) -> String {
    image_generation_tool_unavailable_message_for(
        image_generation_tool_enabled(app),
        !image_generation_models(app, cfg).is_empty(),
    )
}

fn image_generation_tool_unavailable_message_for(enabled: bool, has_models: bool) -> String {
    let message = "All configured deployments for this model rejected the image_generation tool.";
    if enabled && has_models {
        format!(
            "{message} Use /v1/images/generations for new images or /v1/images/edits for edits."
        )
    } else {
        message.to_owned()
    }
}

pub(super) fn request_image_generation_tool_fallback_attempts(request: &Value) -> i64 {
    let mut max_attempts = 0;
    for key in ["litellm_metadata", "metadata"] {
        let Some(metadata) = request.get(key).and_then(Value::as_object) else {
            continue;
        };
        let value = metadata.get(FALLBACK_ATTEMPTS_METADATA_KEY);
        match value {
            Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
                if let Some(number) = number.as_i64() {
                    max_attempts = max_attempts.max(number);
                }
            }
            Some(Value::String(text)) => {
                if let Ok(number) = text.trim().parse::<i64>() {
                    max_attempts = max_attempts.max(number);
                }
            }
            _ => {}
        }
    }
    max_attempts
}

pub(super) fn with_incremented_image_generation_tool_fallback_attempts(request: &mut Value) -> i64 {
    let attempts = request_image_generation_tool_fallback_attempts(request) + 1;
    let Some(object) = request.as_object_mut() else {
        return attempts;
    };
    let mut metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    metadata.insert(
        FALLBACK_ATTEMPTS_METADATA_KEY.to_owned(),
        Value::Number(attempts.into()),
    );
    object.insert("litellm_metadata".to_owned(), Value::Object(metadata));
    attempts
}

fn request_model_info(request: &Value) -> Option<&Value> {
    if request.get("model_info").is_some_and(Value::is_object) {
        return request.get("model_info");
    }
    for key in ["litellm_metadata", "metadata"] {
        if request
            .get(key)
            .and_then(|value| value.get("model_info"))
            .is_some_and(Value::is_object)
        {
            return request.get(key)?.get("model_info");
        }
    }
    request
        .get("litellm_params")
        .and_then(|params| params.get("model_info"))
        .filter(|value| value.is_object())
}

fn deployment_id_from_request(request: &Value) -> Option<String> {
    let id = request_model_info(request)?.get("id")?.as_str()?.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

fn number_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn deployment_order_from_request(request: &Value) -> Option<f64> {
    if let Some(order) = request.get("order").and_then(number_value) {
        return Some(order);
    }
    request_model_info(request)?
        .get("order")
        .and_then(number_value)
}

fn excluded_deployment_ids_from_request(request: &Value) -> Vec<String> {
    request
        .get("_excluded_deployment_ids")
        .and_then(Value::as_array)
        .or_else(|| {
            request
                .get("litellm_metadata")
                .and_then(|metadata| metadata.get("excluded_deployment_ids"))
                .and_then(Value::as_array)
        })
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn request_allows_upstream_metadata(request: &Value) -> bool {
    [
        "forward_metadata_to_upstream",
        "pass_through_metadata",
        "supports_request_metadata",
    ]
    .iter()
    .any(|flag| {
        request_model_info(request).and_then(|info| info.get(*flag)) == Some(&Value::Bool(true))
    })
}

/// Original ``_build_forced_image_generation_payload``: the one-shot retry
/// payload for a Responses request whose answer did not carry an image.
pub(super) fn build_forced_image_generation_payload(
    request_data: &mut Value,
    stream: bool,
) -> Option<Value> {
    let mut payload = serde_json::Map::new();
    for key in FORCED_PAYLOAD_KEYS {
        let Some(value) = request_data.get(*key) else {
            continue;
        };
        if !value.is_null() {
            payload.insert((*key).to_owned(), value.clone());
        }
    }
    if payload
        .get("model")
        .and_then(Value::as_str)
        .is_none_or(|model| model.trim().is_empty())
        || !super::capability_state::request_has_image_generation_tool(&Value::Object(
            payload.clone(),
        ))
    {
        return None;
    }

    let attempts = with_incremented_image_generation_tool_fallback_attempts(request_data);
    let mut merged = request_data
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(metadata) = request_data.get("metadata").and_then(Value::as_object) {
        for (key, value) in metadata {
            merged.insert(key.clone(), value.clone());
        }
        if request_allows_upstream_metadata(request_data) {
            payload.insert("metadata".into(), Value::Object(metadata.clone()));
        }
    }
    merged.insert(STREAM_FALLBACK_METADATA_KEY.into(), Value::Bool(true));
    merged.insert(FALLBACK_ATTEMPTS_METADATA_KEY.into(), attempts.into());
    payload.insert("litellm_metadata".into(), Value::Object(merged));
    payload.insert("stream".into(), Value::Bool(stream));
    payload.insert("tool_choice".into(), json!({"type": "image_generation"}));

    let excluded = excluded_deployment_ids_from_request(request_data);
    if let Some(selected) = deployment_id_from_request(request_data)
        && !excluded.contains(&selected)
    {
        payload.insert(
            VERIFIED_FALLBACK_DEPLOYMENT_IDS_KEY.into(),
            json!([selected]),
        );
        if let Some(order) = deployment_order_from_request(request_data) {
            payload.insert("_target_order".into(), json!(order));
        }
    }
    Some(Value::Object(payload))
}

/// Original ``_image_generation_tool_runtime_fallback_exception``: a marker
/// that the route failed the runtime image-generation probe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ImageGenerationRuntimeFallback {
    pub capability_unsupported: bool,
}

pub(super) fn image_generation_tool_runtime_fallback_exception(
    capability_unsupported: bool,
) -> ImageGenerationRuntimeFallback {
    ImageGenerationRuntimeFallback {
        capability_unsupported,
    }
}

const IMAGE_GENERATION_TOOL_UNSUPPORTED_METADATA_KEY: &str =
    "image_generation_tool_unsupported_deployment_ids";
pub(super) const IMAGE_GENERATION_TOOL_ALL_UNSUPPORTED_METADATA_KEY: &str =
    "image_generation_tool_all_deployments_unsupported";
const IMAGE_GENERATION_TOOL_EXHAUSTED_TTL_SECONDS: f64 = 900.0;

fn exhaustion_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn image_generation_exhausted_requests() -> &'static Mutex<HashMap<String, f64>> {
    static REQUESTS: OnceLock<Mutex<HashMap<String, f64>>> = OnceLock::new();
    REQUESTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Original `_litellm_call_id`: one deployment call's id, read from the
/// top-level request or its nested LiteLLM metadata containers.
pub(super) fn litellm_call_id(request: &Value) -> Option<String> {
    let mut containers = vec![request];
    for key in ["litellm_params", "litellm_metadata", "metadata"] {
        if let Some(nested) = request.get(key).filter(|value| value.is_object()) {
            containers.push(nested);
            for inner in ["litellm_metadata", "metadata"] {
                if let Some(deeper) = nested.get(inner).filter(|value| value.is_object()) {
                    containers.push(deeper);
                }
            }
        }
    }
    for container in containers {
        if let Some(value) = container
            .get("litellm_call_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_owned());
        }
    }
    None
}

fn image_generation_exhausted_request_ids(request: &Value) -> Vec<String> {
    [
        super::context_window::request_id(request),
        litellm_call_id(request),
    ]
    .into_iter()
    .flatten()
    .map(|value| value.trim().to_owned())
    .filter(|value| !value.is_empty())
    .collect()
}

/// Original `_mark_image_generation_all_deployments_unsupported`: record both
/// the trace request id and the LiteLLM call id for 15 minutes, and carry the
/// verdict in request metadata.
pub(super) fn mark_image_generation_all_deployments_unsupported(request: &mut Value) {
    let now = exhaustion_now();
    let ids = image_generation_exhausted_request_ids(request);
    let mut states = image_generation_exhausted_requests()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for id in ids {
        states.insert(id, now);
    }
    let cutoff = now - IMAGE_GENERATION_TOOL_EXHAUSTED_TTL_SECONDS;
    states.retain(|_, observed| *observed >= cutoff);
    drop(states);
    if let Some(object) = request.as_object_mut() {
        let mut metadata = object
            .get("litellm_metadata")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        metadata.insert(
            IMAGE_GENERATION_TOOL_ALL_UNSUPPORTED_METADATA_KEY.to_owned(),
            Value::Bool(true),
        );
        object.insert("litellm_metadata".to_owned(), Value::Object(metadata));
    }
}

fn image_generation_metadata_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// Original `_mark_image_generation_tool_exhaustion`: when every configured
/// deployment of the group is already recorded as refusing the tool, carry
/// the exhausted verdict onto the request that is about to fail.
pub(super) fn mark_image_generation_tool_exhaustion(
    app: &crate::Shared,
    cfg: &crate::config::Config,
    model: &str,
    request: &mut Value,
) -> bool {
    let metadata = request
        .get("metadata")
        .and_then(Value::as_object)
        .or_else(|| request.get("litellm_metadata").and_then(Value::as_object));
    let model_group = metadata
        .and_then(|metadata| {
            ["original_model_group", "model_group"]
                .into_iter()
                .find_map(|key| {
                    metadata
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                })
        })
        .unwrap_or(model);
    if !super::capability_state::image_generation_tool_all_deployments_unsupported(
        app,
        cfg,
        model_group,
        request,
    ) {
        return false;
    }
    mark_image_generation_all_deployments_unsupported(request);
    true
}

/// The metadata half of original `image_tool_exhausted` in
/// `_yield_streaming_error_fallback_or_raise`.
pub(super) fn image_generation_tool_all_unsupported_marked(request: &Value) -> bool {
    request
        .get("litellm_metadata")
        .and_then(|metadata| metadata.get(IMAGE_GENERATION_TOOL_ALL_UNSUPPORTED_METADATA_KEY))
        .is_some_and(image_generation_metadata_truthy)
}

/// Original `_image_generation_tool_exhausted_for_request`: whether either of
/// this request's ids was marked in the last 15 minutes.
pub(super) fn image_generation_tool_exhausted_for_request(request: &Value) -> bool {
    let ids = image_generation_exhausted_request_ids(request);
    if ids.is_empty() {
        return false;
    }
    let now = exhaustion_now();
    let mut states = image_generation_exhausted_requests()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let cutoff = now - IMAGE_GENERATION_TOOL_EXHAUSTED_TTL_SECONDS;
    states.retain(|_, observed| *observed >= cutoff);
    ids.iter().any(|id| states.contains_key(id))
}

/// Original `_image_generation_tool_unsupported_metadata_keys`.
pub(super) fn image_generation_tool_unsupported_metadata_keys(request: &Value) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for metadata_key in ["litellm_metadata", "metadata"] {
        let Some(metadata) = request.get(metadata_key).and_then(Value::as_object) else {
            continue;
        };
        match metadata.get(IMAGE_GENERATION_TOOL_UNSUPPORTED_METADATA_KEY) {
            Some(Value::String(text)) => {
                let text = text.trim();
                if !text.is_empty() {
                    keys.insert(text.to_owned());
                }
            }
            Some(Value::Array(items)) => {
                for item in items {
                    if let Some(text) = item.as_str().map(str::trim).filter(|text| !text.is_empty())
                    {
                        keys.insert(text.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    keys
}

/// The metadata half of original `_record_image_generation_tool_unsupported`:
/// this request remembers every deployment that already refused the tool.
pub(super) fn remember_image_generation_tool_unsupported_metadata(request: &mut Value, key: &str) {
    let key = key.trim();
    if key.is_empty() {
        return;
    }
    let mut keys = image_generation_tool_unsupported_metadata_keys(request);
    keys.insert(key.to_owned());
    let Some(object) = request.as_object_mut() else {
        return;
    };
    let mut metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    metadata.insert(
        IMAGE_GENERATION_TOOL_UNSUPPORTED_METADATA_KEY.to_owned(),
        Value::Array(keys.into_iter().map(Value::String).collect()),
    );
    object.insert("litellm_metadata".to_owned(), Value::Object(metadata));
}

fn request_source_contains_codex_evidence(source: &Value) -> bool {
    if let Some(headers) = source
        .get("headers")
        .or_else(|| source.get("request_headers"))
        && let Some(headers) = headers.as_object()
    {
        for (key, value) in headers {
            let key = key.to_ascii_lowercase();
            if matches!(
                key.as_str(),
                "x-codex-turn-metadata"
                    | "x-codex-window-id"
                    | "x-codex-beta-features"
                    | "x-codex-installation-id"
            ) && value.as_str().is_some_and(|text| !text.trim().is_empty())
            {
                return true;
            }
            if (key == "originator" || key == "user-agent")
                && value
                    .as_str()
                    .is_some_and(|text| text.to_ascii_lowercase().contains("codex"))
            {
                return true;
            }
        }
    }
    source.as_object().is_some_and(|object| {
        object.iter().any(|(key, value)| {
            key.to_ascii_lowercase().starts_with("x-codex-")
                && value.as_str().is_some_and(|text| !text.trim().is_empty())
        })
    })
}

fn request_has_codex_client_evidence(request: &Value) -> bool {
    if let Some(input) = request.get("input").and_then(Value::as_array) {
        for item in input {
            if item.get("type").and_then(Value::as_str) != Some("additional_tools") {
                break;
            }
            if item
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| {
                    tools.iter().any(|tool| {
                        tool.get("type").and_then(Value::as_str) == Some("namespace")
                            && tool.get("name").and_then(Value::as_str) == Some("functions")
                    })
                })
            {
                return true;
            }
        }
    }
    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        let mut names = HashSet::new();
        for tool in tools {
            if tool.get("type").and_then(Value::as_str) == Some("namespace")
                && let Some(name) = tool.get("name").and_then(Value::as_str)
            {
                names.insert(name);
            }
        }
        if names.contains("functions") && names.contains("collaboration") {
            return true;
        }
    }
    for key in ["client_metadata", "litellm_metadata", "metadata"] {
        if let Some(metadata) = request.get(key)
            && request_source_contains_codex_evidence(metadata)
        {
            return true;
        }
    }
    false
}

fn attach_paths_allowed(request: &Value) -> bool {
    if session_component(Some(request)) != "unknown-session" {
        return true;
    }
    request_has_codex_client_evidence(request)
}

/// Parse the response payload from a decoded chunk or an SSE text block.
pub(super) fn stream_chunk_payload(chunk: &Value) -> Option<Value> {
    match chunk {
        Value::Object(_) => Some(chunk.clone()),
        Value::String(text) => {
            let data_lines: Vec<&str> = text
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim)
                .collect();
            let payload_text = if data_lines.is_empty() {
                text.trim().to_owned()
            } else {
                data_lines.join("\n")
            };
            if payload_text.is_empty() || payload_text == "[DONE]" {
                return None;
            }
            serde_json::from_str::<Value>(&payload_text)
                .ok()
                .filter(Value::is_object)
        }
        _ => None,
    }
}

/// Return a string chunk carrying the mutated response payload.
pub(super) fn stream_chunk_with_payload(chunk: &Value, payload: &Value) -> Value {
    match chunk {
        Value::Object(_) => payload.clone(),
        Value::String(text) => {
            if !text.lines().any(|line| line.starts_with("data:")) {
                return Value::String(serde_json::to_string(payload).unwrap_or_default());
            }
            let encoded = serde_json::to_string(payload).unwrap_or_default();
            let mut replaced = false;
            let mut updated = String::new();
            for line in text.split_inclusive('\n') {
                if line.starts_with("data:") && !replaced {
                    let newline = if line.ends_with("\r\n") {
                        "\r\n"
                    } else if line.ends_with('\n') {
                        "\n"
                    } else {
                        ""
                    };
                    updated.push_str(&format!("data: {encoded}{newline}"));
                    replaced = true;
                } else {
                    updated.push_str(line);
                }
            }
            if replaced {
                Value::String(updated)
            } else {
                chunk.clone()
            }
        }
        _ => chunk.clone(),
    }
}

/// Transform one SSE text block, restoring opening frames and attaching paths.
pub(super) fn stream_text_chunk_for_delivery(
    text: &str,
    request_data: Option<&Value>,
    saved_paths: &mut Vec<String>,
    opened_item_ids: &mut HashSet<String>,
    attach_paths: bool,
) -> String {
    let mut saw_data_line = false;
    let mut changed = false;
    let mut updated_lines: Vec<String> = Vec::new();
    for line in text.split_inclusive('\n') {
        if !line.starts_with("data:") {
            updated_lines.push(line.to_owned());
            continue;
        }
        saw_data_line = true;
        let payload_text = line
            .split_once(':')
            .map(|(_, rest)| rest)
            .unwrap_or("")
            .trim();
        if payload_text == "[DONE]" {
            updated_lines.push(line.to_owned());
            continue;
        }
        let Ok(mut payload) = serde_json::from_str::<Value>(payload_text) else {
            updated_lines.push(line.to_owned());
            continue;
        };
        if !payload.is_object() {
            updated_lines.push(line.to_owned());
            continue;
        }
        let opening_event = item_opening_event(&payload, Some(opened_item_ids));
        let paths_changed =
            attach_paths && attach_paths_to_payload(&mut payload, request_data, Some(saved_paths));
        if opening_event.is_none() && !paths_changed {
            updated_lines.push(line.to_owned());
            continue;
        }
        let newline = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        if let Some(opening_event) = opening_event {
            updated_lines.push(format!(
                "data: {}{newline}",
                serde_json::to_string(&opening_event).unwrap_or_default()
            ));
        }
        updated_lines.push(format!(
            "data: {}{newline}",
            serde_json::to_string(&payload).unwrap_or_default()
        ));
        changed = true;
    }
    if saw_data_line {
        if changed {
            updated_lines.concat()
        } else {
            text.to_owned()
        }
    } else {
        let Ok(mut payload) = serde_json::from_str::<Value>(text.trim()) else {
            return text.to_owned();
        };
        if !payload.is_object() {
            return text.to_owned();
        }
        let opening_event = item_opening_event(&payload, Some(opened_item_ids));
        let paths_changed =
            attach_paths && attach_paths_to_payload(&mut payload, request_data, Some(saved_paths));
        if opening_event.is_none() && !paths_changed {
            return text.to_owned();
        }
        serde_json::to_string(&payload).unwrap_or_else(|_| text.to_owned())
    }
}

pub(super) fn response_has_image_generation_result_payload(response: &Value) -> bool {
    response_has_image_generation_result(response)
}

/// Per-response delivery state for image-generation payload rewriting.
pub(super) struct StreamState {
    request: Value,
    saved_paths: Vec<String>,
    opened_item_ids: HashSet<String>,
    attach_paths: bool,
}

impl StreamState {
    pub(super) fn new(request: &Value) -> Self {
        Self {
            request: request.clone(),
            saved_paths: Vec::new(),
            opened_item_ids: HashSet::new(),
            attach_paths: attach_paths_allowed(request),
        }
    }

    /// Transform one decoded Responses event into the events to deliver.
    pub(super) fn deliver(&mut self, value: Value) -> Vec<Value> {
        let mut payload = value;
        let paths_changed = self.attach_paths
            && attach_paths_to_payload(
                &mut payload,
                Some(&self.request),
                Some(&mut self.saved_paths),
            );
        let opening_event = item_opening_event(&payload, Some(&mut self.opened_item_ids));
        if opening_event.is_none() && !paths_changed {
            return vec![payload];
        }
        let mut delivered = Vec::with_capacity(if opening_event.is_some() { 2 } else { 1 });
        if let Some(opening_event) = opening_event {
            delivered.push(opening_event);
        }
        delivered.push(payload);
        delivered
    }
}

/// Transform a decoded chunk the way the Python delivery pass does.
pub(super) fn stream_chunks_for_delivery(
    value: Value,
    request: Option<&Value>,
    saved_paths: &mut Vec<String>,
    opened_item_ids: &mut HashSet<String>,
    attach_paths: bool,
) -> Vec<Value> {
    let mut payload = value;
    let paths_changed =
        attach_paths && attach_paths_to_payload(&mut payload, request, Some(saved_paths));
    let opening_event = item_opening_event(&payload, Some(opened_item_ids));
    if opening_event.is_none() && !paths_changed {
        return vec![payload];
    }
    let mut delivered = Vec::with_capacity(2);
    if let Some(opening_event) = opening_event {
        delivered.push(opening_event);
    }
    delivered.push(payload);
    delivered
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_IMAGE_RESULT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    fn png_bytes() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(VALID_IMAGE_RESULT)
            .unwrap()
    }

    #[test]
    fn result_validation_rejects_text_and_accepts_png() {
        assert!(!result_is_valid(&json!("base64-image")));
        assert!(result_is_valid(&json!(VALID_IMAGE_RESULT)));
        assert!(result_is_valid(&json!({"b64_json": VALID_IMAGE_RESULT})));
        assert!(result_is_valid(
            &json!({"data": format!("data:image/png;base64,{VALID_IMAGE_RESULT}")})
        ));
        assert!(!result_is_valid(&json!({"b64_json": "not an image"})));
        assert_eq!(result_extension(&json!(VALID_IMAGE_RESULT)), Some("png"));
    }

    #[test]
    fn result_bytes_accepts_data_urls_and_rejects_bad_base64() {
        let decoded = result_bytes(&json!(format!(
            "data:image/png;base64,{VALID_IMAGE_RESULT}"
        )))
        .unwrap();
        assert_eq!(decoded, png_bytes());
        assert!(result_bytes(&json!("data:image/png,notbase64")).is_none());
        assert!(result_bytes(&json!("%%%")).is_none());
    }

    #[test]
    fn session_component_finds_nested_session_metadata() {
        let request = json!({
            "client_metadata": {"headers": {"session-id": "thread-fixture"}},
            "input": "draw"
        });
        assert_eq!(session_component(Some(&request)), "thread-fixture");
        assert_eq!(session_component(None), "unknown-session");
        let request = json!({"metadata": {"conversation_id": "abc/def?"}});
        assert_eq!(session_component(Some(&request)), "abc-def");
    }

    #[test]
    fn materialize_result_writes_valid_png_under_the_session_directory() {
        let dir = tempfile::tempdir().unwrap();
        let request = json!({"client_metadata": {"headers": {"session-id": "thread-fixture"}}});
        let item = json!({
            "id": "ig_fixture",
            "type": "image_generation_call",
            "status": "completed",
            "result": VALID_IMAGE_RESULT
        });
        let path = materialize_result_in_home(&item, Some(&request), dir.path()).unwrap();
        assert_eq!(
            path,
            dir.path()
                .join("generated_images")
                .join("thread-fixture")
                .join("ig_fixture.png")
        );
        assert_eq!(fs::read(&path).unwrap(), png_bytes());
        assert!(
            materialize_result_in_home(
                &json!({"id":"x","type":"image_generation_call","result":"not-an-image"}),
                Some(&request),
                dir.path()
            )
            .is_none()
        );
    }

    #[test]
    fn opening_frame_is_restored_once_and_keeps_the_original_sequence() {
        let payload = json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "sequence_number": 7,
            "item": {
                "id": "ig_done_only",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }
        });
        let mut opened = HashSet::new();
        let opening = item_opening_event(&payload, Some(&mut opened)).unwrap();
        assert_eq!(opening["type"], "response.output_item.added");
        assert_eq!(opening["item"]["status"], "in_progress");
        assert!(opening["item"].get("result").is_none());
        assert_eq!(opening["sequence_number"], 7);
        assert!(item_opening_event(&payload, Some(&mut opened)).is_none());
    }

    #[test]
    fn opening_frame_is_restored_without_attach_paths() {
        let value = json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "ig_no_evidence",
                "type": "image_generation_call",
                "status": "completed",
                "result": VALID_IMAGE_RESULT,
            }
        });
        let mut paths = Vec::new();
        let mut opened = HashSet::new();
        let delivered = stream_chunks_for_delivery(value, None, &mut paths, &mut opened, false);
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0]["type"], "response.output_item.added");
        assert_eq!(delivered[0]["item"]["status"], "in_progress");
        assert!(delivered[1]["item"].get("saved_path").is_none());
        assert!(paths.is_empty());
    }

    #[test]
    fn invalid_result_does_not_change_status_or_payload() {
        let mut item = json!({
            "id": "ig_invalid",
            "type": "image_generation_call",
            "status": "generating",
            "result": "not-an-image"
        });
        let original = item.clone();
        let mut paths = Vec::new();
        let mut opened = HashSet::new();
        let delivered =
            stream_chunks_for_delivery(item.clone(), None, &mut paths, &mut opened, false);
        assert_eq!(delivered, vec![original.clone()]);
        assert!(!normalize_image_generation_result_status(&mut item));
        assert_eq!(item["status"], "generating");
    }

    #[test]
    fn normalize_result_status_completes_generating_items() {
        let mut item = json!({
            "type": "image_generation_call",
            "status": "generating",
            "result": VALID_IMAGE_RESULT
        });
        assert!(normalize_image_generation_result_status(&mut item));
        assert_eq!(item["status"], "completed");
    }

    #[test]
    fn markdown_rewrite_points_stale_generated_image_links_at_current_path() {
        let current =
            "/tmp/thread-rewrite/generated_images/thread-rewrite/ig_rewrite.png".to_owned();
        let mut value = json!({
            "type": "response.output_text.delta",
            "delta": "![参考图](/synthetic/codex/generated_images/unknown-session/image-generation.png)"
        });
        assert!(rewrite_generated_image_references(
            &mut value,
            &[current.clone()]
        ));
        assert_eq!(value["delta"], format!("![参考图]({current})"));
    }

    #[test]
    fn append_reference_adds_generated_image_link_to_assistant_message() {
        let mut message = json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "已生成。"}]
        });
        assert!(append_reference_to_message(
            &mut message,
            "/tmp/x/generated_images/s/ig.png"
        ));
        assert_eq!(
            message["content"][0]["text"],
            "已生成。\n\n![Generated image](/tmp/x/generated_images/s/ig.png)"
        );
    }

    #[test]
    fn path_probe_uses_dimensions_and_accepts_large_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.png");
        fs::write(&path, b"x".repeat(300)).unwrap();
        assert!(path_is_usable(path.to_str().unwrap(), ""));
        assert!(path_is_usable("same", "same"));
        assert!(!path_is_usable("/no/such/file", "/other"));
    }

    #[test]
    fn refusal_helpers_see_image_generation_text_and_ignore_success() {
        assert!(response_is_image_generation_policy_refusal(
            &json!({"output_text": "blocked by safety policy"})
        ));
        assert!(!response_is_image_generation_policy_refusal(
            &json!({"type":"image_generation_call","result":VALID_IMAGE_RESULT})
        ));
        assert!(response_is_image_generation_unavailable_refusal(
            &json!({"output_text": "image generation is not available here"})
        ));
        assert!(response_has_image_generation_result(
            &json!({"type":"image_generation_call","result":VALID_IMAGE_RESULT})
        ));
        assert!(response_has_image_generation_activity(
            &json!({"type":"image_generation_call"})
        ));
        assert!(response_should_trigger_image_generation_fallback(
            &json!({"output_text": "image generation is not available here"})
        ));
        assert!(!response_should_trigger_image_generation_fallback(
            &json!({"type":"image_generation_call","result":VALID_IMAGE_RESULT})
        ));
    }

    #[test]
    fn unavailable_refusal_accepts_original_compact_spellings() {
        for text in [
            "imagegen toolunavailable",
            "image generation: you t have access to this helper",
            "imagegeneration notavailable",
            "没有工具可用 image generation",
            "不可用工具 image generation",
            "无法生成工具 image generation",
        ] {
            assert!(
                response_is_image_generation_unavailable_refusal(&json!({"output_text": text})),
                "{text}"
            );
        }
        assert!(!response_is_image_generation_unavailable_refusal(
            &json!({"output_text":"image generation is ready"})
        ));
    }

    #[test]
    fn fallback_attempts_are_read_and_incremented() {
        let mut request =
            json!({"litellm_metadata": {"image_generation_tool_runtime_fallback_attempts": 2}});
        assert_eq!(request_image_generation_tool_fallback_attempts(&request), 2);
        assert_eq!(
            with_incremented_image_generation_tool_fallback_attempts(&mut request),
            3
        );
        assert_eq!(
            request["litellm_metadata"]["image_generation_tool_runtime_fallback_attempts"],
            3
        );
        assert!(request_forces_image_generation_tool(
            &json!({"tool_choice":"image_generation"})
        ));
    }

    #[test]
    fn image_generation_tool_enabled_reads_false_spellings_and_defaults_true() {
        for value in [
            None,
            Some(""),
            Some("  "),
            Some("1"),
            Some("true"),
            Some("on"),
        ] {
            assert!(image_generation_tool_enabled_value(value), "{value:?}");
        }
        for value in [
            Some("0"),
            Some("false"),
            Some("off"),
            Some("no"),
            Some("disabled"),
            Some(" FALSE "),
        ] {
            assert!(!image_generation_tool_enabled_value(value), "{value:?}");
        }
    }

    #[test]
    fn image_generation_tool_unavailable_message_points_at_images_only_when_usable() {
        let base = "All configured deployments for this model rejected the image_generation tool.";
        assert_eq!(
            image_generation_tool_unavailable_message_for(true, true),
            format!(
                "{base} Use /v1/images/generations for new images or /v1/images/edits for edits."
            )
        );
        assert_eq!(
            image_generation_tool_unavailable_message_for(false, true),
            base
        );
        assert_eq!(
            image_generation_tool_unavailable_message_for(true, false),
            base
        );
        assert_eq!(
            image_generation_tool_unavailable_message_for(false, false),
            base
        );
    }

    #[test]
    fn forced_image_generation_payload_copies_allowlist_and_selection_hints() {
        let mut request = json!({
            "model": "Public",
            "input": "hello",
            "instructions": "be brief",
            "temperature": 0.2,
            "unknown_field": "drop me",
            "metadata": {"trace": "m", "user_id": "u"},
            "litellm_metadata": {"existing": 1},
            "model_info": {"id": "route-a", "order": 2},
            "_excluded_deployment_ids": ["route-b"],
            "tools": [{"type": "image_generation"}]
        });
        let payload = build_forced_image_generation_payload(&mut request, true).unwrap();
        assert_eq!(payload["model"], "Public");
        assert_eq!(payload["input"], "hello");
        assert_eq!(payload["instructions"], "be brief");
        assert_eq!(payload["temperature"], 0.2);
        assert!(payload.get("unknown_field").is_none());
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["tool_choice"], json!({"type": "image_generation"}));
        assert_eq!(payload["litellm_metadata"]["existing"], 1);
        assert_eq!(payload["litellm_metadata"]["trace"], "m");
        assert_eq!(
            payload["litellm_metadata"][STREAM_FALLBACK_METADATA_KEY],
            true
        );
        assert_eq!(
            payload["litellm_metadata"][FALLBACK_ATTEMPTS_METADATA_KEY],
            1
        );
        assert_eq!(
            payload[VERIFIED_FALLBACK_DEPLOYMENT_IDS_KEY],
            json!(["route-a"])
        );
        assert_eq!(payload["_target_order"], 2.0);
        assert_eq!(
            request["litellm_metadata"][FALLBACK_ATTEMPTS_METADATA_KEY],
            1
        );
        assert!(payload.get("metadata").is_none());

        request["model_info"]["forward_metadata_to_upstream"] = json!(true);
        let payload = build_forced_image_generation_payload(&mut request, false).unwrap();
        assert_eq!(payload["metadata"], json!({"trace": "m", "user_id": "u"}));
        assert_eq!(payload["stream"], false);
        assert_eq!(
            payload["litellm_metadata"][FALLBACK_ATTEMPTS_METADATA_KEY],
            2
        );
    }

    #[test]
    fn forced_image_generation_payload_needs_image_tool_and_unexcluded_selection() {
        let mut request = json!({"model":"Public","input":"hello"});
        assert!(build_forced_image_generation_payload(&mut request, true).is_none());
        let mut excluded = json!({
            "model": "Public",
            "input": "hello",
            "tools": [{"type": "image_generation"}],
            "model_info": {"id": "route-a"},
            "_excluded_deployment_ids": ["route-a"]
        });
        let payload = build_forced_image_generation_payload(&mut excluded, true).unwrap();
        assert!(payload.get(VERIFIED_FALLBACK_DEPLOYMENT_IDS_KEY).is_none());
        let signal = image_generation_tool_runtime_fallback_exception(true);
        assert!(signal.capability_unsupported);
        assert!(!image_generation_tool_runtime_fallback_exception(false).capability_unsupported);
    }

    #[test]
    fn response_decision_asks_for_forced_probe_then_rejects() {
        let request = json!({"tools":[{"type":"image_generation"}]});
        let text = json!({"output_text":"just an answer"});
        assert_eq!(
            image_generation_response_decision(&request, &text, false),
            ImageGenerationResponseDecision::ForcedProbe
        );
        assert_eq!(
            image_generation_response_decision(&request, &text, true),
            ImageGenerationResponseDecision::Rejected
        );
        assert_eq!(
            image_generation_response_decision(
                &json!({"tools":[{"type":"image_generation"}],"tool_choice":"image_generation"}),
                &text,
                false
            ),
            ImageGenerationResponseDecision::Rejected
        );
        assert_eq!(
            image_generation_response_decision(
                &json!({"tools":[{"type":"image_generation"}]}),
                &json!({"type":"image_generation_call","result":VALID_IMAGE_RESULT}),
                false
            ),
            ImageGenerationResponseDecision::Continue
        );
        assert_eq!(
            image_generation_response_decision(
                &request,
                &json!({"output_text":"blocked by safety policy"}),
                false
            ),
            ImageGenerationResponseDecision::Continue
        );
        assert_eq!(
            image_generation_response_decision(&json!({}), &text, false),
            ImageGenerationResponseDecision::Continue
        );
    }

    #[test]
    fn text_chunk_restores_opening_frame_and_is_idempotent() {
        let frame = format!(
            "data: {}\n\n",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "sequence_number": 7,
                "item": {
                    "id": "ig_done_only",
                    "type": "image_generation_call",
                    "status": "completed",
                    "result": VALID_IMAGE_RESULT,
                }
            })
        );
        let mut saved = Vec::new();
        let mut opened = HashSet::new();
        let delivered =
            stream_text_chunk_for_delivery(&frame, None, &mut saved, &mut opened, false);
        let payloads: Vec<Value> = delivered
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["type"], "response.output_item.added");
        assert_eq!(payloads[0]["item"]["status"], "in_progress");
        assert!(payloads[0]["item"].get("result").is_none());
        assert_eq!(payloads[0]["sequence_number"], 7);
        assert_eq!(payloads[1]["type"], "response.output_item.done");

        let again = stream_text_chunk_for_delivery(&frame, None, &mut saved, &mut opened, false);
        assert_eq!(again, frame);
    }

    #[test]
    fn stream_chunk_helpers_round_trip_sse_text() {
        let frame = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n";
        let payload = stream_chunk_payload(&json!(frame)).unwrap();
        assert_eq!(payload["delta"], "hi");
        let replaced = stream_chunk_with_payload(&json!(frame), &json!({"ok": true}));
        assert_eq!(replaced, json!("data: {\"ok\":true}\n\n"));
    }

    #[test]
    fn streaming_fallback_attempt_marker_is_read_from_either_metadata_block() {
        assert!(request_already_attempted_streaming_fallback(&json!({
            "litellm_metadata": {"litellm_image_generation_streaming_fallback_attempted": true}
        })));
        assert!(request_already_attempted_streaming_fallback(&json!({
            "metadata": {"litellm_image_generation_streaming_fallback_attempted": true}
        })));
        assert!(!request_already_attempted_streaming_fallback(&json!({
            "litellm_metadata": {"litellm_image_generation_streaming_fallback_attempted": "yes"}
        })));
        assert!(!request_already_attempted_streaming_fallback(
            &json!({"input": "draw"})
        ));
    }

    #[test]
    fn stream_gate_text_reads_delta_and_completed_text() {
        let delta = json!({"type": "response.output_text.delta", "delta": "Blocked By Policy"});
        assert_eq!(response_text_for_stream_gate(&delta), "blocked by policy");
        let completed = json!({
            "type": "response.completed",
            "response": {"output": [{"type": "message", "content": [{"type": "output_text", "text": "done"}]}]}
        });
        assert!(response_text_for_stream_gate(&completed).contains("done"));
        let split_refusal = json!([
            {"type":"response.output_text.delta", "delta":"unsafe "},
            {"type":"response.output_text.delta", "delta":"prompt"}
        ]);
        assert_eq!(
            response_text_for_stream_gate(&split_refusal),
            "unsafe prompt"
        );
        assert!(response_is_image_generation_policy_refusal(&split_refusal));
    }

    #[test]
    fn exhaustion_accounting_tracks_request_and_call_ids() {
        let mut request = json!({
            "request_id": "ige-unit-exhaust-1",
            "litellm_metadata": {"litellm_call_id": "ige-unit-call-1"}
        });
        assert!(!image_generation_tool_exhausted_for_request(&request));
        mark_image_generation_all_deployments_unsupported(&mut request);
        assert_eq!(
            request["litellm_metadata"][IMAGE_GENERATION_TOOL_ALL_UNSUPPORTED_METADATA_KEY],
            true
        );
        assert!(image_generation_tool_exhausted_for_request(&request));
        assert!(image_generation_tool_exhausted_for_request(&json!({
            "litellm_metadata": {"litellm_call_id": "ige-unit-call-1"}
        })));
        assert!(!image_generation_tool_exhausted_for_request(
            &json!({"request_id": "ige-unit-exhaust-2"})
        ));
    }

    #[test]
    fn exhaustion_metadata_marker_uses_python_truthiness() {
        for value in [
            json!(true),
            json!(1),
            json!("yes"),
            json!([1]),
            json!({"a": 1}),
        ] {
            assert!(image_generation_tool_all_unsupported_marked(&json!({
                "litellm_metadata": {
                    IMAGE_GENERATION_TOOL_ALL_UNSUPPORTED_METADATA_KEY: value
                }
            })));
        }
        for value in [json!(false), json!(0), json!(""), json!([]), json!({})] {
            assert!(!image_generation_tool_all_unsupported_marked(&json!({
                "litellm_metadata": {
                    IMAGE_GENERATION_TOOL_ALL_UNSUPPORTED_METADATA_KEY: value
                }
            })));
        }
        assert!(!image_generation_tool_all_unsupported_marked(&json!({
            "metadata": {IMAGE_GENERATION_TOOL_ALL_UNSUPPORTED_METADATA_KEY: true}
        })));
    }

    #[test]
    fn unsupported_metadata_keys_union_both_blocks() {
        let mut request = json!({
            "metadata": {"image_generation_tool_unsupported_deployment_ids": "id:a"}
        });
        remember_image_generation_tool_unsupported_metadata(&mut request, "id:b");
        let keys = image_generation_tool_unsupported_metadata_keys(&request);
        assert!(keys.contains("id:a"));
        assert!(keys.contains("id:b"));
        assert_eq!(
            request["litellm_metadata"][IMAGE_GENERATION_TOOL_UNSUPPORTED_METADATA_KEY],
            json!(["id:a", "id:b"])
        );
    }
}
