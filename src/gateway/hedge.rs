use serde_json::Value;
use std::{collections::HashSet, sync::Mutex, time::Duration};

const ENABLED: &str = "YOUNG_ROUTER_STREAM_HEDGE_ENABLED";
const DELAY: &str = "YOUNG_ROUTER_STREAM_HEDGE_DELAY_SECONDS";
const DEFAULT_DELAY: f64 = 20.0;
const HEAD_DELAY: f64 = 10.0;
const FLOOR_BYTES_PER_SECOND: f64 = 16.0 * 1024.0;

fn setting(settings: &crate::runtime::Runtime, key: &str) -> Option<String> {
    settings.get(key).or_else(|| std::env::var(key).ok())
}

fn enabled(settings: &crate::runtime::Runtime) -> bool {
    setting(settings, ENABLED).is_none_or(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no" | "disabled"
        )
    })
}

fn image_request(body: &Value) -> bool {
    if super::capability_state::request_has_image_generation_tool(body)
        || body["modalities"].as_array().is_some_and(|modalities| {
            modalities.iter().any(|value| {
                value
                    .as_str()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("image"))
            })
        })
    {
        return true;
    }
    let model = body["model"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    model.starts_with("image-")
        || [
            "-image",
            "dall-e",
            "imagen",
            "flux",
            "seedream",
            "stable-diffusion",
            "sdxl",
            "wanx",
            "kolors",
            "recraft",
            "museimage",
            "nano-banana",
        ]
        .iter()
        .any(|marker| model.contains(marker))
}

pub(super) fn complete_message(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes).is_ok_and(|value| {
        value["type"] == "message"
            && value["content"].is_array()
            && value["stop_reason"].is_string()
    })
}

pub(super) fn messages_opening(frame: &[u8]) -> bool {
    let Some(event) = super::replay::frame_json(frame) else {
        return false;
    };
    match event["type"].as_str() {
        Some("message_start" | "ping" | "content_block_stop" | "message_delta") => true,
        Some("content_block_delta") => event["delta"].as_object().is_some_and(|delta| {
            delta
                .iter()
                .all(|(key, value)| key == "type" || value.is_null() || value.as_str() == Some(""))
        }),
        Some("content_block_start") => {
            let block = &event["content_block"];
            matches!(block["type"].as_str(), Some("text" | "thinking"))
                && ["text", "thinking"]
                    .iter()
                    .all(|key| block[*key].as_str().is_none_or(str::is_empty))
        }
        _ => false,
    }
}

pub(super) fn cache_allows_race(
    settings: &crate::runtime::Runtime,
    name: &str,
    wire: super::Wire,
    body: &Value,
    heavy_replay_threshold: f64,
) -> bool {
    if cache_aware_enabled(settings)
        && ([
            body,
            &body["extra_body"],
            &body["litellm_params"],
            &body["litellm_params"]["extra_body"],
        ]
        .into_iter()
        .any(|request| {
            crate::responses_bridge::has_cache_breakpoints(request)
                || crate::responses_request::cache_protection_prompt_is_heavy(
                    request,
                    heavy_replay_threshold,
                )
        }))
    {
        return false;
    }
    if !crate::affinity::has_prompt_cache_key(body) {
        return true;
    }
    // A self-contained DeepSeek replay can race while the primary keeps cache affinity.
    name == "deepseek-v4.1-flash"
        && wire == super::Wire::Responses
        && body["previous_response_id"].is_null()
        && body["conversation"].is_null()
        && body["input"].as_array().is_some_and(|items| {
            !items.iter().any(|item| {
                item["type"] == "item_reference" || super::replay::value_has_encrypted_content(item)
            })
        })
}

const CACHE_AWARE_ROUTING: &str = "YOUNG_ROUTER_CACHE_AWARE_ROUTING";

fn cache_aware_enabled(settings: &crate::runtime::Runtime) -> bool {
    settings.get(CACHE_AWARE_ROUTING).is_none_or(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no" | "disabled"
        )
    })
}

