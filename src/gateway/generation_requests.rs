//! Pure request planning for gateway-owned media generation tools.
//!
//! The proxy exposes small helper functions for image, video and audio
//! generation when the caller is allowed to use at least one configured media
//! route. The caller resolves configuration and authorization, and performs
//! the actual follow-up request. This module preserves the wire shapes and
//! ownership rules from the original `generation_tools` layer.

use std::collections::HashMap;
use std::fmt;

use serde_json::{Map, Value, json};
use uuid::Uuid;

pub(crate) const IMAGE_GENERATION: &str = "image_generation";
pub(crate) const VIDEO_GENERATION: &str = "video_generation";
pub(crate) const AUDIO_GENERATION: &str = "audio_generation";
pub(crate) const REALTIME_VOICE: &str = "realtime_voice";
pub(crate) const MEDIA_GUIDE_MARKER: &str = "Media tool API guide";

const NEXT_STEP: &str = "Use the requested model on the configured endpoint. Correct only fields the API rejects. Report access or transport failures and stop.";
const PUBLIC_URL_GUIDANCE: &str = "For a public HTTPS URL, prefer a local tunnel you run (e.g. Cloudflare Tunnel, ngrok, localhost.run, Pinggy); an anonymous file host (e.g. Litterbox, tmpfile.link) is another option. Use a link that returns the media file directly rather than an HTML page.";
const COMPACTION_PROBE_METADATA_KEY: &str = "young_router_codex_compaction_capability_probe";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Protocol {
    Responses,
    Chat,
    Messages,
    Gemini,
}

#[cfg(test)]
impl Protocol {
    pub(crate) fn from_call_type(call_type: &str) -> Option<Self> {
        let wire = call_type.to_ascii_lowercase();
        let wire = wire.rsplit('.').next().unwrap_or_default();
        match wire {
            "responses" | "aresponses" => Some(Self::Responses),
            "completion" | "acompletion" | "chat_completion" | "achat_completion" => {
                Some(Self::Chat)
            }
            "messages"
            | "amessages"
            | "anthropic"
            | "anthropic_messages"
            | "aanthropic_messages" => Some(Self::Messages),
            "generate_content"
            | "agenerate_content"
            | "generate_content_stream"
            | "agenerate_content_stream"
            | "stream_generate_content"
            | "astream_generate_content" => Some(Self::Gemini),
            _ => None,
        }
    }

    pub(crate) fn from_call_type_or_responses(call_type: &str) -> Self {
        Self::from_call_type(call_type).unwrap_or(Self::Responses)
    }
}

/// The media routes owned by one request, in the original image/video/audio
/// order. Model lists must already be filtered for enabled state and caller
/// authorization.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct MediaRoutes {
    pub image: Vec<String>,
    pub video: Vec<String>,
    pub audio: Vec<String>,
    pub realtime: Vec<String>,
}

