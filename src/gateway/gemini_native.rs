//! Native Google Gemini provider wire used by `gemini/...` deployments.
//!
//! LiteLLM serves an ordinary OpenAI/Anthropic-compatible deployment through
//! the Gemini-to-Chat adapter.  A deployment with provider `gemini` instead
//! owns a native `GenerateContent` request and response.  This module builds
//! that upstream request without performing I/O so the gateway can branch on
//! the selected deployment inside its normal routing loop.

use std::sync::LazyLock;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use regex::Regex;
use serde_json::{Map, Value};

use super::gemini_adapter::GeminiAction;
use crate::config::{Config, Route};

const GOOGLE_AI_STUDIO_ROOT: &str = "https://generativelanguage.googleapis.com";

const NATIVE_TOP_LEVEL_FIELDS: [&str; 5] = [
    "safetySettings",
    "toolConfig",
    "cachedContent",
    "labels",
    "continuationToken",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum NativeGeminiError {
    NotNativeRoute,
    MissingModel,
    MissingContents,
    GenerationConfigMustBeObject,
}

impl NativeGeminiError {
    pub(crate) fn status_code(&self) -> StatusCode {
        match self {
            Self::NotNativeRoute => StatusCode::INTERNAL_SERVER_ERROR,
            Self::MissingModel | Self::MissingContents | Self::GenerationConfigMustBeObject => {
                StatusCode::BAD_REQUEST
            }
        }
    }

    pub(crate) fn error_body(&self) -> Value {
        let (message, kind, param, code) = match self {
            Self::NotNativeRoute => (
                "Selected deployment is not a native Gemini route",
                "internal_server_error",
                Value::Null,
                "500",
            ),
            Self::MissingModel => (
                "Native Gemini deployment is missing a provider model",
                "invalid_request_error",
                Value::String("model".into()),
                "400",
            ),
            Self::MissingContents => (
                "agenerate_content: Missing required parameter: 'contents'.",
                "invalid_request_error",
                Value::String("contents".into()),
                "400",
            ),
            Self::GenerationConfigMustBeObject => (
                "generationConfig must be an object",
                "invalid_request_error",
                Value::String("generationConfig".into()),
                "400",
            ),
        };
        serde_json::json!({
            "error": {
                "message": message,
                "type": kind,
                "param": param,
                "code": code,
            }
        })
    }
}

impl std::fmt::Display for NativeGeminiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::NotNativeRoute => "selected deployment is not a native Gemini route",
            Self::MissingModel => "native Gemini deployment is missing a provider model",
            Self::MissingContents => "native Gemini request is missing contents",
            Self::GenerationConfigMustBeObject => "generationConfig must be an object",
        })
    }
}

impl std::error::Error for NativeGeminiError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct NativeGeminiTarget {
    provider_model: String,
    url: String,
    streaming: bool,
}

impl NativeGeminiTarget {
    /// Build the native target for one configured route.  The path model has
    /// already won over a body `model` key before this layer is reached.
    pub(crate) fn for_route(
        config: &Config,
        route: &Route,
        action: GeminiAction,
    ) -> Result<Self, NativeGeminiError> {
        if !route.native_gemini {
            return Err(NativeGeminiError::NotNativeRoute);
        }
        let explicit_base = route_has_explicit_api_base(config, route);
        Self::build(
            provider_model_name(&route.stored_model),
            &route.base,
            explicit_base,
            action,
        )
    }

    pub(crate) fn build(
        provider_model: &str,
        configured_base: &str,
        explicit_base: bool,
        action: GeminiAction,
    ) -> Result<Self, NativeGeminiError> {
        let provider_model = provider_model.trim();
        if provider_model.is_empty() {
            return Err(NativeGeminiError::MissingModel);
        }
        let url = native_url(provider_model, configured_base, explicit_base, action);
        Ok(Self {
            provider_model: provider_model.to_owned(),
            url,
            streaming: action.is_streaming(),
        })
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Provider credentials for Google AI Studio travel in
    /// `x-goog-api-key`; the client's gateway credential must never be used.
    pub(crate) fn headers(&self, provider_key: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if let Ok(value) = HeaderValue::from_str(provider_key.trim())
            && !provider_key.trim().is_empty()
        {
            headers.insert("x-goog-api-key", value);
        }
        headers
    }

    pub(crate) fn request_body(&self, input: &Value) -> Result<Value, NativeGeminiError> {
        request_body(input, &self.provider_model)
    }
}

/// One selected native deployment plus the exact REST body to send to it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NativeGeminiRequest {
    target: NativeGeminiTarget,
    body: Value,
}

