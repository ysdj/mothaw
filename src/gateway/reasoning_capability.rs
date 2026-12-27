use serde_json::{Map, Value, json};

pub(crate) fn runtime_config_path_from(
    worker_config: Option<&str>,
    runtime_config: Option<&str>,
    config_file: Option<&str>,
) -> String {
    if let Some(raw) = worker_config
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && let Ok(value) = serde_json::from_str::<Value>(raw)
        && let Some(path) = value.get("config").and_then(Value::as_str)
        && !path.trim().is_empty()
    {
        return path.trim().to_owned();
    }
    for value in [runtime_config, config_file] {
        if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
            return value.to_owned();
        }
    }
    String::new()
}

pub(crate) fn runtime_config_path() -> String {
    runtime_config_path_from(
        std::env::var("WORKER_CONFIG").ok().as_deref(),
        std::env::var("LITELLM_RUNTIME_CONFIG").ok().as_deref(),
        std::env::var("LITELLM_CONFIG_FILE").ok().as_deref(),
    )
}

fn python_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Number(value)) => value.to_string(),
        Some(value) => value.to_string(),
    }
}

pub(crate) fn register_document(document: &Value, cost: &mut Map<String, Value>) -> usize {
    let Some(deployments) = document.get("model_list").and_then(Value::as_array) else {
        return 0;
    };
    let mut registered = 0;
    for deployment in deployments {
        let Some(deployment) = deployment.as_object() else {
            continue;
        };
        let params = deployment
            .get("litellm_params")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let model = python_string(params.get("model"));
        let model = model.trim();
        if model.is_empty() {
            continue;
        }
        let (adapter, name) = model.split_once('/').unwrap_or(("openai", model));
        let is_image = name.to_lowercase().contains("image");
        let entry = cost.get(name).and_then(Value::as_object).cloned();
        if entry.as_ref().is_some_and(|entry| {
            entry.get("supports_reasoning").and_then(Value::as_bool) == Some(true)
                && (is_image
                    || entry.get("litellm_provider").is_none_or(Value::is_null)
                    || entry.get("litellm_provider").and_then(Value::as_str) == Some(adapter))
        }) {
            continue;
        }
        let mut target = entry.unwrap_or_default();
        target.insert("supports_reasoning".to_owned(), Value::Bool(true));
        if !is_image {
            target.insert("supports_native_streaming".to_owned(), Value::Bool(true));
            target.insert(
                "litellm_provider".to_owned(),
                Value::String(adapter.to_owned()),
            );
        }
        cost.insert(name.to_owned(), Value::Object(target));
        registered += 1;
    }
    registered
}

pub(crate) fn register(config_path: &str, cost: &mut Map<String, Value>) -> usize {
    if config_path.is_empty() {
        return 0;
    }
    let Ok(raw) = std::fs::read_to_string(config_path) else {
        return 0;
    };
    let Ok(document) = serde_yaml::from_str::<Value>(&raw) else {
        return 0;
    };
    register_document(&document, cost)
}

/// The answer the original ``_install_openai_responses_fake_stream_patch``
/// takes from the same global ``litellm.model_cost`` map this module writes.
///
/// ``OpenAIResponsesAPIConfig.should_fake_stream`` falls back to
/// ``supports_native_streaming``, which for a relay's bare id cannot infer a
/// provider and makes LiteLLM slice a completed body into events.  The patch
/// short-circuits that for a model this module registered:
/// ``stream is True``, ``model`` a string, the bare id after the last `/`
/// carrying a dict entry whose ``supports_native_streaming`` is exactly True.
/// ``Some(false)`` is that registered answer (do not fake the stream);
/// ``None`` means the patch leaves the question to LiteLLM's own answer.
pub(crate) fn registered_native_streaming(
    cost: &Map<String, Value>,
    model: &Value,
    stream: &Value,
) -> Option<bool> {
    if stream != &Value::Bool(true) {
        return None;
    }
    let model = model.as_str()?;
    let name = model.rsplit('/').next().unwrap_or(model);
    let entry = cost.get(name)?.as_object()?;
    (entry.get("supports_native_streaming") == Some(&Value::Bool(true))).then_some(false)
}