pub(super) fn delay(
    settings: &crate::runtime::Runtime,
    body: &mut Value,
    first_event: Option<Duration>,
) -> Option<Duration> {
    // A losing sibling still pays for generating the image.
    if body["specific_deployment"] == true || image_request(body) || !enabled(settings) {
        return None;
    }
    let ceiling = setting(settings, DELAY)
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(DEFAULT_DELAY)
        .max(0.0);
    if ceiling <= 0.0 {
        return None;
    }
    let upload = crate::responses_request::request_replay_payload_bytes(body).unwrap_or(0) as f64
        / FLOOR_BYTES_PER_SECOND;
    let mut delay = (HEAD_DELAY + upload).min(ceiling);
    if let Some(first) = first_event {
        delay = delay.min(first.as_secs_f64());
    }
    (delay > 0.0 && delay.is_finite()).then(|| Duration::from_secs_f64(delay))
}

#[derive(Default)]
struct ClaimedRoutes {
    ids: HashSet<String>,
    order: Vec<String>,
    sibling_started: bool,
}

#[derive(Default)]
pub(super) struct Claims {
    routes: Mutex<ClaimedRoutes>,
}

impl Claims {
    pub fn try_claim(&self, id: &str, sibling: bool) -> bool {
        let mut routes = self.routes.lock().unwrap();
        if !routes.ids.insert(id.to_owned()) {
            return false;
        }
        routes.order.push(id.to_owned());
        routes.sibling_started |= sibling;
        true
    }

    pub fn sibling_started(&self) -> bool {
        self.routes.lock().unwrap().sibling_started
    }

    pub fn is_empty(&self) -> bool {
        self.routes.lock().unwrap().ids.is_empty()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.routes.lock().unwrap().ids.contains(id)
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.routes.lock().unwrap().order.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::super::Wire;
    use super::*;
    use serde_json::json;

    fn settings(raw: &str) -> crate::runtime::Runtime {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("runtime-settings.env"), raw).unwrap();
        crate::runtime::Runtime::open(dir.path()).unwrap()
    }

    #[test]
    fn cached_deepseek_hedge_requires_a_self_contained_replay() {
        let settings = settings("");
        let model = "deepseek-v4.1-flash";
        let mut body = json!({"prompt_cache_key":"session", "input":[
            {"type":"function_call_output","call_id":"call_a","output":"ok"}
        ]});
        assert!(cache_allows_race(
            &settings,
            model,
            Wire::Responses,
            &body,
            1_048_576.0
        ));
        assert!(!cache_allows_race(
            &settings,
            "other",
            Wire::Responses,
            &body,
            1_048_576.0
        ));
        for key in ["previous_response_id", "conversation"] {
            body[key] = json!("upstream");
            assert!(!cache_allows_race(
                &settings,
                model,
                Wire::Responses,
                &body,
                1_048_576.0
            ));
            body.as_object_mut().unwrap().remove(key);
        }
        for item in [
            json!({"type":"reasoning","encrypted_content":"opaque"}),
            json!({"type":"item_reference","id":"item_a"}),
        ] {
            body["input"][0] = item;
            assert!(!cache_allows_race(
                &settings,
                model,
                Wire::Responses,
                &body,
                1_048_576.0
            ));
        }
    }

    #[test]
    fn cache_aware_routing_skips_cold_races_and_can_be_disabled() {
        let enabled = settings("");
        assert_eq!(enabled.get(CACHE_AWARE_ROUTING).as_deref(), Some("1"));
        let cached = json!({"model":"claude-opus-5-6","messages":[{
            "role":"user","content":[{"type":"text","text":"hello",
                "cache_control":{"type":"ephemeral"}}]
        }]});
        assert!(!cache_allows_race(
            &enabled,
            "claude-opus-5-6",
            Wire::Messages,
            &cached,
            1_048_576.0
        ));
        let large = json!({"model":"claude-opus-5-6","messages":[{
            "role":"user","content":"x".repeat(524_288)
        }]});
        assert!(!cache_allows_race(
            &enabled,
            "claude-opus-5-6",
            Wire::Messages,
            &large,
            1_048_576.0
        ));

        let disabled = settings("YOUNG_ROUTER_CACHE_AWARE_ROUTING=0\n");
        assert!(cache_allows_race(
            &disabled,
            "claude-opus-5-6",
            Wire::Messages,
            &cached,
            1_048_576.0
        ));
        assert!(cache_allows_race(
            &disabled,
            "claude-opus-5-6",
            Wire::Messages,
            &large,
            1_048_576.0
        ));
    }