impl NativeGeminiRequest {
    pub(crate) fn for_route(
        config: &Config,
        route: &Route,
        action: GeminiAction,
        input: &Value,
    ) -> Result<Self, NativeGeminiError> {
        let target = NativeGeminiTarget::for_route(config, route, action)?;
        let body = target.request_body(input)?;
        Ok(Self { target, body })
    }

    pub(crate) fn target(&self) -> &NativeGeminiTarget {
        &self.target
    }

    pub(crate) fn body(&self) -> &Value {
        &self.body
    }

    pub(crate) fn headers(&self, provider_key: &str) -> HeaderMap {
        self.target.headers(provider_key)
    }
}

/// LiteLLM removes only the `gemini/` routing prefix before the Google GenAI
/// handler sees the deployment model.  Other provider-looking prefixes on a
/// custom `gemini` provider are part of the model id.
pub(crate) fn provider_model_name(stored_model: &str) -> &str {
    let stored = stored_model.trim();
    stored.strip_prefix("gemini/").unwrap_or(stored).trim()
}

/// Reproduce `GoogleGenAIConfig._get_token_and_url` / `get_gemini_url`.
/// `configured_base` is used exactly when the router document supplied one;
/// otherwise Google AI Studio supplies its versioned default URL.  The runtime
/// config parser materializes a Chat default for `gemini/` routes, so callers
/// must pass whether the source document actually contained an `api_base`.
pub(crate) fn native_url(
    provider_model: &str,
    configured_base: &str,
    explicit_base: bool,
    action: GeminiAction,
) -> String {
    let endpoint = action_name(action);
    let mut url = if explicit_base && !configured_base.trim().is_empty() {
        let base = configured_base.trim().trim_end_matches('/');
        format!("{base}/models/{provider_model}:{endpoint}")
    } else {
        let version = google_api_version(provider_model);
        format!("{GOOGLE_AI_STUDIO_ROOT}/{version}/models/{provider_model}:{endpoint}")
    };
    if action.is_streaming() {
        url.push_str("?alt=sse");
    }
    url
}

fn action_name(action: GeminiAction) -> &'static str {
    match action {
        GeminiAction::GenerateContent => "generateContent",
        GeminiAction::StreamGenerateContent => "streamGenerateContent",
    }
}

/// The installed LiteLLM falls back to Gemini 3+ model-name detection when its
/// durable model-cost row does not state `gemini_uses_v1alpha_api`.
pub(crate) fn google_api_version(provider_model: &str) -> &'static str {
    let model_name = provider_model
        .rsplit('/')
        .next()
        .unwrap_or(provider_model)
        .to_ascii_lowercase();
    let fine_tuned = model_name
        .chars()
        .all(|character| character.is_ascii_digit())
        || (provider_model.starts_with("gemini/") && !model_name.starts_with("gemini-"));
    if model_name.is_empty()
        || fine_tuned
        || model_name.starts_with("gemma-")
        || is_pre_gemini_3(&model_name)
    {
        "v1beta"
    } else {
        "v1alpha"
    }
}

/// Rust equivalent of LiteLLM's regex check without look-around support.
/// Gemini 1/2, `exp`, and bare `pro`/`flash` names remain on v1beta; the
/// `-latest` / `-lite-latest` aliases and all newer model ids use v1alpha.
fn is_pre_gemini_3(model_name: &str) -> bool {
    let Some(rest) = model_name.strip_prefix("gemini-") else {
        return false;
    };
    let boundary = |suffix: &str| suffix.is_empty() || suffix.starts_with('-');
    let numbered = rest.strip_prefix('1').or_else(|| rest.strip_prefix('2'));
    if let Some(suffix) = numbered {
        let suffix = if let Some(decimal) = suffix.strip_prefix('.') {
            let digits = decimal.bytes().take_while(u8::is_ascii_digit).count();
            (digits > 0).then(|| &decimal[digits..])
        } else {
            Some(suffix)
        };
        if suffix.is_some_and(boundary) {
            return true;
        }
    }
    for family in ["exp", "pro", "flash"] {
        let Some(suffix) = rest.strip_prefix(family) else {
            continue;
        };
        if !boundary(suffix) {
            return false;
        }
        if family != "exp" && matches!(suffix, "-latest" | "-lite-latest") {
            return false;
        }
        return true;
    }
    false
}