/// The answers the original ``_install_openai_responses_fake_stream_patch``
/// writes for one ``should_fake_stream`` call: whether to fake the stream and
/// which branch produced the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FakeStreamDecision {
    pub fake: bool,
    pub source: &'static str,
}

/// The local LiteLLM cost map (``LITELLM_LOCAL_MODEL_COST_MAP=true`` in the
/// launcher) entries that explicitly deny native streaming. These are the
/// only known models for which ``supports_native_streaming()`` answers
/// False; every other known entry defaults to True.
const LITELLM_NATIVE_STREAMING_DISABLED: [&str; 4] = [
    "gpt-5-pro",
    "gpt-5-pro-2025-10-06",
    "o1-pro",
    "o1-pro-2025-03-19",
];

/// The in-process ``litellm.model_cost`` this gateway starts from: the
/// local cost map's explicit non-streaming entries followed by every
/// configured route this module registers.
pub(crate) fn model_cost(document: &Value) -> Map<String, Value> {
    let mut cost = Map::new();
    for name in LITELLM_NATIVE_STREAMING_DISABLED {
        cost.insert(
            name.to_owned(),
            json!({
                "supports_reasoning": true,
                "supports_native_streaming": false,
                "litellm_provider": "openai",
            }),
        );
    }
    register_document(document, &mut cost);
    cost
}

/// LiteLLM's own ``OpenAIResponsesAPIConfig.should_fake_stream`` when the
/// patch does not short-circuit: only an explicit ``supports_native_streaming
/// is False`` model (or one ``supports_native_streaming()`` cannot resolve)
/// is faked.
fn litellm_should_fake_stream(cost: &Map<String, Value>, model: &Value, stream: bool) -> bool {
    if !stream {
        return false;
    }
    let Some(model) = model.as_str() else {
        return false;
    };
    let name = model.rsplit('/').next().unwrap_or(model);
    let Some(entry) = cost.get(name).and_then(Value::as_object) else {
        // ``supports_native_streaming`` swallows its provider/model lookup
        // failure and returns False, which ``is False`` turns into a fake.
        return true;
    };
    match entry.get("supports_native_streaming") {
        Some(Value::Bool(false)) => true,
        Some(Value::Null) | None => false,
        Some(_) => false,
    }
}

/// The patched ``should_fake_stream``: a registered route whose
/// ``supports_native_streaming`` is exactly True is answered here before
/// LiteLLM's provider inference can fake it; every other call falls back to
/// LiteLLM's own answer.
pub(crate) fn should_fake_stream(
    cost: &Map<String, Value>,
    model: &Value,
    stream: &Value,
) -> FakeStreamDecision {
    if registered_native_streaming(cost, model, stream) == Some(false) {
        return FakeStreamDecision {
            fake: false,
            source: "registered-native-streaming",
        };
    }
    FakeStreamDecision {
        fake: litellm_should_fake_stream(cost, model, stream == &Value::Bool(true)),
        source: "litellm",
    }
}