impl MediaRoutes {
    fn slot(&self, name: &str) -> Option<&Vec<String>> {
        match name {
            IMAGE_GENERATION => Some(&self.image),
            VIDEO_GENERATION => Some(&self.video),
            AUDIO_GENERATION => Some(&self.audio),
            REALTIME_VOICE => Some(&self.realtime),
            _ => None,
        }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&[String]> {
        self.slot(name)
            .filter(|models| !models.is_empty())
            .map(Vec::as_slice)
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub(crate) fn set(&mut self, name: &str, models: Vec<String>) {
        match name {
            IMAGE_GENERATION => self.image = models,
            VIDEO_GENERATION => self.video = models,
            AUDIO_GENERATION => self.audio = models,
            REALTIME_VOICE => self.realtime = models,
            _ => {}
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'static str, &[String])> {
        [
            (IMAGE_GENERATION, self.image.as_slice()),
            (VIDEO_GENERATION, self.video.as_slice()),
            (AUDIO_GENERATION, self.audio.as_slice()),
            (REALTIME_VOICE, self.realtime.as_slice()),
        ]
        .into_iter()
        .filter(|(_, models)| !models.is_empty())
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &'static str> {
        self.iter().map(|(name, _)| name)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ExposeOptions<'a> {
    pub protocol: Protocol,
    /// Whether the caller has an authenticated LiteLLM user grant. Media
    /// routes are never exposed without one.
    pub caller_authorized: bool,
    /// Codex client evidence from headers plus the request body.
    pub codex_client: bool,
    /// Enabled, authorized routes. Empty lists are ignored.
    pub available: &'a MediaRoutes,
}

impl<'a> ExposeOptions<'a> {
    pub(crate) fn new(protocol: Protocol, available: &'a MediaRoutes) -> Self {
        Self {
            protocol,
            caller_authorized: false,
            codex_client: false,
            available,
        }
    }

    pub(crate) fn caller_authorized(mut self, value: bool) -> Self {
        self.caller_authorized = value;
        self
    }

    pub(crate) fn codex_client(mut self, value: bool) -> Self {
        self.codex_client = value;
        self
    }
}

/// Result of `expose`. `body` is the rewritten request, or `None` when the
/// request must be left untouched. `owned` is the complete post-hook ownership
/// state, including the reset to empty for rejected or second-pass requests.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Exposure {
    pub body: Option<Value>,
    pub owned: MediaRoutes,
    pub protocol: Protocol,
    pub codex_guide: bool,
}

impl Exposure {
    fn unchanged(protocol: Protocol) -> Self {
        Self {
            body: None,
            owned: MediaRoutes::default(),
            protocol,
            codex_guide: false,
        }
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
    }
}

fn first_truthy<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> {
    values
        .iter()
        .flatten()
        .copied()
        .find(|value| python_truthy(value))
}

fn metadata_flag(request: &Value, key: &str) -> bool {
    let holders = [Some(request), request.get("litellm_params")];
    for holder in holders.into_iter().flatten() {
        for metadata_key in ["litellm_metadata", "metadata"] {
            if holder
                .get(metadata_key)
                .and_then(Value::as_object)
                .and_then(|metadata| metadata.get(key))
                .is_some_and(|value| value == &Value::Bool(true))
            {
                return true;
            }
        }
    }
    false
}

fn allowed_tool_choice(data: &Value) -> bool {
    let choice = data.get("tool_choice").unwrap_or(&Value::Null);
    choice.is_null()
        || choice.as_str() == Some("auto")
        || choice
            .as_object()
            .is_some_and(|object| object.len() == 1 && object.get("type") == Some(&json!("auto")))
}

fn python_equals_one(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() == Some(1.0),
        _ => false,
    }
}

fn chat_request_allowed(data: &Value) -> bool {
    let Some(object) = data.as_object() else {
        return false;
    };
    object.contains_key("messages")
        && !object.get("functions").is_some_and(python_truthy)
        && !object.get("function_call").is_some_and(python_truthy)
        && object.get("n").is_none_or(python_equals_one)
}

fn gemini_request_allowed(data: &Value) -> bool {
    let Some(object) = data.as_object() else {
        return false;
    };
    let config = match first_truthy(&[object.get("toolConfig"), object.get("tool_config")]) {
        None => return true,
        Some(Value::Object(config)) => config,
        Some(_) => return false,
    };
    let empty = Map::new();
    let policy = match first_truthy(&[
        config.get("functionCallingConfig"),
        config.get("function_calling_config"),
    ]) {
        None => &empty,
        Some(Value::Object(policy)) => policy,
        Some(_) => return false,
    };
    if policy
        .get("mode")
        .is_some_and(|mode| mode.as_str() != Some("AUTO"))
    {
        return false;
    }
    !policy
        .get("allowedFunctionNames")
        .is_some_and(python_truthy)
        && !policy
            .get("allowed_function_names")
            .is_some_and(python_truthy)
}

pub(crate) fn request_allowed(data: &Value, protocol: Protocol) -> bool {
    if !data.is_object()
        || !allowed_tool_choice(data)
        || metadata_flag(data, COMPACTION_PROBE_METADATA_KEY)
    {
        return false;
    }
    match protocol {
        Protocol::Chat => chat_request_allowed(data),
        Protocol::Gemini => gemini_request_allowed(data),
        Protocol::Responses | Protocol::Messages => true,
    }
}

/// Whether a tool declaration already names one of the media helpers. Search
/// mirrors the recursive `tools`, `functionDeclarations` and
/// `function_declarations` carriers used by Chat, Messages and Gemini.
pub(crate) fn declares_tool(tool: &Value, name: &str) -> bool {
    let Some(object) = tool.as_object() else {
        return false;
    };
    if object.get("type").and_then(Value::as_str) == Some(name)
        || object.get("name").and_then(Value::as_str) == Some(name)
        || object
            .get("function")
            .and_then(Value::as_object)
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            == Some(name)
    {
        return true;
    }
    let Some(Value::Array(children)) = first_truthy(&[
        object.get("tools"),
        object.get("functionDeclarations"),
        object.get("function_declarations"),
    ]) else {
        return false;
    };
    children.iter().any(|child| declares_tool(child, name))
}

fn additional_input_tools(input: Option<&Value>) -> Vec<Value> {
    let Some(input) = input.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut tools = Vec::new();
    for item in input {
        if item.get("type").and_then(Value::as_str) != Some("additional_tools") {
            continue;
        }
        for tool in item
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if tool.is_object() {
                tools.push(tool.clone());
            }
        }
    }
    tools
}

fn tool_search_output_tools(input: Option<&Value>) -> Vec<Value> {
    fn visit(value: &Value, tools: &mut Vec<Value>, depth: usize) {
        if depth > 8 || tools.len() >= 80 {
            return;
        }
        match value {
            Value::Array(items) => {
                for item in items {
                    visit(item, tools, depth + 1);
                }
            }
            Value::Object(object) => {
                if object.get("type").and_then(Value::as_str) == Some("tool_search_output") {
                    for tool in object
                        .get("tools")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        if tool.is_object() && tools.len() < 80 {
                            tools.push(tool.clone());
                        }
                    }
                    return;
                }
                for nested in object.values() {
                    if nested.is_object() || nested.is_array() {
                        visit(nested, tools, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }

    let mut tools = Vec::new();
    if let Some(input) = input {
        visit(input, &mut tools, 0);
    }
    tools
}

fn declared_tools_for(tools: &[Value], input: Option<&Value>) -> Vec<Value> {
    let mut declared: Vec<Value> = tools
        .iter()
        .filter(|tool| tool.is_object())
        .cloned()
        .collect();
    declared.extend(additional_input_tools(input));
    declared.extend(tool_search_output_tools(input));
    declared
}

fn declared_tools(request: &Value) -> Vec<Value> {
    let tools = request
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    declared_tools_for(tools, request.get("input"))
}

fn header_value<'a>(headers: &'a Value, target: &str) -> Option<&'a str> {
    let nonempty = |value: &'a Value| value.as_str().filter(|value| !value.trim().is_empty());
    match headers {
        Value::Object(object) => {
            if let Some(value) = object.get(target).and_then(nonempty) {
                return Some(value);
            }
            object
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(target))
                .and_then(|(_, value)| nonempty(value))
        }
        Value::Array(items) => items.iter().find_map(|item| {
            let pair = item.as_array()?;
            if pair.len() != 2 || !pair[0].as_str()?.eq_ignore_ascii_case(target) {
                return None;
            }
            nonempty(&pair[1])
        }),
        _ => None,
    }
}

fn headers_have_codex_evidence(headers: &Value) -> bool {
    for name in [
        "X-Codex-Turn-Metadata",
        "X-Codex-Window-Id",
        "X-Codex-Beta-Features",
        "X-Codex-Installation-Id",
    ] {
        if header_value(headers, name).is_some() {
            return true;
        }
    }
    ["Originator", "User-Agent"].into_iter().any(|name| {
        header_value(headers, name)
            .is_some_and(|value| value.to_ascii_lowercase().contains("codex"))
    })
}

fn request_headers_have_codex_evidence(request: &Value) -> bool {
    let mut sources = vec![request];
    if let Some(root) = request.as_object() {
        for key in ["litellm_params", "litellm_metadata", "metadata"] {
            if let Some(container) = root.get(key).filter(|value| value.is_object()) {
                sources.push(container);
                if let Some(metadata) = container.get("metadata").filter(|value| value.is_object())
                {
                    sources.push(metadata);
                }
            }
        }
    }
    for source in sources {
        if let Some(headers) = source
            .get("proxy_server_request")
            .and_then(|proxy| proxy.get("headers"))
            && headers_have_codex_evidence(headers)
        {
            return true;
        }
        for key in ["headers", "request_headers"] {
            if let Some(headers) = source.get(key)
                && headers_have_codex_evidence(headers)
            {
                return true;
            }
        }
    }
    false
}

/// Codex evidence embedded in a request body. Actual HTTP headers are merged by
/// the caller through `ExposeOptions::codex_client`.
pub(crate) fn codex_client_evidence(request: &Value) -> bool {
    let leading_functions_namespace = request
        .get("input")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take_while(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"))
        .any(|item| {
            item.get("tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| {
                    tools.iter().any(|tool| {
                        tool.get("type").and_then(Value::as_str) == Some("namespace")
                            && tool.get("name").and_then(Value::as_str) == Some("functions")
                    })
                })
        });
    if leading_functions_namespace {
        return true;
    }
    let mut has_functions = false;
    let mut has_collaboration = false;
    for tool in request
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if tool.get("type").and_then(Value::as_str) == Some("namespace") {
            has_functions |= tool.get("name").and_then(Value::as_str) == Some("functions");
            has_collaboration |= tool.get("name").and_then(Value::as_str) == Some("collaboration");
        }
    }
    if has_functions && has_collaboration || request_headers_have_codex_evidence(request) {
        return true;
    }
    for metadata_key in ["client_metadata", "litellm_metadata", "metadata"] {
        if request
            .get(metadata_key)
            .and_then(Value::as_object)
            .is_some_and(|metadata| {
                metadata.iter().any(|(key, value)| {
                    key.to_ascii_lowercase().starts_with("x-codex-")
                        && value.as_str().is_some_and(|value| !value.trim().is_empty())
                })
            })
        {
            return true;
        }
    }
    false
}

pub(crate) fn connection_hint(request: &Value, codex_client: bool) -> &'static str {
    if codex_client || codex_client_evidence(request) {
        "Prefer parsing CODEX_HOME/config.toml (default ~/.codex/config.toml) in memory. Use model_providers[model_provider].base_url and its configured auth (auth.json for API-key login). Keep credentials in memory."
    } else {
        "Prefer the active provider's base URL and authentication in this agent's configuration file."
    }
}