/// Endpoint-side request normalization: the path model is injected into the
/// request document when the body did not provide one.  Generation-tool
/// follow-ups read this `model` field, just as LiteLLM's hook sees it after
/// route resolution.
pub(crate) fn with_public_model(input: &Value, path_model: &str) -> Value {
    let mut request = input.clone();
    if let Some(object) = request.as_object_mut()
        && !object.contains_key("model")
    {
        object.insert("model".into(), Value::String(path_model.to_owned()));
    }
    request
}

/// Whether the router document itself selected the base URL for this route.
/// `Config::parse` supplies a default Chat base when neither the model row nor
/// its provider entry contains one; only the latter case is explicit.
pub(crate) fn route_has_explicit_api_base(config: &Config, route: &Route) -> bool {
    let Some(rows) = config.doc["model_list"].as_array() else {
        return false;
    };
    let providers = config.doc["providers"].as_object();
    for (index, row) in rows.iter().enumerate() {
        let raw_id = crate::providers::scalar_string(&row["model_info"]["id"]);
        let id = if raw_id.trim().is_empty() {
            format!("route-{index}")
        } else {
            raw_id.trim().to_owned()
        };
        if id != route.id {
            continue;
        }
        if !crate::providers::scalar_string(&row["litellm_params"]["api_base"])
            .trim()
            .is_empty()
        {
            return true;
        }
        let provider = crate::providers::scalar_string(&row["model_info"]["provider"]);
        return providers
            .and_then(|providers| providers.get(provider.trim()))
            .is_some_and(|provider| {
                !crate::providers::scalar_string(&provider["api_base"])
                    .trim()
                    .is_empty()
            });
    }
    false
}

/// Convert the public Gemini body into the exact native request shape built by
/// LiteLLM's `GoogleGenAIConfig` plus `GenerateContentHelper`.
///
/// The output intentionally includes `tools: null` and an empty
/// `generationConfig` when those inputs were omitted, because the installed
/// LiteLLM sends those keys verbatim.  Top-level fields outside Google's
/// native request allowlist and internal routing metadata are dropped.
pub(crate) fn request_body(
    input: &Value,
    provider_model: &str,
) -> Result<Value, NativeGeminiError> {
    let Some(object) = input.as_object() else {
        return Err(NativeGeminiError::MissingContents);
    };
    let Some(contents) = object.get("contents") else {
        return Err(NativeGeminiError::MissingContents);
    };
    let provider_model = provider_model.trim();
    if provider_model.is_empty() {
        return Err(NativeGeminiError::MissingModel);
    }

    let config = selected_config(object);
    let mut generation_config = map_generation_config(config)?;
    normalize_response_schema(&mut generation_config, provider_model);

    let mut output = Map::new();
    output.insert("model".into(), Value::String(provider_model.to_owned()));
    output.insert("contents".into(), contents.clone());
    output.insert(
        "tools".into(),
        object.get("tools").cloned().unwrap_or(Value::Null),
    );
    output.insert("generationConfig".into(), Value::Object(generation_config));
    if let Some(system_instruction) =
        first_truthy(object, &["systemInstruction", "system_instruction"])
    {
        output.insert("systemInstruction".into(), system_instruction.clone());
    }
    for field in NATIVE_TOP_LEVEL_FIELDS {
        if let Some(value) = object.get(field) {
            output.insert(field.into(), value.clone());
        }
    }
    // `extra_body` is merged after the native allowlist by LiteLLM and wins
    // on collisions.  LiteLLM preserves a built `functionCallingConfig` when
    // the caller only adds non-choice fields to `toolConfig`.
    if let Some(extra) = object.get("extra_body").and_then(Value::as_object) {
        for (key, value) in extra {
            if key == "toolConfig" {
                if let Some(merged) = merge_tool_config(output.get("toolConfig"), value) {
                    output.insert(key.clone(), merged);
                    continue;
                }
            }
            output.insert(key.clone(), value.clone());
        }
    }
    Ok(Value::Object(output))
}

fn selected_config(object: &Map<String, Value>) -> Option<&Value> {
    ["config", "generationConfig", "generation_config"]
        .into_iter()
        .filter_map(|key| object.get(key))
        .find(|value| python_truthy(value))
}