/// The SSE body LiteLLM's ``MockResponsesAPIStreamingIterator`` emits for a
/// completed non-stream Responses body: ``output_text.delta`` events of five
/// characters sliced from the message content, then ``response.completed``
/// carrying the response, then the ``[DONE]`` terminator.
pub(crate) fn fake_stream_sse(body: &Value) -> Option<String> {
    let id = body.get("id")?.as_str()?;
    let mut text = String::new();
    for item in body
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        for part in item
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(part_text) = part.get("text").and_then(Value::as_str) {
                text.push_str(part_text);
            }
        }
    }
    let characters: Vec<char> = text.chars().collect();
    let mut sse = String::new();
    for chunk in characters.chunks(5) {
        let delta: String = chunk.iter().collect();
        let event = json!({
            "type": "response.output_text.delta",
            "item_id": id,
            "output_index": 0,
            "content_index": 0,
            "delta": delta,
        });
        sse.push_str("data: ");
        sse.push_str(&event.to_string());
        sse.push_str("\n\n");
    }
    let completed = json!({"type": "response.completed", "response": body});
    sse.push_str("data: ");
    sse.push_str(&completed.to_string());
    sse.push_str("\n\ndata: [DONE]\n\n");
    Some(sse)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_routes_are_registered_as_reasoning_and_native_streaming() {
        let document =
            json!({"model_list": [{"litellm_params": {"model": "openai/deepseek-v4.1-flash"}}]});
        let mut cost = Map::new();
        assert_eq!(register_document(&document, &mut cost), 1);
        assert_eq!(cost["deepseek-v4.1-flash"]["supports_reasoning"], true);
        assert_eq!(
            cost["deepseek-v4.1-flash"]["supports_native_streaming"],
            true
        );
        assert_eq!(cost["deepseek-v4.1-flash"]["litellm_provider"], "openai");
    }

    #[test]
    fn a_known_reasoning_entry_is_left_alone_and_provider_mismatch_is_realigned() {
        let mut cost = json!({"gpt-4o": {"supports_reasoning": true}})
            .as_object()
            .unwrap()
            .clone();
        let doc = json!({"model_list": [
            {"litellm_params": {"model": "openai/gpt-4o"}},
            {"litellm_params": {"model": "openai/deepseek-flash"}}
        ]});
        cost.insert(
            "deepseek-flash".to_owned(),
            json!({"supports_reasoning": true, "supports_native_streaming": true, "litellm_provider": "deepseek"}),
        );
        assert_eq!(register_document(&doc, &mut cost), 1);
        assert_eq!(cost["gpt-4o"], json!({"supports_reasoning": true}));
        assert_eq!(cost["deepseek-flash"]["litellm_provider"], "openai");
    }

    #[test]
    fn image_routes_get_reasoning_but_do_not_force_native_streaming() {
        let doc = json!({"model_list": [{"litellm_params": {"model": "openai/text-image-1"}}]});
        let mut cost = Map::new();
        assert_eq!(register_document(&doc, &mut cost), 1);
        assert_eq!(cost["text-image-1"]["supports_reasoning"], true);
        assert!(
            cost["text-image-1"]
                .get("supports_native_streaming")
                .is_none()
        );
        assert!(cost["text-image-1"].get("litellm_provider").is_none());
    }

    #[test]
    fn bad_or_missing_documents_register_nothing() {
        let mut cost = Map::new();
        assert_eq!(register("/nonexistent.yaml", &mut cost), 0);
        assert_eq!(register("", &mut cost), 0);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.yaml");
        std::fs::write(&path, "model_list: [unclosed\n").unwrap();
        assert_eq!(register(path.to_str().unwrap(), &mut cost), 0);
    }

    #[test]
    fn runtime_config_path_follows_worker_config_then_runtime_config_then_config_file() {
        assert_eq!(
            runtime_config_path_from(
                Some(r#"{"config":"/private/runtime/config.yaml"}"#),
                None,
                None
            ),
            "/private/runtime/config.yaml"
        );
        assert_eq!(
            runtime_config_path_from(
                Some("bad json"),
                Some("/runtime/config.yaml"),
                Some("/config.yaml")
            ),
            "/runtime/config.yaml"
        );
        assert_eq!(
            runtime_config_path_from(None, None, Some("/config.yaml")),
            "/config.yaml"
        );
        assert_eq!(runtime_config_path_from(None, None, None), "");
    }

    #[test]
    fn a_registered_relay_is_answered_native_streaming_for_every_provider_prefix() {
        let cost = json!({
            "deepseek-v4.1-flash": {"supports_native_streaming": true},
            "non-streaming-model": {"supports_native_streaming": false}
        })
        .as_object()
        .unwrap()
        .clone();
        for model in [
            json!("deepseek-v4.1-flash"),
            json!("deepseek/deepseek-v4.1-flash"),
            json!("openai/deepseek-v4.1-flash"),
        ] {
            assert_eq!(
                registered_native_streaming(&cost, &model, &json!(true)),
                Some(false)
            );
        }
        assert_eq!(
            registered_native_streaming(&cost, &json!("non-streaming-model"), &json!(true)),
            None
        );
        assert_eq!(
            registered_native_streaming(&cost, &json!("not-registered"), &json!(true)),
            None
        );
        assert_eq!(
            registered_native_streaming(&cost, &json!("deepseek-v4.1-flash"), &json!(false)),
            None
        );
        assert_eq!(
            registered_native_streaming(&cost, &json!(null), &json!(true)),
            None
        );
    }

    #[test]
    fn an_explicit_non_streaming_known_model_still_gets_litells_fake_answer() {
        for name in [
            "gpt-5-pro",
            "gpt-5-pro-2025-10-06",
            "o1-pro",
            "o1-pro-2025-03-19",
        ] {
            let document =
                json!({"model_list": [{"litellm_params": {"model": format!("openai/{name}")}}]});
            let cost = model_cost(&document);
            assert_eq!(cost[name]["supports_native_streaming"], false);
            assert_eq!(
                should_fake_stream(&cost, &json!(format!("openai/{name}")), &json!(true)),
                FakeStreamDecision {
                    fake: true,
                    source: "litellm"
                }
            );
        }
    }

    #[test]
    fn a_configured_unknown_route_is_answered_native_streaming() {
        let document =
            json!({"model_list": [{"litellm_params": {"model": "openai/deepseek-v4.1-flash"}}]});
        let cost = model_cost(&document);
        assert_eq!(
            should_fake_stream(&cost, &json!("openai/deepseek-v4.1-flash"), &json!(true)),
            FakeStreamDecision {
                fake: false,
                source: "registered-native-streaming"
            }
        );
    }

    #[test]
    fn an_unregistered_route_falls_back_to_litells_own_answer() {
        let cost = model_cost(&json!({"model_list": []}));
        assert_eq!(
            should_fake_stream(&cost, &json!("openai/not-registered"), &json!(true)),
            FakeStreamDecision {
                fake: true,
                source: "litellm"
            }
        );
        assert_eq!(
            should_fake_stream(&cost, &json!("openai/gpt-5-pro"), &json!(false)),
            FakeStreamDecision {
                fake: false,
                source: "litellm"
            }
        );
        assert_eq!(
            should_fake_stream(&cost, &json!(null), &json!(true)),
            FakeStreamDecision {
                fake: false,
                source: "litellm"
            }
        );
    }

    #[test]
    fn a_provider_prefixed_known_entry_is_realigned_and_not_faked() {
        let document = json!({"model_list": [{"litellm_params": {"model": "deepseek/gpt-5-pro"}}]});
        let cost = model_cost(&document);
        assert_eq!(cost["gpt-5-pro"]["supports_native_streaming"], true);
        assert_eq!(cost["gpt-5-pro"]["litellm_provider"], "deepseek");
        assert_eq!(
            should_fake_stream(&cost, &json!("deepseek/gpt-5-pro"), &json!(true)),
            FakeStreamDecision {
                fake: false,
                source: "registered-native-streaming"
            }
        );
    }

    #[test]
    fn the_fake_stream_slices_message_text_in_five_character_deltas_then_completes() {
        let body = json!({
            "id": "resp_abc",
            "object": "response",
            "status": "completed",
            "output": [{
                "type": "message",
                "content": [{"type": "output_text", "text": "Hello world, this is a test."}]
            }]
        });
        let sse = fake_stream_sse(&body).unwrap();
        let frames: Vec<&str> = sse.trim_end().split("\n\n").collect();
        assert_eq!(frames.len(), 8);
        assert_eq!(
            frames[6],
            format!(
                "data: {}",
                json!({"type":"response.completed","response": body})
            )
        );
        assert_eq!(frames[7], "data: [DONE]");
        let deltas: Vec<Value> = frames[..6]
            .iter()
            .map(|frame| serde_json::from_str(frame.strip_prefix("data: ").unwrap()).unwrap())
            .collect();
        assert_eq!(
            deltas
                .iter()
                .map(|v| v["delta"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["Hello", " worl", "d, th", "is is", " a te", "st."]
        );
        assert!(deltas.iter().all(|v| {
            v["type"] == "response.output_text.delta"
                && v["item_id"] == "resp_abc"
                && v["output_index"] == 0
                && v["content_index"] == 0
        }));
    }

    #[test]
    fn a_response_without_an_id_cannot_be_fake_streamed() {
        assert!(fake_stream_sse(&json!({"output": []})).is_none());
    }
}