fn media_instructions_with(request: &Value, codex_client: bool) -> String {
    format!(
        "For any request to generate or randomly generate audio, video, or an image, prefer using the configured media model through the gateway API below rather than delivering locally synthesized media as the result. {} Use HTTP via shell or client; include /v1 once. {NEXT_STEP}",
        connection_hint(request, codex_client)
    )
}

pub(crate) fn media_instructions(request: &Value) -> String {
    media_instructions_with(request, codex_client_evidence(request))
}

pub(crate) fn guide(name: &str, models: &[String]) -> String {
    let instructions = match name {
        REALTIME_VOICE => concat!(
            "For live two-way speech use the configured gateway, not a file generation job. ",
            "Use a native or server WebSocket client. Preserve the base path, switch HTTPS to WSS (HTTP to WS for local testing), ",
            "and include /v1 once: GET /v1/realtime?model=<URL-encoded public ID>. Send Authorization: Bearer <gateway key> only in the header; ",
            "never log it or put it in the URL, browser code or subprotocol. Omit Origin and subprotocols. ",
            "For gpt-realtime-translate use this same gateway URL with translation session events instead: set audio.output.language, stream session.input_audio_buffer.append and read session.output_audio.delta and session.output_transcript.delta. Do not send response.create for translation. ",
            "For conversation, read and write JSON text events concurrently. Wait for session.created, send session.update with session.type=realtime, ",
            "instructions and supported audio settings, then verify session.updated. With microphone permission, send short Base64 chunks in ",
            "input_audio_buffer.append (audio) matching the negotiated format. With manual turn detection send input_audio_buffer.commit then response.create; ",
            "do not duplicate automatic VAD responses. Decode response.output_audio.delta (delta) in order. On interruption stop playback, ",
            "send response.cancel for an active response and truncate unplayed assistant audio with conversation.item.truncate. ",
            "Inspect error events and response.done status; a turn ending does not close the session. Close when finished. Never replay audio on disconnect."
        ).to_owned(),
        IMAGE_GENERATION => "POST /v1/images/generations with model and prompt. For edits, POST /v1/images/edits with model, prompt and the source image as multipart form data. Save and verify the returned image (data[].b64_json or data[].url).".to_string(),
        VIDEO_GENERATION => format!(
            "POST /v1/videos with model, prompt and requested seconds/duration. Use a gateway model ID from above and check the model's supported inputs; for example, Kling 4.5 uses first_frame/last_frame rather than image_list, with JSON requests using Content-Type: application/json. Keep first-frame images, identity reference images and reference videos distinct; some upstreams reject mixing frames with references, and then the first frame carries the identity. Some take first_frame/last_frame as public HTTPS URLs and turn down embedded data, while a JSON request can be accepted and complete with the first frame ignored. When base64 or file uploads aren't accepted and public HTTPS asset URLs are needed. {PUBLIC_URL_GUIDANCE} A compressed JPEG of a few hundred KB tends to load faster; a request to use a real person's photo as a first frame can be treated as consent to upload it to a temporary host, with the host stated in the report; short expiry or a later delete is still worth checking. Kling Omni may use image_list/video_list if supported. A reference clip can also serve as the thing to edit: with the clip in `videos` and one person image in `images`, a prompt such as 把 @视频1 中的人物修改为 @图片1 中的人物 can keep the motion, framing and scene while restyling the person. Wording sets the scope — naming the face tends to keep the hairstyle, naming the person tends to carry hair and clothing as well. Identity work has two shapes: an identity image plus a clip in `videos` can edit the clip (tends to work on Seedance 2.6 routes); an identity image alone can generate a new video on more models (happywan, kling-4.5 via first_frame, muse-video-2, minimax-h3). Photos need a public HTTPS URL, about 300 px per side, aspect ratio 0.4–2.5; one clear face is safest (a same-person photo board may work; many faces can fail). A `videos` limit of 0 means no clip support; some models accept a clip but still return a new scene, so compare output frames with both inputs before delivering. Identity can carry over only partly. The returned size may snap to a supported aspect ratio. Probe an unfamiliar model with the cheapest setting before a final run. Submit and content download can take many minutes, so use a long client timeout. Poll GET /v1/videos/{{id}} until completed or failed. On success download GET /v1/videos/{{id}}/content; if the status route fails while the job runs, poll the content route instead and back off on 429, where 400 or 404 can mean not ready yet. A completed job doesn't show whether the first frame was used, so compare the first output frame with the requested first frame before delivering, then inspect frames against the scene and references."
        ),
        AUDIO_GENERATION => format!(
            "POST /v1/audio/generations with JSON `model`, `prompt`, and the fields for its mode. `videos` and `audios` are arrays of public HTTPS URLs; `@videoN`/`@audioN` are 1-based positions. Local media usually needs a direct public HTTPS URL first. {PUBLIC_URL_GUIDANCE} Reference audio works best at 2-30s of clear speech. SeedAudio modes are options; not every mode needs a video. `voice_text` generally uses 1-5 reference audios in `audios` without `videos` (optional `duration` 2-120s and `speech_rate`/`pitch_rate`/`loudness_rate`); `voice_video` adds one 4-120s video in `videos` for video-specific narration or dialogue; `voice_translation` usually uses one video in `videos` without `audios` (optional `target_language`, default `en`). Pass the matching `mode` field. Voice modes generally produce spoken audio and typically need media references; prefer the API's generated audio over local synthesis. For random audio, a short clean spoken reference can support `voice_text` without a video; even there, a prompt alone usually isn't enough and a reference audio is needed. The POST is billed and async, so it's usually best to submit once; after a timeout, checking the existing task or billing before resubmitting can help avoid duplicates. Poll GET /v1/audio/generations/{{id}} until completed or failed; transient poll errors may not mean the task ended, so querying the same id again is safer. On completed, download `result_url` with the same bearer auth and check that it decodes as WAV/MP3. On failed, report `error.message`."
        ),
        _ => String::new(),
    };
    let kind = match name {
        IMAGE_GENERATION => "Image",
        VIDEO_GENERATION => "Video",
        AUDIO_GENERATION => "Audio",
        REALTIME_VOICE => "Realtime voice",
        _ => "",
    };
    format!("{kind} model IDs: {}. {instructions}", models.join(", "))
}