fn map_generation_config(config: Option<&Value>) -> Result<Map<String, Value>, NativeGeminiError> {
    let entries = match config {
        None => return Ok(Map::new()),
        Some(Value::Object(entries)) => entries,
        Some(_) => return Err(NativeGeminiError::GenerationConfigMustBeObject),
    };
    let mut mapped = Map::new();
    for (key, value) in entries {
        let param_snake = camel_to_snake(key);
        let param_camel = snake_to_camel(key);
        let supported = GENERATION_CONFIG_KEYS.contains(&key.as_str())
            || GENERATION_CONFIG_KEYS.contains(&param_snake.as_str())
            || GENERATION_CONFIG_KEYS.contains(&param_camel.as_str());
        if supported {
            let output_key = if key != &param_camel {
                param_camel
            } else {
                key.clone()
            };
            mapped.insert(output_key, value.clone());
        }
    }
    Ok(mapped)
}

/// `GoogleGenAIConfig.get_supported_generate_content_optional_params` accepts
/// both snake_case and camelCase and always emits LiteLLM's `snake_to_camel`
/// spelling.
const GENERATION_CONFIG_KEYS: [&str; 30] = [
    "http_options",
    "system_instruction",
    "temperature",
    "top_p",
    "top_k",
    "candidate_count",
    "max_output_tokens",
    "stop_sequences",
    "response_logprobs",
    "logprobs",
    "presence_penalty",
    "frequency_penalty",
    "seed",
    "response_mime_type",
    "response_schema",
    "response_json_schema",
    "routing_config",
    "model_selection_config",
    "safety_settings",
    "tools",
    "tool_config",
    "labels",
    "cached_content",
    "response_modalities",
    "media_resolution",
    "speech_config",
    "audio_timestamp",
    "automatic_function_calling",
    "thinking_config",
    "image_config",
];

fn snake_to_camel(value: &str) -> String {
    let mut components = value.split('_');
    let mut output = components.next().unwrap_or_default().to_owned();
    for component in components {
        let mut characters = component.chars();
        if let Some(first) = characters.next() {
            output.extend(first.to_uppercase());
            output.extend(characters.flat_map(char::to_lowercase));
        }
    }
    output
}

fn camel_to_snake(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 4);
    for (index, character) in value.chars().enumerate() {
        if character.is_ascii_uppercase() && index > 0 {
            output.push('_');
        }
        output.extend(character.to_lowercase());
    }
    output
}

fn normalize_response_schema(config: &mut Map<String, Value>, provider_model: &str) {
    let Some(schema) = config.get("responseSchema") else {
        return;
    };
    if !schema.is_object() {
        return;
    }
    if supports_response_json_schema(provider_model) {
        if config.contains_key("responseJsonSchema") {
            config.remove("responseSchema");
        } else if let Some(schema) = config.remove("responseSchema") {
            config.insert("responseJsonSchema".into(), schema);
        }
    } else {
        config.remove("responseJsonSchema");
        // The pre-JSON-schema branch also runs LiteLLM's Vertex schema
        // normalizer on responseSchema.  Keep the native schema intact until
        // that model-family transformation is needed by a configured route.
    }
}

fn merge_tool_config(built: Option<&Value>, caller: &Value) -> Option<Value> {
    let built = built?.as_object()?;
    let caller = caller.as_object()?;
    let built_calling = built.get("functionCallingConfig")?.as_object()?;
    let caller_calling = caller.get("functionCallingConfig")?.as_object()?;
    if ["mode", "allowedFunctionNames", "allowed_function_names"]
        .iter()
        .any(|key| caller_calling.contains_key(*key))
    {
        return None;
    }
    let mut merged = built.clone();
    for (key, value) in caller {
        merged.insert(key.clone(), value.clone());
    }
    let mut calling = built_calling.clone();
    for (key, value) in caller_calling {
        calling.insert(key.clone(), value.clone());
    }
    merged.insert("functionCallingConfig".into(), Value::Object(calling));
    Some(Value::Object(merged))
}

fn supports_response_json_schema(provider_model: &str) -> bool {
    static MODEL_TAKES_JSON_SCHEMA: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"gemini-(?:[2-9]|[1-9]\d+)(?:\.|-)").expect("valid Gemini version pattern")
    });
    MODEL_TAKES_JSON_SCHEMA.is_match(&provider_model.to_ascii_lowercase())
}