    #[test]
    fn cache_signal_ignores_business_fields_and_null_markers() {
        let settings = settings("");
        for (label, wire, body) in [
            (
                "null marker",
                Wire::Messages,
                json!({"cache_control":null,"system":[
                {"type":"text","text":"hi","cache_control":null}
            ],"messages":[{"role":"user","content":"hi"}]}),
            ),
            (
                "messages schema",
                Wire::Messages,
                json!({"tools":[{"name":"lookup",
                "input_schema":{"type":"object","properties":{"cache_control":{"type":"string"}}}
            }],"messages":[{"role":"user","content":"hi"}]}),
            ),
            (
                "chat schema",
                Wire::Chat,
                json!({"tools":[{"type":"function","function":{
                "name":"lookup","parameters":{"cache_control":{"type":"ephemeral"}}
            }}],"messages":[{"role":"user","content":"hi"}]}),
            ),
            (
                "tool input",
                Wire::Messages,
                json!({"messages":[{"role":"assistant","content":[
                    {"type":"tool_use","name":"lookup","input":{"cache_control":{"type":"ephemeral"}}}
                ]}]}),
            ),
            (
                "tool arguments",
                Wire::Responses,
                json!({"input":[{"type":"function_call",
                    "name":"lookup","arguments":{"cache_control":{"type":"ephemeral"}}
                }]}),
            ),
            (
                "business metadata",
                Wire::Responses,
                json!({"input":"hi","metadata":{
                    "cache_control":{"type":"ephemeral"},"messages":[{"cache_control":true}]
                }}),
            ),
            (
                "wrapped schema",
                Wire::Chat,
                json!({"messages":[{"role":"user","content":"hi"}],
                    "extra_body":{"tools":[{"type":"function","function":{"name":"lookup",
                        "parameters":{"cache_control":null}}}]}
                }),
            ),
        ] {
            assert!(
                cache_allows_race(&settings, "m", wire, &body, 1_048_576.0),
                "{label}"
            );
        }
    }