fn append_tool(tools: &mut Vec<Value>, protocol: Protocol, name: &str) {
    let kind = match name {
        IMAGE_GENERATION => "image generation",
        VIDEO_GENERATION => "video generation",
        AUDIO_GENERATION => "audio generation",
        REALTIME_VOICE => "live two-way voice over WebSocket (not file synthesis or transcription)",
        _ => return,
    };
    let description = format!("For {kind}, call once for API instructions. {NEXT_STEP}");
    match protocol {
        Protocol::Responses => tools.push(json!({
            "type": "function",
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            },
            "strict": false,
        })),
        Protocol::Chat => tools.push(json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false,
                },
            },
        })),
        Protocol::Messages => tools.push(json!({
            "name": name,
            "description": description,
            "input_schema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            },
        })),
        Protocol::Gemini => tools.push(json!({
            "function_declarations": [{
                "name": name,
                "description": description,
                "parameters": {
                    "type": "object",
                    "properties": {},
                },
            }],
        })),
    }
}

fn apply_codex_guide(data: &Value, note: &str) -> Option<Value> {
    let mut items = match data.get("input") {
        Some(Value::String(value)) => vec![json!({"role": "user", "content": value})],
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    if items.iter().any(|item| {
        item.get("role").and_then(Value::as_str) == Some("developer")
            && serde_json::to_string(item)
                .is_ok_and(|serialized| serialized.contains(MEDIA_GUIDE_MARKER))
    }) {
        return None;
    }
    let insert_at = items
        .iter()
        .take_while(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"))
        .count();
    items.insert(
        insert_at,
        json!({
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": note}],
        }),
    );
    let mut updated = data.clone();
    updated["input"] = Value::Array(items);
    Some(updated)
}

/// Expose the configured media helpers on one request. This is the pure form
/// of the original `generation_tools.expose`: it returns the complete ownership
/// reset even when the request itself stays unchanged.
pub(crate) fn expose(data: &Value, options: ExposeOptions<'_>) -> Exposure {
    let protocol = options.protocol;
    if !options.caller_authorized || !request_allowed(data, protocol) {
        return Exposure::unchanged(protocol);
    }

    let codex_client = options.codex_client || codex_client_evidence(data);
    let existing = declared_tools(data);
    let mut tools = data
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut routes = MediaRoutes::default();

    for (name, models) in options.available.iter() {
        if existing.iter().any(|tool| declares_tool(tool, name)) {
            continue;
        }
        routes.set(name, models.to_vec());
        if protocol == Protocol::Responses && codex_client {
            continue;
        }
        append_tool(&mut tools, protocol, name);
    }

    if routes.is_empty() {
        return Exposure::unchanged(protocol);
    }
    if protocol == Protocol::Responses && codex_client {
        let manuals = routes
            .iter()
            .map(|(name, models)| guide(name, models))
            .collect::<Vec<_>>()
            .join("\n");
        let note = format!(
            "{MEDIA_GUIDE_MARKER}\n{}\n{manuals}",
            if routes.contains(REALTIME_VOICE) {
                format!(
                    "{} Use WebSocket for live voice and HTTP for file generation. {NEXT_STEP}",
                    connection_hint(data, codex_client)
                )
            } else {
                media_instructions_with(data, codex_client)
            }
        );
        return match apply_codex_guide(data, &note) {
            Some(body) => Exposure {
                body: Some(body),
                owned: MediaRoutes::default(),
                protocol,
                codex_guide: true,
            },
            None => Exposure::unchanged(protocol),
        };
    }

    let mut updated = data.clone();
    updated["tools"] = Value::Array(tools);
    Exposure {
        body: Some(updated),
        owned: routes,
        protocol,
        codex_guide: false,
    }
}

pub(crate) fn is_owned(item: &Value, routes: &MediaRoutes) -> bool {
    item.get("type").and_then(Value::as_str) == Some("function_call")
        && !item.get("namespace").is_some_and(python_truthy)
        && item
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| routes.contains(name))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GenerationCall {
    pub call_id: Option<String>,
    pub id: Option<String>,
    pub name: String,
}

impl GenerationCall {
    /// Extract the fields the follow-up path needs from a Chat tool call, a
    /// Messages tool-use block, a Gemini function call or a Responses item.
    pub(crate) fn from_value(part: &Value) -> Option<Self> {
        let object = part.as_object()?;
        let truthy_string = |value: Option<&Value>| {
            value
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let direct_id = truthy_string(object.get("id"));
        let direct_name = truthy_string(object.get("name"));
        if object.get("type").and_then(Value::as_str) == Some("tool_use") {
            return Some(Self {
                call_id: truthy_string(object.get("call_id")),
                id: direct_id,
                name: direct_name?,
            });
        }
        let nested = first_truthy(&[
            object.get("function"),
            object.get("functionCall"),
            object.get("function_call"),
        ]);
        match nested {
            Some(Value::Object(function)) => {
                let name = truthy_string(function.get("name"))?;
                let id = direct_id.or_else(|| truthy_string(function.get("id")));
                Some(Self {
                    call_id: truthy_string(object.get("call_id")),
                    id,
                    name,
                })
            }
            Some(_) => None,
            None => Some(Self {
                call_id: truthy_string(object.get("call_id")),
                id: direct_id,
                name: direct_name?,
            }),
        }
    }

    fn resolved_call_id(&self) -> String {
        self.call_id
            .as_ref()
            .filter(|value| !value.is_empty())
            .or_else(|| self.id.as_ref().filter(|value| !value.is_empty()))
            .cloned()
            .unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple()))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FollowupRequest {
    pub protocol: Protocol,
    pub body: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FollowupPlan {
    Manual(String),
    Request(FollowupRequest),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FollowupBuildError {
    UnknownRoute(String),
    MissingField(&'static str),
    InvalidField(&'static str),
}

impl fmt::Display for FollowupBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownRoute(name) => write!(formatter, "unknown media route: {name}"),
            Self::MissingField(field) => write!(formatter, "missing follow-up field: {field}"),
            Self::InvalidField(field) => write!(formatter, "invalid follow-up field: {field}"),
        }
    }
}

impl std::error::Error for FollowupBuildError {}

/// Build the manual-only result or the protocol-specific internal request used
/// to turn one owned media call into a normal client answer. The caller owns
/// concurrency-slot release and the actual dispatch.
pub(crate) fn build_followup(
    calls: &[GenerationCall],
    routes: &MediaRoutes,
    request: &Value,
    protocol: Protocol,
) -> Result<FollowupPlan, FollowupBuildError> {
    let instructions = media_instructions(request);
    let mut manual_order = Vec::new();
    let mut manuals = HashMap::new();
    for call in calls {
        if !manuals.contains_key(&call.name) {
            let models = routes
                .get(&call.name)
                .ok_or_else(|| FollowupBuildError::UnknownRoute(call.name.clone()))?;
            let manual = if call.name == REALTIME_VOICE {
                format!(
                    "{} {}",
                    connection_hint(request, false),
                    guide(&call.name, models)
                )
            } else {
                format!("{instructions} {}", guide(&call.name, models))
            };
            manual_order.push(call.name.clone());
            manuals.insert(call.name.clone(), manual);
        }
    }

    let request_tools = request.get("tools").and_then(Value::as_array);
    let tools: Vec<Value> = request_tools
        .into_iter()
        .flatten()
        .filter(|tool| !routes.names().any(|name| declares_tool(tool, name)))
        .cloned()
        .collect();
    let declared = declared_tools_for(&tools, request.get("input"));
    if declared.is_empty() {
        let text = manual_order
            .iter()
            .filter_map(|name| manuals.get(name))
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(FollowupPlan::Manual(text));
    }

    let model = request
        .get("model")
        .cloned()
        .ok_or(FollowupBuildError::MissingField("model"))?;
    let pairs = calls
        .iter()
        .map(|call| (call.resolved_call_id(), call.name.clone()))
        .collect::<Vec<_>>();
    let manual_for = |name: &str| manuals.get(name).expect("call route was validated");

    let body = match protocol {
        Protocol::Responses => {
            let mut items = match request.get("input") {
                None => Vec::new(),
                Some(Value::String(text)) => vec![json!({"role": "user", "content": text})],
                Some(Value::Array(items)) => items.clone(),
                Some(_) => return Err(FollowupBuildError::InvalidField("input")),
            };
            for (call_id, name) in &pairs {
                items.push(json!({
                    "type": "function_call",
                    "call_id": call_id,
                    "name": name,
                    "arguments": "{}",
                }));
                items.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": manual_for(name),
                }));
            }
            let mut object = Map::new();
            object.insert("model".into(), model);
            object.insert("tools".into(), Value::Array(tools));
            object.insert("stream".into(), Value::Bool(false));
            object.insert("input".into(), Value::Array(items));
            for key in [
                "instructions",
                "previous_response_id",
                "parallel_tool_calls",
                "reasoning",
            ] {
                if let Some(value) = request.get(key) {
                    object.insert(key.into(), value.clone());
                }
            }
            Value::Object(object)
        }
        Protocol::Gemini => {
            let mut contents = request
                .get("contents")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| match request.get("contents") {
                    Some(_) => FollowupBuildError::InvalidField("contents"),
                    None => FollowupBuildError::MissingField("contents"),
                })?;
            contents.push(json!({
                "role": "model",
                "parts": pairs
                    .iter()
                    .map(|(_, name)| json!({"functionCall": {"name": name, "args": {}}}))
                    .collect::<Vec<_>>(),
            }));
            contents.push(json!({
                "role": "user",
                "parts": pairs
                    .iter()
                    .map(|(_, name)| json!({"functionResponse": {
                        "name": name,
                        "response": {"result": manual_for(name)},
                    }}))
                    .collect::<Vec<_>>(),
            }));
            json!({
                "model": model,
                "tools": tools,
                "stream": false,
                "contents": contents,
            })
        }
        Protocol::Messages => {
            let mut messages = request
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| match request.get("messages") {
                    Some(_) => FollowupBuildError::InvalidField("messages"),
                    None => FollowupBuildError::MissingField("messages"),
                })?;
            messages.push(json!({
                "role": "assistant",
                "content": pairs
                    .iter()
                    .map(|(call_id, name)| json!({
                        "type": "tool_use",
                        "id": call_id,
                        "name": name,
                        "input": {},
                    }))
                    .collect::<Vec<_>>(),
            }));
            messages.push(json!({
                "role": "user",
                "content": pairs
                    .iter()
                    .map(|(call_id, name)| json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": manual_for(name),
                    }))
                    .collect::<Vec<_>>(),
            }));
            let max_tokens = request
                .get("max_tokens")
                .cloned()
                .ok_or(FollowupBuildError::MissingField("max_tokens"))?;
            let mut object = Map::new();
            object.insert("model".into(), model);
            object.insert("tools".into(), Value::Array(tools));
            object.insert("stream".into(), Value::Bool(false));
            object.insert("messages".into(), Value::Array(messages));
            object.insert("max_tokens".into(), max_tokens);
            if let Some(system) = request.get("system") {
                object.insert("system".into(), system.clone());
            }
            Value::Object(object)
        }
        Protocol::Chat => {
            let mut messages = request
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| match request.get("messages") {
                    Some(_) => FollowupBuildError::InvalidField("messages"),
                    None => FollowupBuildError::MissingField("messages"),
                })?;
            messages.push(json!({
                "role": "assistant",
                "content": null,
                "tool_calls": pairs
                    .iter()
                    .map(|(call_id, name)| json!({
                        "type": "function",
                        "id": call_id,
                        "function": {"name": name, "arguments": "{}"},
                    }))
                    .collect::<Vec<_>>(),
            }));
            for (call_id, name) in &pairs {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": manual_for(name),
                }));
            }
            json!({
                "model": model,
                "tools": tools,
                "stream": false,
                "messages": messages,
            })
        }
    };
    Ok(FollowupPlan::Request(FollowupRequest { protocol, body }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routes() -> MediaRoutes {
        MediaRoutes {
            image: vec!["image-model".into()],
            video: vec!["video-model".into()],
            audio: vec!["audio-model".into()],
            ..Default::default()
        }
    }

    fn exposed(data: &Value, protocol: Protocol) -> Exposure {
        let available = routes();
        expose(
            data,
            ExposeOptions::new(protocol, &available).caller_authorized(true),
        )
    }

    #[test]
    fn call_types_map_to_the_four_generation_wires() {
        for value in ["responses", "aresponses", "litellm.responses"] {
            assert_eq!(Protocol::from_call_type(value), Some(Protocol::Responses));
        }
        for value in [
            "completion",
            "acompletion",
            "chat_completion",
            "achat_completion",
        ] {
            assert_eq!(Protocol::from_call_type(value), Some(Protocol::Chat));
        }
        for value in [
            "messages",
            "amessages",
            "anthropic",
            "anthropic_messages",
            "aanthropic_messages",
        ] {
            assert_eq!(Protocol::from_call_type(value), Some(Protocol::Messages));
        }
        for value in [
            "generate_content",
            "agenerate_content",
            "generate_content_stream",
            "agenerate_content_stream",
            "stream_generate_content",
            "astream_generate_content",
        ] {
            assert_eq!(Protocol::from_call_type(value), Some(Protocol::Gemini));
        }
        assert_eq!(Protocol::from_call_type("aimage_generation"), None);
        assert_eq!(
            Protocol::from_call_type_or_responses("unknown"),
            Protocol::Responses
        );
    }

    #[test]
    fn responses_expose_preserves_fields_and_owns_each_added_tool() {
        let data = json!({
            "instructions": "brief",
            "input": "hello",
            "parallel_tool_calls": true,
        });
        let exposure = exposed(&data, Protocol::Responses);
        assert_eq!(exposure.owned, routes());
        assert_eq!(exposure.protocol, Protocol::Responses);
        assert!(!exposure.codex_guide);
        let body = exposure.body.expect("body");
        assert_eq!(body["instructions"], "brief");
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(body["input"], "hello");
        assert_eq!(body["tools"].as_array().unwrap().len(), 3);
        for tool in body["tools"].as_array().unwrap() {
            assert_eq!(tool["type"], "function");
            assert_eq!(tool["parameters"]["properties"], json!({}));
            assert!(tool["parameters"].get("required").is_none());
            assert_eq!(tool["parameters"]["additionalProperties"], false);
            assert_eq!(tool["strict"], false);
        }

        let second = exposed(&body, Protocol::Responses);
        assert!(second.body.is_none());
        assert!(second.owned.is_empty());

        let predeclared = json!({
            "input": [{
                "type": "tool_search_output",
                "tools": [
                    {"type": "function", "name": "video_generation"},
                    {"type": "function", "name": "audio_generation"},
                ],
            }],
            "tools": [{"type": "image_generation"}],
        });
        assert!(exposed(&predeclared, Protocol::Responses).body.is_none());
    }

    #[test]
    fn caller_grant_tool_choice_and_compaction_gate_exposure() {
        let data = json!({"input": "hello"});
        let available = routes();
        let denied = expose(&data, ExposeOptions::new(Protocol::Responses, &available));
        assert!(denied.body.is_none());
        assert!(denied.owned.is_empty());

        let auto = json!({"input": "hello", "tool_choice": "auto"});
        let exposure = exposed(&auto, Protocol::Responses);
        assert_eq!(exposure.body.unwrap()["tool_choice"], "auto");

        for choice in [json!("none"), json!({"type": "required"})] {
            let body = json!({"input": "hello", "tool_choice": choice});
            assert!(exposed(&body, Protocol::Responses).body.is_none());
        }
        let probe = json!({
            "input": "hello",
            "litellm_params": {
                "metadata": {"young_router_codex_compaction_capability_probe": true},
            },
        });
        assert!(!request_allowed(&probe, Protocol::Responses));
        assert_eq!(Protocol::from_call_type("aimage_generation"), None);
    }

    #[test]
    fn chat_requires_messages_no_legacy_functions_and_single_choice() {
        assert!(!request_allowed(&json!({}), Protocol::Chat));
        assert!(request_allowed(&json!({"messages": []}), Protocol::Chat));
        assert!(!request_allowed(
            &json!({"messages": [], "functions": [{"name": "x"}]}),
            Protocol::Chat
        ));
        assert!(!request_allowed(
            &json!({"messages": [], "function_call": {"name": "x"}}),
            Protocol::Chat
        ));
        assert!(!request_allowed(
            &json!({"messages": [], "n": 2}),
            Protocol::Chat
        ));
        assert!(request_allowed(
            &json!({"messages": [], "n": 1}),
            Protocol::Chat
        ));
    }

    #[test]
    fn gemini_tool_config_only_allows_auto_without_allowlist() {
        assert!(request_allowed(&json!({"contents": []}), Protocol::Gemini));
        assert!(request_allowed(
            &json!({
                "contents": [],
                "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
            }),
            Protocol::Gemini
        ));
        assert!(!request_allowed(
            &json!({
                "contents": [],
                "toolConfig": {"functionCallingConfig": {"mode": "ANY"}},
            }),
            Protocol::Gemini
        ));
        assert!(!request_allowed(
            &json!({
                "contents": [],
                "tool_config": {"function_calling_config": {
                    "mode": "AUTO",
                    "allowed_function_names": ["x"],
                }},
            }),
            Protocol::Gemini
        ));
    }

    #[test]
    fn wire_tool_declarations_match_each_protocol() {
        let chat = exposed(&json!({"messages": []}), Protocol::Chat)
            .body
            .unwrap();
        assert_eq!(chat["tools"][0]["type"], "function");
        assert_eq!(chat["tools"][0]["function"]["name"], IMAGE_GENERATION);
        assert_eq!(
            chat["tools"][0]["function"]["parameters"]["additionalProperties"],
            false
        );

        let messages = exposed(&json!({"messages": []}), Protocol::Messages)
            .body
            .unwrap();
        assert_eq!(messages["tools"][0]["name"], IMAGE_GENERATION);
        assert_eq!(messages["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(
            messages["tools"][0]["input_schema"]["additionalProperties"],
            false
        );

        let gemini = exposed(&json!({"contents": []}), Protocol::Gemini)
            .body
            .unwrap();
        let declaration = &gemini["tools"][0]["function_declarations"][0];
        assert_eq!(declaration["name"], IMAGE_GENERATION);
        assert!(
            declaration["parameters"]
                .get("additionalProperties")
                .is_none()
        );

        for (protocol, request) in [
            (Protocol::Chat, json!({"messages": []})),
            (Protocol::Messages, json!({"messages": []})),
            (Protocol::Gemini, json!({"contents": []})),
        ] {
            let first = exposed(&request, protocol);
            assert_eq!(first.owned, routes());
            let second = exposed(first.body.as_ref().unwrap(), protocol);
            assert!(second.body.is_none());
            assert!(second.owned.is_empty());
        }
    }

    #[test]
    fn connection_hint_uses_explicit_or_embedded_codex_evidence() {
        let codex = "Prefer parsing CODEX_HOME/config.toml (default ~/.codex/config.toml) in memory. Use model_providers[model_provider].base_url and its configured auth (auth.json for API-key login). Keep credentials in memory.";
        let generic = "Prefer the active provider's base URL and authentication in this agent's configuration file.";

        assert_eq!(connection_hint(&json!({}), false), generic);
        assert_eq!(connection_hint(&json!({}), true), codex);

        let request = json!({
            "metadata": {"x-codex-window-id": "thread:1"},
            "litellm_params": {
                "proxy_server_request": {
                    "headers": {"Originator": "Codex Desktop"}
                }
            }
        });
        assert!(codex_client_evidence(&request));
        assert_eq!(connection_hint(&request, false), codex);
    }

    #[test]
    fn audio_guide_names_modes_without_product_branding() {
        let text = guide(AUDIO_GENERATION, &["seed-audio-1.5".into()]);
        assert!(text.starts_with("Audio model IDs: seed-audio-1.5. "));
        assert!(!text.contains("Young Router"));
        for phrase in [
            "SeedAudio modes are options; not every mode needs a video.",
            "`voice_text` generally uses 1-5 reference audios",
            "`voice_video` adds one 4-120s video",
            "`voice_translation` usually uses one video",
            "a prompt alone usually isn't enough",
            "Poll GET /v1/audio/generations/{id}",
            "result_url",
            "WAV/MP3",
            "prefer a local tunnel you run",
            "Cloudflare Tunnel",
            "localhost.run",
            "Pinggy",
            "Litterbox",
            "tmpfile.link",
        ] {
            assert!(text.contains(phrase), "{phrase}");
        }
        assert!(!text.contains("seed-audio-1.5 (voice_video)"));
    }

    #[test]
    fn video_guide_describes_reference_clip_editing_and_json_retry() {
        let text = guide(VIDEO_GENERATION, &["video-model".into()]);
        for phrase in [
            "video-model",
            "first-frame image",
            "identity reference",
            "thing to edit",
            "Wording sets the scope",
            "Identity work has two shapes",
            "300 px per side",
            "videos` limit of 0",
            "compare output frames with both inputs",
            "prefer a local tunnel you run",
            "Cloudflare Tunnel",
            "localhost.run",
            "Pinggy",
            "Litterbox",
            "tmpfile.link",
        ] {
            assert!(text.contains(phrase), "{phrase}");
        }
        let lowered = text.to_lowercase();
        assert!(!lowered.contains("888api"));
        assert!(!lowered.contains("young-router"));
        assert!(!lowered.contains("young router"));
    }

    #[test]
    fn codex_guide_preserves_string_input_and_is_idempotent() {
        let note = format!("{MEDIA_GUIDE_MARKER}\nmanual");
        let request = json!({
            "instructions": "Answer the user.",
            "input": "hello",
        });
        let updated = apply_codex_guide(&request, &note).expect("guide body");
        assert_eq!(updated["instructions"], "Answer the user.");
        assert_eq!(updated["input"][0]["role"], "developer");
        assert_eq!(updated["input"][0]["content"][0]["text"], note);
        assert_eq!(updated["input"][1]["role"], "user");
        assert_eq!(updated["input"][1]["content"], "hello");
        assert!(apply_codex_guide(&updated, &note).is_none());
    }

    #[test]
    fn media_tool_declarations_suppress_their_manual() {
        let chat_tool = json!({
            "type": "function",
            "function": {"name": AUDIO_GENERATION}
        });
        assert!(declares_tool(&chat_tool, AUDIO_GENERATION));
        assert!(!declares_tool(&chat_tool, VIDEO_GENERATION));

        let discovered = json!({
            "input": [{
                "type": "tool_search_output",
                "tools": [{"name": VIDEO_GENERATION}]
            }]
        });
        assert!(
            declared_tools(&discovered)
                .iter()
                .any(|tool| declares_tool(tool, VIDEO_GENERATION))
        );
    }

    #[test]
    fn codex_guide_is_inserted_after_registries_and_is_idempotent() {
        let request = json!({
            "input": [
                {
                    "type": "additional_tools",
                    "tools": [
                        {"type": "namespace", "name": "functions", "tools": []},
                        {"type": "namespace", "name": "collaboration", "tools": []},
                    ],
                },
                {"role": "developer", "content": "Media generation guide: answer the user."},
                {"role": "user", "content": "生成音频"},
            ],
            "instructions": "Answer the user.",
        });
        let available = routes();
        let exposure = expose(
            &request,
            ExposeOptions::new(Protocol::Responses, &available)
                .caller_authorized(true)
                .codex_client(true),
        );
        assert!(exposure.codex_guide);
        assert!(exposure.owned.is_empty());
        let result = exposure.body.expect("guide body");
        assert!(result.get("tools").is_none());
        assert_eq!(result["instructions"], request["instructions"]);
        assert_eq!(result["input"][0], request["input"][0]);
        assert_eq!(result["input"][2], request["input"][1]);
        assert_eq!(result["input"][3], request["input"][2]);
        let guidance = &result["input"][1];
        assert_eq!(guidance["role"], "developer");
        let text = guidance["content"][0]["text"].as_str().unwrap();
        for phrase in [
            "Media tool API guide",
            "config.toml (default",
            "/v1/videos",
            "video-model",
            "first-frame image",
            "identity reference",
            "thing to edit",
            "Wording sets the scope",
            "Identity work has two shapes",
            "300 px per side",
            "videos` limit of 0",
            "Cloudflare Tunnel",
            "localhost.run",
            "Pinggy",
            "Litterbox",
            "tmpfile.link",
            "/v1/audio/generations",
            "audio-model",
            "prefer using the configured media model",
            "GET /v1/audio/generations/{id}",
            "usually best to submit once",
            "result_url",
            "public HTTPS",
        ] {
            assert!(text.contains(phrase), "missing {phrase}");
        }
        assert!(!text.to_ascii_lowercase().contains("young router"));
        assert!(!text.to_ascii_lowercase().contains("young-router"));
        assert_eq!(text.matches("config.toml (default").count(), 1);

        let second = exposed(&result, Protocol::Responses);
        assert!(second.body.is_none());
        assert!(!second.codex_guide);
    }

    #[test]
    fn owned_items_require_an_unqualified_function_call_on_an_owned_route() {
        let routes = routes();
        assert!(is_owned(
            &json!({"type": "function_call", "name": IMAGE_GENERATION}),
            &routes
        ));
        assert!(is_owned(
            &json!({"type": "function_call", "name": VIDEO_GENERATION, "namespace": ""}),
            &routes
        ));
        assert!(!is_owned(
            &json!({"type": "function_call", "name": IMAGE_GENERATION, "namespace": "functions"}),
            &routes
        ));
        assert!(!is_owned(
            &json!({"type": "custom_tool_call", "name": IMAGE_GENERATION}),
            &routes
        ));
        assert!(!is_owned(
            &json!({"type": "function_call", "name": "read_docs"}),
            &routes
        ));
    }

    #[test]
    fn followup_without_client_tools_returns_manual_text() {
        let calls = vec![
            GenerationCall {
                call_id: Some("a".into()),
                id: None,
                name: IMAGE_GENERATION.into(),
            },
            GenerationCall {
                call_id: Some("b".into()),
                id: None,
                name: IMAGE_GENERATION.into(),
            },
        ];
        let request = json!({
            "model": "chat",
            "messages": [],
            "tools": [{"type": "function", "function": {"name": IMAGE_GENERATION}}],
        });
        let plan = build_followup(&calls, &routes(), &request, Protocol::Chat).unwrap();
        let FollowupPlan::Manual(text) = plan else {
            panic!("expected manual");
        };
        assert_eq!(text.matches("Image model IDs: image-model.").count(), 1);
        assert!(text.contains("POST /v1/images/generations"));
    }

    #[test]
    fn responses_followup_keeps_input_registry_and_filters_owned_tools() {
        let tool =
            json!({"type": "function", "name": "read_docs", "parameters": {"type": "object"}});
        let calls = vec![GenerationCall {
            call_id: Some("client_1".into()),
            id: None,
            name: IMAGE_GENERATION.into(),
        }];
        let request = json!({
            "model": "chat",
            "input": [
                {"role": "user", "content": "make media"},
                {"type": "additional_tools", "tools": [{"type": "namespace", "name": "functions", "tools": [tool]}]},
            ],
            "instructions": "brief",
            "parallel_tool_calls": true,
            "reasoning": {"effort": "high"},
            "tools": [tool, {"type": "function", "name": IMAGE_GENERATION}],
        });
        let FollowupPlan::Request(plan) =
            build_followup(&calls, &routes(), &request, Protocol::Responses).unwrap()
        else {
            panic!("expected request");
        };
        let body = plan.body;
        assert_eq!(plan.protocol, Protocol::Responses);
        assert_eq!(body["model"], "chat");
        assert_eq!(body["tools"], json!([tool]));
        assert_eq!(body["stream"], false);
        assert_eq!(body["instructions"], "brief");
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["input"].as_array().unwrap().len(), 4);
        assert_eq!(body["input"][2]["type"], "function_call");
        assert_eq!(body["input"][2]["call_id"], "client_1");
        assert_eq!(body["input"][3]["type"], "function_call_output");
        assert!(
            body["input"][3]["output"]
                .as_str()
                .unwrap()
                .contains("image-model")
        );
    }

    #[test]
    fn input_registry_alone_prevents_manual_followup() {
        let namespace = json!({
            "type":"namespace",
            "name":"functions",
            "tools":[{
                "type":"function",
                "name":"view_image",
                "parameters":{"type":"object"}
            }]
        });
        let call = GenerationCall {
            call_id: Some("guide".into()),
            id: None,
            name: VIDEO_GENERATION.into(),
        };
        for carrier in ["additional_tools", "tool_search_output"] {
            let registry = json!({"type":carrier,"tools":[namespace]});
            let history = json!([{"role":"user","content":"animate this"}, registry]);
            let request = json!({
                "model":"chat",
                "input":history,
                "tools":[
                    {"type":"function","name":IMAGE_GENERATION},
                    {"type":"function","name":VIDEO_GENERATION},
                    {"type":"function","name":AUDIO_GENERATION},
                ],
            });
            let FollowupPlan::Request(plan) =
                build_followup(&[call.clone()], &routes(), &request, Protocol::Responses).unwrap()
            else {
                panic!("registry carrier {carrier} must keep a model follow-up");
            };
            assert_eq!(plan.protocol, Protocol::Responses);
            assert_eq!(plan.body["tools"], json!([]));
            assert_eq!(
                &plan.body["input"].as_array().unwrap()[..2],
                history.as_array().unwrap().as_slice()
            );
            assert_eq!(plan.body["input"][2]["type"], "function_call");
            assert_eq!(plan.body["input"][2]["call_id"], "guide");
            assert_eq!(plan.body["input"][3]["type"], "function_call_output");
        }
    }

    #[test]
    fn followup_builds_each_non_responses_protocol() {
        let call = GenerationCall {
            call_id: None,
            id: Some("tool-id".into()),
            name: VIDEO_GENERATION.into(),
        };

        let chat_request = json!({
            "model": "chat",
            "messages": [{"role": "user", "content": "animate"}],
            "tools": [
                {"type": "function", "function": {"name": "read_docs"}},
                {"type": "function", "function": {"name": VIDEO_GENERATION}},
            ],
        });
        let FollowupPlan::Request(chat) =
            build_followup(&[call.clone()], &routes(), &chat_request, Protocol::Chat).unwrap()
        else {
            panic!("expected chat request");
        };
        assert_eq!(chat.body["tools"][0]["function"]["name"], "read_docs");
        assert_eq!(chat.body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(chat.body["messages"][1]["tool_calls"][0]["id"], "tool-id");
        assert_eq!(chat.body["messages"][2]["role"], "tool");
        assert!(
            chat.body["messages"][2]["content"]
                .as_str()
                .unwrap()
                .contains("video-model")
        );

        let messages_request = json!({
            "model": "claude",
            "max_tokens": 1024,
            "system": "be concise",
            "messages": [{"role": "user", "content": "animate"}],
            "tools": [
                {"name": "read_docs", "input_schema": {"type": "object"}},
                {"name": VIDEO_GENERATION, "input_schema": {"type": "object"}},
            ],
        });
        let FollowupPlan::Request(messages) = build_followup(
            &[call.clone()],
            &routes(),
            &messages_request,
            Protocol::Messages,
        )
        .unwrap() else {
            panic!("expected messages request");
        };
        assert_eq!(messages.body["max_tokens"], 1024);
        assert_eq!(messages.body["system"], "be concise");
        assert_eq!(
            messages.body["messages"][1]["content"][0]["type"],
            "tool_use"
        );
        assert_eq!(
            messages.body["messages"][2]["content"][0]["tool_use_id"],
            "tool-id"
        );

        let gemini_request = json!({
            "model": "gemini",
            "contents": [{"role": "user", "parts": [{"text": "animate"}]}],
            "tools": [
                {"function_declarations": [{"name": "read_docs"}]},
                {"function_declarations": [{"name": VIDEO_GENERATION}]},
            ],
        });
        let FollowupPlan::Request(gemini) =
            build_followup(&[call], &routes(), &gemini_request, Protocol::Gemini).unwrap()
        else {
            panic!("expected gemini request");
        };
        assert_eq!(gemini.body["contents"].as_array().unwrap().len(), 3);
        assert_eq!(
            gemini.body["contents"][1]["parts"][0]["functionCall"]["name"],
            VIDEO_GENERATION
        );
        assert_eq!(
            gemini.body["contents"][2]["parts"][0]["functionResponse"]["name"],
            VIDEO_GENERATION
        );
        assert_eq!(
            gemini.body["tools"][0]["function_declarations"][0]["name"],
            "read_docs"
        );
        assert_eq!(gemini.body["tools"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn generation_calls_parse_all_wire_shapes() {
        let chat = GenerationCall::from_value(&json!({
            "id": "chat-id",
            "type": "function",
            "function": {"name": IMAGE_GENERATION, "arguments": "{}"},
        }))
        .unwrap();
        assert_eq!(chat.id.as_deref(), Some("chat-id"));
        assert_eq!(chat.name, IMAGE_GENERATION);

        let messages = GenerationCall::from_value(&json!({
            "type": "tool_use",
            "id": "message-id",
            "name": VIDEO_GENERATION,
            "input": {},
        }))
        .unwrap();
        assert_eq!(messages.id.as_deref(), Some("message-id"));
        assert_eq!(messages.name, VIDEO_GENERATION);

        let gemini = GenerationCall::from_value(&json!({
            "functionCall": {"name": AUDIO_GENERATION, "args": {}},
        }))
        .unwrap();
        assert_eq!(gemini.name, AUDIO_GENERATION);

        let responses = GenerationCall::from_value(&json!({
            "type": "function_call",
            "call_id": "response-call",
            "name": IMAGE_GENERATION,
            "arguments": "{}",
        }))
        .unwrap();
        assert_eq!(responses.call_id.as_deref(), Some("response-call"));
        assert_eq!(responses.name, IMAGE_GENERATION);
    }

    #[test]
    fn followup_rejects_unknown_routes_and_missing_protocol_fields() {
        let call = GenerationCall {
            call_id: Some("c".into()),
            id: None,
            name: "no_such_route".into(),
        };
        assert_eq!(
            build_followup(&[call], &routes(), &json!({}), Protocol::Chat),
            Err(FollowupBuildError::UnknownRoute("no_such_route".into()))
        );

        let call = GenerationCall {
            call_id: Some("c".into()),
            id: None,
            name: IMAGE_GENERATION.into(),
        };
        let request = json!({
            "model": "chat",
            "messages": [],
            "tools": [{"type": "function", "function": {"name": "client"}}],
        });
        assert_eq!(
            build_followup(&[call], &routes(), &request, Protocol::Messages),
            Err(FollowupBuildError::MissingField("max_tokens"))
        );
    }
}