fn first_truthy<'a>(object: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find(|value| python_truthy(value))
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// LiteLLM's native non-streaming response path renames Gemini's historical
/// `citationSources` key to the SDK spelling `citations`; everything else is
/// returned as Google sent it.  Native SSE already uses the Gemini wire, so
/// it must bypass `ChatToGeminiSse` and be passed to the Gemini stream layer
/// unchanged (and never receives an OpenAI `[DONE]` frame).
pub(crate) fn normalize_response(response: &mut Value) {
    let Some(candidates) = response.get_mut("candidates").and_then(Value::as_array_mut) else {
        return;
    };
    for candidate in candidates {
        let Some(metadata) = candidate
            .get_mut("citationMetadata")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if let Some(sources) = metadata.remove("citationSources") {
            metadata.insert("citations".into(), sources);
        }
    }
}

/// Whether a decoded payload is already on the native GenerateContent wire.
/// Follow-up dispatch uses this to avoid running the Chat-to-Gemini adapter
/// over a native route's direct response.
pub(crate) fn is_generate_content_response(response: &Value) -> bool {
    response.get("candidates").is_some_and(Value::is_array)
        || response.get("promptFeedback").is_some_and(Value::is_object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_model_strips_only_the_gemini_transport_prefix() {
        assert_eq!(
            provider_model_name("gemini/gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
        assert_eq!(
            provider_model_name("gemini/models/gemini-4-neon"),
            "models/gemini-4-neon"
        );
        assert_eq!(provider_model_name("openai/foo"), "openai/foo");
        assert_eq!(provider_model_name(" gemini/model "), "model");
    }

    #[test]
    fn urls_match_the_installed_google_genai_config() {
        assert_eq!(
            native_url(
                "gemini-2.5-flash",
                "https://generativelanguage.googleapis.com/v1beta/openai",
                false,
                GeminiAction::GenerateContent,
            ),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert_eq!(
            native_url(
                "gemini-4-neon",
                "ignored-default",
                false,
                GeminiAction::StreamGenerateContent,
            ),
            "https://generativelanguage.googleapis.com/v1alpha/models/gemini-4-neon:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            native_url(
                "gemini-2.5-flash",
                "https://custom.test/v1beta/",
                true,
                GeminiAction::StreamGenerateContent,
            ),
            "https://custom.test/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        // Explicit custom bases are joined verbatim by LiteLLM, including a
        // `models/` segment that the deployment model already contains.
        assert_eq!(
            native_url(
                "models/gemini-4-neon",
                "https://custom.test/v1beta",
                true,
                GeminiAction::GenerateContent,
            ),
            "https://custom.test/v1beta/models/models/gemini-4-neon:generateContent"
        );
    }

    #[test]
    fn google_api_version_matches_litellm_model_family_fallback() {
        for model in [
            "gemini-1.5-pro",
            "gemini-2",
            "gemini-2.5-flash",
            "gemini-pro",
            "gemini-flash",
            "gemini-exp-1206",
            "gemma-3-27b",
            "123456",
            "gemini/123456",
        ] {
            assert_eq!(google_api_version(model), "v1beta", "{model}");
        }
        for model in [
            "gemini-3-pro-preview",
            "gemini-4-neon",
            "models/gemini-4-neon",
            "gemini-pro-latest",
            "gemini-flash-latest",
            "gemini-flash-lite-latest",
            "Gemini-4-Neon",
        ] {
            assert_eq!(google_api_version(model), "v1alpha", "{model}");
        }
    }

    #[test]
    fn headers_use_the_provider_google_key() {
        let target =
            NativeGeminiTarget::build("gemini-2.5-flash", "", false, GeminiAction::GenerateContent)
                .unwrap();
        let headers = target.headers("provider-secret");
        assert!(!target.is_streaming());
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(headers["x-goog-api-key"], "provider-secret");
        assert!(!headers.contains_key(header::AUTHORIZATION));
        assert!(!target.headers("").contains_key("x-goog-api-key"));
    }

    #[test]
    fn request_body_matches_native_google_transform_and_strips_transport_fields() {
        let body = json!({
            "model": "public-group",
            "stream": true,
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "tools": [{"function_declarations": [{"name": "image_generation"}]}],
            "generationConfig": {
                "temperature": 0.25,
                "max_output_tokens": 32,
                "top_p": 0.8,
                "response_mime_type": "application/json",
                "response_schema": {"type": "object"},
                "unknown_field": true
            },
            "system_instruction": {"parts": [{"text": "system"}]},
            "safetySettings": [{"category": "HARM_CATEGORY_DANGER", "threshold": "BLOCK_NONE"}],
            "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
            "proxy_server_request": {"headers": {"authorization": "Bearer client"}},
            "litellm_metadata": {"secret": "internal"},
            "_young_router_system_prompt_guard": {"marker": "SYSVERIFY"},
            "extra_body": {"labels": {"route": "native"}}
        });

        let output = request_body(&body, "gemini-2.5-flash").unwrap();
        assert_eq!(
            output,
            json!({
                "model": "gemini-2.5-flash",
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "tools": [{"function_declarations": [{"name": "image_generation"}]}],
                "generationConfig": {
                    "temperature": 0.25,
                    "maxOutputTokens": 32,
                    "topP": 0.8,
                    "responseMimeType": "application/json",
                    "responseJsonSchema": {"type": "object"}
                },
                "systemInstruction": {"parts": [{"text": "system"}]},
                "safetySettings": [{"category": "HARM_CATEGORY_DANGER", "threshold": "BLOCK_NONE"}],
                "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
                "labels": {"route": "native"}
            })
        );
        let serialized = output.to_string();
        assert!(!serialized.contains("proxy_server_request"));
        assert!(!serialized.contains("provider-secret"));
        assert!(!serialized.contains("_young_router"));
        assert!(!serialized.contains("\"stream\""));
    }

    #[test]
    fn request_body_preserves_litellm_defaults_and_python_truthiness() {
        let output = request_body(
            &json!({
                "contents": {"role": "user", "parts": [{"text": "hi"}]},
                "config": {},
                "generationConfig": {"temperature": false, "topK": 4}
            }),
            "gemini-2.5-flash",
        )
        .unwrap();
        assert_eq!(
            output,
            json!({
                "model": "gemini-2.5-flash",
                "contents": {"role": "user", "parts": [{"text": "hi"}]},
                "tools": null,
                "generationConfig": {"temperature": false, "topK": 4}
            })
        );
    }

    #[test]
    fn request_body_uses_exact_litellm_key_normalization_and_tool_config_merge() {
        let output = request_body(
            &json!({
                "contents": [],
                "generationConfig": {
                    "response_mime_type": "application/json",
                    "max_output_tokens": 12,
                    "HTTPOptions": {"timeout": 1},
                    "thinking_config": {"thinkingBudget": 8},
                    "system_instruction": {"parts": [{"text": "inside"}]}
                },
                "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
                "extra_body": {
                    "toolConfig": {"functionCallingConfig": {"streamFunctionCallArguments": true}}
                }
            }),
            "gemini-2.5-flash",
        )
        .unwrap();
        assert_eq!(
            output["generationConfig"],
            json!({
                "responseMimeType": "application/json",
                "maxOutputTokens": 12,
                "thinkingConfig": {"thinkingBudget": 8},
                "systemInstruction": {"parts": [{"text": "inside"}]}
            })
        );
        assert_eq!(
            output["toolConfig"],
            json!({"functionCallingConfig": {
                "mode": "AUTO",
                "streamFunctionCallArguments": true
            }})
        );

        let caller_choice = request_body(
            &json!({
                "contents": [],
                "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
                "extra_body": {
                    "toolConfig": {"functionCallingConfig": {"mode": "ANY"}}
                }
            }),
            "gemini-2.5-flash",
        )
        .unwrap();
        assert_eq!(
            caller_choice["toolConfig"],
            json!({"functionCallingConfig": {"mode": "ANY"}})
        );
    }

    #[test]
    fn response_schema_keeps_existing_json_schema_and_non_object_values() {
        let pre_json_only = request_body(
            &json!({
                "contents": [],
                "generationConfig": {
                    "responseJsonSchema": {"type": "object"}
                }
            }),
            "gemini-1.5-pro",
        )
        .unwrap();
        assert_eq!(
            pre_json_only["generationConfig"]["responseJsonSchema"],
            json!({"type": "object"})
        );

        let non_object = request_body(
            &json!({
                "contents": [],
                "generationConfig": {"responseSchema": "not-a-schema"}
            }),
            "gemini-2.5-flash",
        )
        .unwrap();
        assert_eq!(
            non_object["generationConfig"],
            json!({"responseSchema": "not-a-schema"})
        );
    }

    #[test]
    fn path_model_is_added_for_generation_followup_without_overwriting_body_model() {
        let added = with_public_model(
            &json!({"contents": [], "tools": [{"function_declarations": []}]}),
            "PublicGemini",
        );
        assert_eq!(added["model"], "PublicGemini");
        let preserved = with_public_model(
            &json!({"model": "BodyModel", "contents": []}),
            "PublicGemini",
        );
        assert_eq!(preserved["model"], "BodyModel");
        assert!(is_generate_content_response(&json!({"candidates": []})));
        assert!(is_generate_content_response(&json!({"promptFeedback": {}})));
        assert!(!is_generate_content_response(&json!({"choices": []})));
    }

    #[test]
    fn route_base_explicitness_survives_the_chat_default_materialization() {
        let implicit = Config::parse(
            r#"general_settings: {master_key: client}
providers:
  p: {enabled: true, api_keys: [{name: K, value: secret}], x-young-router-provider-source: {kind: custom}}
model_list:
  - model_name: G
    litellm_params: {model: gemini/gemini-2.5-flash, api_key: secret}
    model_info: {id: 11111111, provider: p}
"#,
        )
        .unwrap();
        assert_eq!(
            implicit.routes[0].base,
            "https://generativelanguage.googleapis.com/v1beta/openai"
        );
        assert!(implicit.routes[0].native_gemini);
        assert!(!route_has_explicit_api_base(&implicit, &implicit.routes[0]));
        let target = NativeGeminiTarget::for_route(
            &implicit,
            &implicit.routes[0],
            GeminiAction::GenerateContent,
        )
        .unwrap();
        assert_eq!(
            target.url(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );

        let explicit = Config::parse(
            r#"general_settings: {master_key: client}
providers:
  p: {enabled: true, api_base: https://relay.test/v1beta, api_keys: [{name: K, value: secret}], x-young-router-provider-source: {kind: custom}}
model_list:
  - model_name: G
    litellm_params: {model: gemini/gemini-2.5-flash, api_key: secret}
    model_info: {id: 22222222, provider: p}
"#,
        )
        .unwrap();
        assert!(route_has_explicit_api_base(&explicit, &explicit.routes[0]));
        assert_eq!(
            NativeGeminiTarget::for_route(
                &explicit,
                &explicit.routes[0],
                GeminiAction::StreamGenerateContent,
            )
            .unwrap()
            .url(),
            "https://relay.test/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );

        let request = NativeGeminiRequest::for_route(
            &explicit,
            &explicit.routes[0],
            GeminiAction::GenerateContent,
            &json!({"contents": [{"parts": [{"text": "hi"}]}]}),
        )
        .unwrap();
        assert_eq!(
            request.target().url(),
            "https://relay.test/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert_eq!(request.body()["model"], "gemini-2.5-flash");
        assert_eq!(
            request.headers("provider-secret")["x-goog-api-key"],
            "provider-secret"
        );
    }

    #[test]
    fn native_response_keeps_google_shape_and_renames_citations_only() {
        let mut response = json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": "answer"}]},
                "finishReason": "STOP",
                "citationMetadata": {
                    "citationSources": [{"uri": "https://example.test"}]
                }
            }],
            "usageMetadata": {
                "promptTokenCount": 2,
                "candidatesTokenCount": 3,
                "totalTokenCount": 5
            }
        });
        normalize_response(&mut response);
        assert_eq!(
            response["candidates"][0]["content"]["parts"][0]["text"],
            "answer"
        );
        assert!(response["candidates"][0]["citationMetadata"]["citationSources"].is_null());
        assert_eq!(
            response["candidates"][0]["citationMetadata"]["citations"][0]["uri"],
            "https://example.test"
        );
    }

    #[test]
    fn native_request_reports_missing_contents_invalid_config_and_model() {
        assert_eq!(
            request_body(&json!({}), "gemini-2.5-flash"),
            Err(NativeGeminiError::MissingContents)
        );
        assert_eq!(
            request_body(
                &json!({"contents": [], "generationConfig": "not-an-object"}),
                "gemini-2.5-flash"
            ),
            Err(NativeGeminiError::GenerationConfigMustBeObject)
        );
        assert_eq!(
            request_body(&json!({"contents": []}), ""),
            Err(NativeGeminiError::MissingModel)
        );
        assert_eq!(
            NativeGeminiError::GenerationConfigMustBeObject.status_code(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            NativeGeminiError::GenerationConfigMustBeObject.error_body()["error"]["param"],
            "generationConfig"
        );
    }
}