    #[test]
    fn cache_signal_honors_protocol_locations_and_supported_wrappers() {
        let settings = settings("");
        for (label, body) in [
            ("automatic", json!({"cache_control":{"type":"ephemeral"}})),
            (
                "system",
                json!({"system":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}),
            ),
            (
                "instructions",
                json!({"instructions":[{"type":"input_text","text":"hi","cache_control":{"type":"ephemeral"}}]}),
            ),
            (
                "function declaration",
                json!({"tools":[{"type":"function","function":{"name":"lookup","cache_control":{"type":"ephemeral"}}}]}),
            ),
            (
                "namespaced declaration",
                json!({"tools":[{"type":"namespace","name":"functions","tools":[{"type":"function","name":"lookup","cache_control":{"type":"ephemeral"}}]}]}),
            ),
            (
                "message content",
                json!({"messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}]}),
            ),
            (
                "responses content",
                json!({"input":[{"role":"user","content":[{"type":"input_text","text":"hi","cache_control":{"type":"ephemeral"}}]}]}),
            ),
            (
                "nested tool result",
                json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":[{"type":"text","text":"ok","cache_control":{"type":"ephemeral"}}]}]}]}),
            ),
            (
                "additional tool declaration",
                json!({"input":[{"type":"additional_tools","tools":[{"type":"function","name":"lookup","cache_control":{"type":"ephemeral"}}]}]}),
            ),
            (
                "discovered tool declaration",
                json!({"input":[{"type":"tool_search_output","tools":[{"type":"function","name":"lookup","cache_control":{"type":"ephemeral"}}]}]}),
            ),
            (
                "nested discovered function declaration",
                json!({"input":[{"role":"user","content":[{"type":"tool_search_output","tools":[{"type":"function","function":{"name":"lookup","cache_control":{"type":"ephemeral"}}}]}]}]}),
            ),
            (
                "nested additional tool declaration",
                json!({"messages":[{"role":"user","content":[{"type":"additional_tools","tools":[{"type":"function","name":"lookup","cache_control":{"type":"ephemeral"}}]}]}]}),
            ),
            (
                "tool result discovered declaration",
                json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":[{"type":"tool_search_output","tools":[{"type":"function","name":"lookup","cache_control":{"type":"ephemeral"}}]}]}]}]}),
            ),
            (
                "explicit breakpoint",
                json!({"prompt_cache_breakpoint":false}),
            ),
        ] {
            for wrapped in [
                body.clone(),
                json!({"extra_body":body}),
                json!({"litellm_params":body}),
                json!({"litellm_params":{"extra_body":body}}),
            ] {
                // A zero size threshold must not disable explicit cache signals.
                assert!(
                    !cache_allows_race(&settings, "m", Wire::Responses, &wrapped, 0.0),
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn cache_signal_sizes_current_prompt_including_tools_without_trusting_hints() {
        let enabled = settings("");
        let disabled = settings("YOUNG_ROUTER_CACHE_AWARE_ROUTING=0\n");
        for (label, wire, original) in [
            (
                "responses tools",
                Wire::Responses,
                json!({"input":"hi","tools":[
                    {"type":"function","name":"lookup","description":"x".repeat(700)}
                ]}),
            ),
            (
                "chat tools",
                Wire::Chat,
                json!({"messages":[{"role":"user","content":"hi"}],"tools":[
                    {"type":"function","function":{"name":"lookup","description":"x".repeat(700)}}
                ]}),
            ),
            (
                "unicode input",
                Wire::Responses,
                json!({"input":"😀".repeat(350)}),
            ),
            (
                "escaped input",
                Wire::Chat,
                json!({"messages":[{"role":"user","content":"\u{1}".repeat(200)}]}),
            ),
            (
                "unicode tools",
                Wire::Chat,
                json!({"messages":[{"role":"user","content":"hi"}],"tools":[
                    {"type":"function","function":{"name":"lookup","description":"😀".repeat(350)}}
                ]}),
            ),
        ] {
            for hint in [json!(0), json!(false), json!(1), json!(17)] {
                let mut body = original.clone();
                body["litellm_metadata"] = json!({
                    crate::responses_request::REPLAY_PAYLOAD_BYTES_METADATA_KEY:hint
                });
                let before = body.clone();
                assert!(
                    !cache_allows_race(&enabled, "m", wire, &body, 1024.0),
                    "{label}"
                );
                assert!(
                    cache_allows_race(&disabled, "m", wire, &body, 1024.0),
                    "{label}"
                );
                assert_eq!(body, before);
                assert_eq!(
                    crate::responses_request::read_replay_payload_bytes(&body),
                    Some(if hint == 17 {
                        17
                    } else if hint == 1 {
                        1
                    } else {
                        0
                    })
                );
            }
        }
    }

    #[test]
    fn cache_signal_sizes_supported_wrappers_without_weighing_business_metadata() {
        let enabled = settings("");
        let disabled = settings("YOUNG_ROUTER_CACHE_AWARE_ROUTING=off\n");
        for field in ["tools", "instructions", "system"] {
            let mut prompt = json!({});
            prompt[field] = if field == "tools" {
                json!([{"type":"function","name":"lookup","description":"x".repeat(700)}])
            } else {
                json!("x".repeat(700))
            };
            for wrapper in [
                json!({"extra_body":prompt}),
                json!({"litellm_params":prompt}),
                json!({"litellm_params":{"extra_body":prompt}}),
            ] {
                let mut body = json!({"input":"hi"});
                body.as_object_mut()
                    .unwrap()
                    .extend(wrapper.as_object().unwrap().clone());
                assert!(!cache_allows_race(
                    &enabled,
                    "m",
                    Wire::Responses,
                    &body,
                    1024.0
                ));
                assert!(cache_allows_race(
                    &disabled,
                    "m",
                    Wire::Responses,
                    &body,
                    1024.0
                ));
            }
            let body = json!({"input":"hi","metadata":prompt,"litellm_metadata":prompt});
            assert!(cache_allows_race(
                &enabled,
                "m",
                Wire::Responses,
                &body,
                1024.0
            ));
        }
    }

    #[test]
    fn cache_signal_invalid_threshold_disables_size_only() {
        let settings = settings("");
        let mut body = json!({"input":"x".repeat(2048)});
        for threshold in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(cache_allows_race(
                &settings,
                "m",
                Wire::Responses,
                &body,
                threshold
            ));
            body["cache_control"] = json!({"type":"ephemeral"});
            assert!(!cache_allows_race(
                &settings,
                "m",
                Wire::Responses,
                &body,
                threshold
            ));
            body.as_object_mut().unwrap().remove("cache_control");
        }
    }

    #[test]
    fn cache_signal_disabled_keeps_original_prompt_cache_key_constraints() {
        let settings = settings("YOUNG_ROUTER_CACHE_AWARE_ROUTING=off\n");
        let model = "deepseek-v4.1-flash";
        for key_location in ["direct", "extra_body", "litellm_params"] {
            let mut body = json!({"cache_control":{"type":"ephemeral"},"input":[
                {"type":"message","role":"user","content":"x".repeat(2048)}
            ]});
            if key_location == "direct" {
                body["prompt_cache_key"] = json!("session");
            } else {
                body[key_location] = json!({"prompt_cache_key":"session"});
            }
            assert!(!cache_allows_race(
                &settings,
                "other",
                Wire::Responses,
                &body,
                1024.0
            ));
            assert!(!cache_allows_race(
                &settings,
                model,
                Wire::Chat,
                &body,
                1024.0
            ));
            assert!(cache_allows_race(
                &settings,
                model,
                Wire::Responses,
                &body,
                1024.0
            ));
            for key in ["previous_response_id", "conversation"] {
                body[key] = json!("upstream");
                assert!(!cache_allows_race(
                    &settings,
                    model,
                    Wire::Responses,
                    &body,
                    1024.0
                ));
                body.as_object_mut().unwrap().remove(key);
            }
            for item in [
                json!({"type":"item_reference","id":"i"}),
                json!({"type":"reasoning","encrypted_content":"opaque"}),
            ] {
                body["input"][0] = item;
                assert!(!cache_allows_race(
                    &settings,
                    model,
                    Wire::Responses,
                    &body,
                    1024.0
                ));
            }
        }
    }

    #[test]
    fn hedge_skips_pinned_and_image_turns_without_excluding_vision_input() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("runtime-settings.env"),
            format!("{ENABLED}=true\n{DELAY}=1\n"),
        )
        .unwrap();
        let settings = crate::runtime::Runtime::open(temp.path()).unwrap();
        for mut body in [
            json!({"specific_deployment":true}),
            json!({"modalities":["text"," IMAGE "]}),
            json!({"tools":[{"type":"image_generation"}]}),
            json!({"model":"openai/GPT-IMAGE-2"}),
            json!({"model":"  image-foo"}),
            json!({"model":"provider/Seedream-4"}),
            json!({"model":"openai/MF-MuseImage2"}),
            json!({"model":"gemini-nano-banana-3"}),
        ] {
            assert_eq!(delay(&settings, &mut body, None), None, "{body}");
        }
        let mut text =
            json!({"model":"chat", "modalities":["text"], "input":[{"type":"input_image"}]});
        assert_eq!(
            delay(&settings, &mut text, None),
            Some(Duration::from_secs(1))
        );
    }
}
