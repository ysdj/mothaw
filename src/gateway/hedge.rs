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

pub(super) fn cache_allows_race(name: &str, wire: super::Wire, body: &Value) -> bool {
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
    use super::*;
    use serde_json::json;

    #[test]
    fn cached_deepseek_hedge_requires_a_self_contained_replay() {
        use super::super::Wire;
        let model = "deepseek-v4.1-flash";
        let mut body = json!({"prompt_cache_key":"session", "input":[
            {"type":"function_call_output","call_id":"call_a","output":"ok"}
        ]});
        assert!(cache_allows_race(model, Wire::Responses, &body));
        assert!(!cache_allows_race("other", Wire::Responses, &body));
        for key in ["previous_response_id", "conversation"] {
            body[key] = json!("upstream");
            assert!(!cache_allows_race(model, Wire::Responses, &body));
            body.as_object_mut().unwrap().remove(key);
        }
        for item in [
            json!({"type":"reasoning","encrypted_content":"opaque"}),
            json!({"type":"item_reference","id":"item_a"}),
        ] {
            body["input"][0] = item;
            assert!(!cache_allows_race(model, Wire::Responses, &body));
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
