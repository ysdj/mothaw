use crate::config::{Config, Route, text};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[derive(Default)]
pub struct Model {
    window: Option<u64>,
    max_window: Option<u64>,
    effective_window_percent: Option<u64>,
    chat: bool,
    generator: bool,
    output: Option<u64>,
    max_input: Option<u64>,
    vision: bool,
    vision_known: bool,
    efforts: Vec<String>,
    image: bool,
    video: bool,
    audio: bool,
    embedding: bool,
    mode: Option<String>,
    mode_initialized: bool,
    mode_conflict: bool,
    descriptions: Vec<String>,
    persistent: bool,
    budget: Option<Value>,
    input_modalities: Option<Vec<String>>,
    output_modalities: Option<Vec<String>>,
    default_effort: Option<String>,
    upstream_models: Vec<String>,
    relay_gpt: Option<bool>,
    registry_reasoning: Option<(Vec<String>, Option<String>)>,
}

impl Model {
    fn public_reasoning(&self) -> (&[String], Option<&String>) {
        self.registry_reasoning.as_ref().map_or(
            (&self.efforts, self.default_effort.as_ref()),
            |(levels, default)| (levels, default.as_ref()),
        )
    }

    fn conversation(&self, name: &str) -> bool {
        self.mode.as_deref() == Some("chat")
            || self.chat && !self.generator && !generation_only(name)
    }
}

/// In-process picker data only. Never publish deployment IDs or provider
/// metadata through a client's public model listing.
pub(crate) struct ChatChoice<'a> {
    pub id: &'a str,
    pub context_window: Option<u64>,
    pub efforts: Vec<&'static str>,
    pub deployments: Vec<&'a Route>,
}

fn declared_modalities(info: &Value, key: &str) -> Option<Vec<String>> {
    let values = info.get(key)?.as_array()?;
    Some(
        values
            .iter()
            .filter_map(|value| value.as_str())
            .map(str::to_owned)
            .collect(),
    )
}

fn intersect_modalities(current: &mut Option<Vec<String>>, declared: Option<Vec<String>>) {
    match (current.as_mut(), declared) {
        (Some(current), Some(next)) => {
            current.retain(|value| next.iter().any(|item| item == value))
        }
        (None, Some(next)) => *current = Some(next),
        // An undeclared sibling route cannot establish the capability for the
        // public name, so do not publish a partial capability claim.
        (Some(_), None) => *current = None,
        (None, None) => {}
    }
}

fn normalized_vision_modalities(vision: bool) -> Vec<String> {
    if vision {
        vec!["text".into(), "image".into()]
    } else {
        vec!["text".into()]
    }
}

fn route_vision(info: &Value) -> Option<bool> {
    let stated: Vec<bool> = ["supports_vision", "supports_responses_image_input"]
        .iter()
        .filter_map(|key| info.get(*key).and_then(Value::as_bool))
        .collect();
    if !stated.is_empty() {
        return Some(stated.iter().all(|vision| *vision));
    }
    if let Some(vision) = info.get("supports_images").and_then(Value::as_bool) {
        return Some(vision);
    }
    let inputs = declared_modalities(info, "input_modalities")?;
    let inputs: Vec<String> = inputs
        .into_iter()
        .map(|value| value.trim().to_ascii_lowercase())
        .collect();
    if inputs
        .iter()
        .any(|value| value == "text" || value == "image")
    {
        Some(inputs.iter().any(|value| value == "image"))
    } else {
        None
    }
}

fn bare(s: &str) -> &str {
    let s = s.trim();
    s.strip_suffix("[1m]")
        .or_else(|| s.strip_suffix("[1M]"))
        .unwrap_or(s)
}
fn generation_only(name: &str) -> bool {
    let (image, video, audio) = crate::model_contexts::generation_kind_by_name(name);
    image || video || audio
}
fn row_is_generation(row: &Value) -> bool {
    row["mode"].as_str().is_some_and(|mode| {
        let mode = mode.to_ascii_lowercase();
        mode.contains("image") || mode.contains("video") || mode.contains("audio_generation")
    }) || matches!(row["type"].as_str(), Some("image" | "video"))
}

fn deployment_model_id(route: &Route) -> String {
    let model = route.stored_model.trim();
    let provider = route.custom_provider.trim();
    if !provider.is_empty()
        && !model
            .to_ascii_lowercase()
            .starts_with(&format!("{}/", provider.to_ascii_lowercase()))
    {
        format!("{provider}/{model}")
    } else {
        model.to_owned()
    }
}

fn route_has_responses_surface(route: &Route) -> bool {
    let declared = text(&route.info["upstream_url_surface"]).trim();
    if !declared.is_empty() {
        return declared == "openai/responses";
    }
    crate::providers::inferred_surface(&deployment_model_id(route)) == "openai/responses"
}

const CLAUDE_ALIAS_PREFIX: &str = "claude-mythos-";
const LEGACY_CLAUDE_ALIAS_PREFIX: &str = "claude-fable-";

fn desktop_keeps_model_id(name: &str) -> bool {
    let name = name.trim();
    let lower = name.rsplit('/').next().unwrap().to_ascii_lowercase();
    let mut parts = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty());
    parts.next() == Some("claude")
        && !parts.any(|s| {
            matches!(
                s,
                "openai"
                    | "gpt"
                    | "chatgpt"
                    | "deepseek"
                    | "gemini"
                    | "bard"
                    | "kimi"
                    | "moonshot"
                    | "glm"
                    | "zhipu"
                    | "qwen"
                    | "dashscope"
                    | "grok"
                    | "xai"
                    | "llama"
                    | "mistral"
                    | "doubao"
                    | "bytedance"
                    | "yi"
                    | "minimax"
                    | "ernie"
                    | "baidu"
                    | "anthropic"
            )
        })
}

fn claude_desktop_alias(name: &str) -> String {
    let name = name.trim();
    format!(
        "{CLAUDE_ALIAS_PREFIX}{}",
        &format!("{:x}", Sha256::digest(name))[..6]
    )
}

fn claude(name: &str, window: Option<u64>) -> (String, Option<&'static str>) {
    let name = name.trim();
    let keep = desktop_keeps_model_id(name);
    let mut alias = if keep {
        name.to_string()
    } else {
        claude_desktop_alias(name)
    };
    let tier = match window.unwrap_or(0) {
        1_000_000.. => {
            alias.push_str("[1m]");
            "claude-opus-5-5"
        }
        200_001.. => "claude-opus-4-8",
        _ => "claude-sonnet-4-6",
    };
    (alias, (!keep).then_some(tier))
}
pub(crate) fn claude_picker(name: &str, window: Option<u64>) -> (String, Option<&'static str>) {
    claude(name, window)
}
const LEVELS: [(&str, &str); 5] = [
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
];
fn budget(info: &Value) -> Option<Value> {
    let v = info
        .get("codex_persistent_turn_budget")
        .unwrap_or(&info["model_messages"]["persistent_turn_budget"]);
    let secs = u32::try_from(v["budget_seconds"].as_u64()?).ok()?;
    if secs == 0 {
        return None;
    }
    let mut out = json!({"instructions":v["instructions"].as_str()?,"deadline_template":v["deadline_template"].as_str()?,"budget_seconds":secs});
    if !v["refresh_interval_seconds"].is_null() {
        let refresh = u32::try_from(v["refresh_interval_seconds"].as_u64()?).ok()?;
        if refresh > 0 {
            out["refresh_interval_seconds"] = refresh.into();
        }
    }
    Some(out)
}

fn codex_default_window(name: &str, model: &Model) -> Option<u64> {
    if let Some(window) = model.window {
        return Some(window);
    }
    if model.generator
        || model.image
        || model.video
        || model.audio
        || model.embedding
        || generation_only(name) && model.mode.as_deref() != Some("chat")
    {
        return None;
    }
    let lower = crate::config::normalized_model_name(name);
    if lower.contains("grok-imagine-image") {
        return Some(64_000);
    }
    if lower.contains("gemini-nano-banana") {
        return Some(131_072);
    }
    if lower.contains("grok-imagine-video") {
        return Some(1_024);
    }
    if lower.starts_with("gpt-")
        || lower.contains("claude")
        || lower.contains("gemini")
        || lower.starts_with("kimi")
        || lower.starts_with("glm-")
        || lower.starts_with("minimax")
        || lower.starts_with("qwen")
    {
        return Some(if lower.starts_with("kimi") {
            770_000
        } else if lower.contains("claude")
            || lower.contains("gemini")
            || lower.starts_with("glm-")
            || lower.starts_with("minimax")
            || lower.starts_with("qwen")
        {
            1_000_000
        } else {
            500_000
        });
    }
    Some(500_000)
}

fn codex_default_efforts(name: &str) -> (&'static [&'static str], Option<&'static str>) {
    let name = name.to_ascii_lowercase();
    if name.contains("claude-fable") {
        (
            &["minimal", "low", "medium", "high", "xhigh", "max"],
            Some("medium"),
        )
    } else if name.contains("claude") {
        (&["low", "medium", "high", "xhigh", "max"], Some("medium"))
    } else if name.contains("deepseek") || name.starts_with("glm") {
        (&["none", "low", "high", "max"], Some("high"))
    } else if name.starts_with("kimi") {
        (&["low", "high", "max"], Some("high"))
    } else if name.starts_with("qwen") {
        (&["low", "high", "xhigh"], Some("high"))
    } else if name.contains("hydrogen") {
        (&["low", "medium", "high", "xhigh"], Some("high"))
    } else if name.starts_with("gemini") {
        (&["low", "medium", "high", "xhigh"], Some("medium"))
    } else if name.starts_with("minimax") {
        (&["low", "medium", "high", "xhigh", "max"], Some("high"))
    } else if name.starts_with("grok") {
        (&["low", "medium", "high", "xhigh"], Some("high"))
    } else if name.starts_with("gpt-") {
        let default = if name == "gpt-6.3-astra" {
            "low"
        } else {
            "medium"
        };
        (&["low", "medium", "high", "xhigh", "max"], Some(default))
    } else {
        (&[], None)
    }
}

fn reasoning_levels(efforts: &[String]) -> Vec<Value> {
    efforts
        .iter()
        .map(|effort| {
            let description = match effort.as_str() {
                "none" => "No reasoning",
                "minimal" => "Minimal reasoning for faster responses",
                "low" => "Fast responses with lighter reasoning",
                "medium" => "Balances speed and reasoning depth",
                "high" => "Greater reasoning depth for complex tasks",
                "xhigh" => "Extra reasoning depth for complex tasks",
                "max" => "Maximum reasoning depth for the hardest tasks",
                "ultra" => "Maximum reasoning with automatic task delegation",
                _ => effort.as_str(),
            };
            json!({"effort":effort,"description":description})
        })
        .collect()
}

fn profile_has_instructions(profile: &Value) -> bool {
    profile["model_messages"]["instructions_template"]
        .as_str()
        .is_some_and(|text| !text.trim().is_empty())
        || profile["base_instructions"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
}

fn select_inherited_profile(native: &[Value]) -> Option<&Value> {
    let mut candidates: Vec<_> = native
        .iter()
        .enumerate()
        .filter(|(_, profile)| {
            profile["visibility"]
                .as_str()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("list"))
                && profile_has_instructions(profile)
        })
        .collect();
    candidates.sort_by_key(|(index, profile)| {
        (profile["priority"].as_i64().unwrap_or(1_000_000), *index)
    });
    candidates.first().map(|(_, profile)| *profile).or_else(|| {
        native
            .iter()
            .find(|profile| profile_has_instructions(profile))
    })
}

fn native_name_candidates(name: &str) -> Vec<&str> {
    let name = name.trim();
    let mut result = vec![name];
    for separator in ['/', '@'] {
        if let Some((_, suffix)) = name.rsplit_once(separator) {
            let suffix = suffix.trim();
            if !suffix.is_empty() && !result.contains(&suffix) {
                result.push(suffix);
            }
        }
    }
    result
}

fn native_profile_for_name<'a>(
    name: &str,
    native: &'a [Value],
    base_slug: Option<&str>,
) -> Option<(&'a Value, bool)> {
    for candidate in native_name_candidates(name) {
        if let Some(profile) = native
            .iter()
            .find(|profile| profile["slug"].as_str() == Some(candidate))
        {
            return Some((profile, true));
        }
    }
    if let Some(slug) = base_slug
        && let Some(profile) = native
            .iter()
            .find(|profile| profile["slug"].as_str() == Some(slug))
        && profile_has_instructions(profile)
    {
        return Some((profile, false));
    }
    select_inherited_profile(native).map(|profile| (profile, false))
}

impl Config {
    fn catalog_base_slug(&self, native: &[Value]) -> Option<String> {
        let pinned = self
            .runtime_config
            .as_deref()
            .and_then(|path| {
                crate::runtime::Runtime::open(&crate::runtime_paths::install_root(path))
                    .ok()
                    .and_then(|runtime| runtime.get("YOUNG_ROUTER_CATALOG_BASE_PROFILE"))
            })
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if let Some(pinned) = pinned
            && native.iter().any(|profile| {
                profile["slug"].as_str() == Some(pinned.as_str())
                    && profile_has_instructions(profile)
            })
        {
            return Some(pinned);
        }
        select_inherited_profile(native)
            .and_then(|profile| profile["slug"].as_str())
            .map(str::to_owned)
    }
}

impl Config {
    fn models(&self) -> Vec<(&str, Model)> {
        let native = crate::native_codex_catalog::cached();
        self.models_with_native(&native)
    }

    pub(crate) fn has_codex_models(&self) -> bool {
        // Eligibility depends on active routes, not on the installed CLI's
        // optional presentation profiles. Don't launch it while staging edits.
        self.models_with_native(&[])
            .into_iter()
            .any(|(_, model)| model.chat)
    }

    /// Use the public catalog's classification, ordering and context metadata
    /// in the same pass that identifies the active conversational children.
    pub(crate) fn chat_choices(&self) -> Vec<ChatChoice<'_>> {
        let native = crate::native_codex_catalog::cached();
        let mut children = HashMap::<&str, Vec<&Route>>::new();
        let models = self.collect_models(&native, |route| {
            children.entry(&route.name).or_default().push(route);
        });
        let mut choices: Vec<_> =
            models
                .into_iter()
                .filter(|(name, model)| model.conversation(name))
                .map(|(id, model)| ChatChoice {
                    id,
                    context_window: model.window,
                    efforts: crate::model_contexts::REASONING_LEVELS
                        .into_iter()
                        .filter(|level| {
                            model.public_reasoning().0.iter().any(|effort| {
                                effort == level || (*level == "none" && effort == "off")
                            })
                        })
                        .collect(),
                    deployments: children.remove(id).unwrap_or_default(),
                })
                .collect();
        let order = self.public_order();
        choices.sort_by_key(|choice| order.get(choice.id).copied().unwrap_or(usize::MAX));
        choices
    }

    fn public_order(&self) -> HashMap<&str, usize> {
        self.doc["model_list"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry["model_name"].as_str())
            .enumerate()
            .fold(HashMap::new(), |mut order, (index, name)| {
                order.entry(name).or_insert(index);
                order
            })
    }

    fn models_with_native(&self, native: &[Value]) -> Vec<(&str, Model)> {
        self.collect_models(native, |_| {})
    }

    fn collect_models<'a>(
        &'a self,
        native: &[Value],
        mut chat_route: impl FnMut(&'a Route),
    ) -> Vec<(&'a str, Model)> {
        let mut models = Vec::<(&str, Model)>::new();
        let mut positions = HashMap::<&str, usize>::new();
        let mut metadata = self
            .runtime_config
            .as_deref()
            .map(|path| crate::model_contexts::ListingMetadata::new(&self.doc, Some(path)));
        for r in &self.routes {
            let position = *positions.entry(r.name.as_str()).or_insert_with(|| {
                models.push((r.name.as_str(), Model::default()));
                models.len() - 1
            });
            let entry = &mut models[position].1;
            let display_model = r.display_model();
            let explicit_mode = r.model_mode;
            let route_mode = explicit_mode.map(|mode| mode.mode().to_owned());
            if !entry.mode_initialized {
                entry.mode = route_mode;
                entry.mode_initialized = true;
            } else if !entry.mode_conflict && entry.mode != route_mode {
                entry.mode = None;
                entry.mode_conflict = true;
            }
            if !entry
                .upstream_models
                .iter()
                .any(|model| model == display_model)
            {
                entry.upstream_models.push(display_model.to_owned());
            }
            let description = text(&r.info["description"]);
            if !description.is_empty()
                && !entry.descriptions.iter().any(|value| value == description)
            {
                entry.descriptions.push(description.to_owned());
            }
            let relay_gpt = display_model
                .rsplit('/')
                .next()
                .unwrap_or(display_model)
                .to_ascii_lowercase()
                .starts_with("gpt-")
                && !r.base.to_ascii_lowercase().contains("api.openai.com");
            entry.relay_gpt = Some(entry.relay_gpt.unwrap_or(true) && relay_gpt);
            let (base_image, base_video, base_audio) = self.base_media_kind(&r.id);
            let (image, video, audio, embedding, route_chat) = if let Some(mode) = explicit_mode {
                let (image, video, audio) = mode.media_kind();
                (
                    image,
                    video,
                    audio,
                    mode == crate::config::ModelMode::Embedding,
                    mode == crate::config::ModelMode::Chat,
                )
            } else {
                let mut named_image = false;
                let mut named_video = false;
                let mut named_audio = false;
                for name in [r.name.as_str(), display_model, r.stored_model.as_str()] {
                    let (image, video, audio) =
                        crate::model_contexts::generation_kind_by_name(name);
                    named_image |= image;
                    named_video |= video;
                    named_audio |= audio;
                }
                let (remembered_image, remembered_video, _) = metadata
                    .as_mut()
                    .map(|metadata| metadata.media_generation(&r.name, &r.stored_model))
                    .unwrap_or_default();
                let remembered_image = !base_image && remembered_image;
                let remembered_video = !base_video && remembered_video;
                let video = base_video || remembered_video || named_video;
                let image = base_image || remembered_image || named_image || video;
                let audio = base_audio || named_audio;
                let chat = !image
                    && !video
                    && !audio
                    && !generation_only(&r.name)
                    && !generation_only(display_model)
                    && !generation_only(&r.stored_model);
                (image, video, audio, false, chat)
            };
            if !image && !audio && !embedding {
                let info = &r.info;
                let levels = info
                    .get("supported_reasoning_levels")
                    .or_else(|| info.get("supported_efforts"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|level| level.as_str().or_else(|| level["effort"].as_str()))
                    .map(|level| level.trim().to_ascii_lowercase())
                    .filter(|s| s != "persistent")
                    .collect::<Vec<_>>();
                let native_persistent = r
                    .display_model()
                    .rsplit('/')
                    .next()
                    .and_then(|slug| {
                        native
                            .iter()
                            .find(|profile| profile["slug"].as_str() == Some(slug))
                    })
                    .is_some_and(|profile| {
                        profile["supported_reasoning_levels"]
                            .as_array()
                            .is_some_and(|levels| {
                                levels.iter().any(|level| level["effort"] == "persistent")
                            })
                    });
                let persistent = route_has_responses_surface(r)
                    && info["supported_upstream_url_surfaces"]
                        .as_array()
                        .is_none_or(|a| a.is_empty() || a.iter().any(|s| s == "openai/responses"))
                    && info["supports_codex_persistent_mode"]
                        .as_bool()
                        .unwrap_or_else(|| {
                            native_persistent
                                || info["supported_reasoning_levels"]
                                    .as_array()
                                    .is_some_and(|a| {
                                        a.iter().any(|level| level["effort"] == "persistent")
                                    })
                        });
                let declared = budget(info);
                if let Some(input) = info["max_input_tokens"].as_u64().filter(|n| *n > 0) {
                    entry.max_input = Some(entry.max_input.map_or(input, |n| n.min(input)));
                }
                let context = info["context_window"].as_u64();
                let max_context = info["max_context_window"].as_u64().or(context);
                if entry.chat {
                    entry.window = entry.window.zip(context).map(|(a, b)| a.min(b));
                    entry.max_window = entry.max_window.zip(max_context).map(|(a, b)| a.min(b));
                    entry.effective_window_percent = entry
                        .effective_window_percent
                        .zip(info["effective_context_window_percent"].as_u64())
                        .map(|(a, b)| a.min(b));
                    intersect_modalities(
                        &mut entry.input_modalities,
                        declared_modalities(info, "input_modalities"),
                    );
                    intersect_modalities(
                        &mut entry.output_modalities,
                        declared_modalities(info, "output_modalities"),
                    );
                } else {
                    entry.window = context;
                    entry.max_window = max_context;
                    entry.effective_window_percent =
                        info["effective_context_window_percent"].as_u64();
                    entry.input_modalities = declared_modalities(info, "input_modalities");
                    entry.output_modalities = declared_modalities(info, "output_modalities");
                }
                if entry.chat
                    && entry.default_effort
                        != info["default_reasoning_level"].as_str().map(str::to_owned)
                {
                    entry.default_effort = None;
                } else if !entry.chat {
                    entry.default_effort =
                        info["default_reasoning_level"].as_str().map(str::to_owned);
                }
                if entry.chat {
                    entry.persistent &= persistent;
                    if entry.budget != declared {
                        entry.budget = None;
                    }
                } else {
                    entry.persistent = persistent;
                    entry.budget = declared;
                }
                let vision = route_vision(info);
                if entry.chat {
                    entry.efforts.retain(|level| levels.contains(level));
                    if let Some(vision) = vision {
                        if entry.vision_known {
                            entry.vision &= vision;
                        } else {
                            entry.vision = vision;
                            entry.vision_known = true;
                        }
                    }
                } else {
                    entry.efforts = levels;
                    entry.vision = vision.unwrap_or(false);
                    entry.vision_known = vision.is_some();
                }
                if let Some(output) = info["max_output_tokens"].as_u64().filter(|n| *n > 0) {
                    entry.output = Some(entry.output.map_or(output, |n| n.min(output)))
                }
            }
            if route_chat {
                chat_route(r);
            }
            entry.chat |= route_chat;
            entry.image |= image && !video;
            entry.video |= video;
            entry.audio |= audio;
            entry.embedding |= embedding;
        }
        for (name, model) in &mut models {
            if model.window.is_none() {
                model.window = model.max_input;
                model.max_window = model.max_input;
            }
            if model.window.is_none() {
                let profile = native.iter().find(|profile| {
                    let slug = profile["slug"].as_str().unwrap_or("");
                    slug.eq_ignore_ascii_case(name)
                        || model.upstream_models.iter().any(|upstream| {
                            upstream
                                .rsplit('/')
                                .next()
                                .unwrap_or(upstream)
                                .eq_ignore_ascii_case(slug)
                        })
                });
                if let Some(profile) = profile {
                    model.window = profile["context_window"].as_u64();
                    model.max_window = profile["max_context_window"].as_u64().or(model.window);
                    model.effective_window_percent =
                        profile["effective_context_window_percent"].as_u64();
                    model.output = profile["max_output_tokens"].as_u64().or(model.output);
                    if model.efforts.is_empty() {
                        model.efforts = profile["supported_reasoning_levels"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|level| level["effort"].as_str().map(str::to_owned))
                            .collect();
                    }
                    if !model.vision_known
                        && let Some(vision) = route_vision(profile)
                    {
                        model.vision = vision;
                        model.vision_known = true;
                        model.input_modalities = Some(normalized_vision_modalities(vision));
                    }
                }
            }
            if model.window.is_none() {
                model.window = codex_default_window(name, model);
                model.max_window = model.window;
                model.effective_window_percent = model.window.map(|_| 95);
            }
            if model.chat
                && model.relay_gpt == Some(true)
                && model.max_input.is_none()
                && model.window.is_some_and(|w| w < 500_000)
            {
                model.window = Some(500_000);
                model.max_window = Some(500_000);
                model.effective_window_percent = Some(95);
            }
            if model.chat && model.efforts.is_empty() {
                let (efforts, default) = codex_default_efforts(name);
                model.efforts = efforts.iter().map(|effort| (*effort).to_owned()).collect();
                if model.default_effort.is_none() {
                    model.default_effort = default.map(str::to_owned);
                }
            }
            if model.chat && name.to_ascii_lowercase().starts_with("gpt-") {
                if !model.vision_known {
                    model.vision = true;
                    model.vision_known = true;
                }
                if model.input_modalities.is_none() {
                    model.input_modalities = Some(normalized_vision_modalities(model.vision));
                }
                if model.default_effort.is_none() {
                    model.default_effort = Some("medium".into());
                }
                if name.eq_ignore_ascii_case("gpt-6.3-astra") {
                    model.default_effort = Some("low".into());
                }
                model
                    .efforts
                    .retain(|effort| !matches!(effort.as_str(), "none" | "off" | "ultra"));
                if !model.efforts.iter().any(|effort| effort == "max") {
                    model.efforts.push("max".into());
                }
            }
            if model.chat
                && !model.vision_known
                && [
                    "claude", "deepseek", "gemini", "glm-", "grok", "kimi", "minimax", "qwen",
                ]
                .iter()
                .any(|family| name.to_ascii_lowercase().starts_with(family))
            {
                model.vision = true;
                model.vision_known = true;
                model.input_modalities = Some(normalized_vision_modalities(true));
            }
            if model.chat && model.output.is_none() && name.to_ascii_lowercase().contains("claude")
            {
                model.output = Some(128_000);
            }
        }
        if let Some(metadata) = metadata.as_mut() {
            for (name, model) in &mut models {
                let (image, video, audio) = metadata.media_generation(name, name);
                let registry_generation = image || video || audio;
                let record = metadata.record(name);
                if let Some((context, maximum, percent)) = record {
                    if registry_generation && model.mode.is_none() {
                        model.generator = true;
                    }
                    if context == 0 {
                        model.window = None;
                        model.max_window = None;
                        model.effective_window_percent = None;
                    } else {
                        model.window = Some(context);
                        model.max_window = Some(maximum.max(context));
                        model.effective_window_percent = Some(percent);
                    }
                }
                if let Some(vision) = metadata.vision(name) {
                    model.vision = vision;
                    model.vision_known = true;
                    model.input_modalities = Some(normalized_vision_modalities(vision));
                }
                if let Some((levels, default)) = metadata.catalog_reasoning(name) {
                    model.registry_reasoning = Some((levels, default));
                }
                if let Some((levels, default)) = metadata.stated_reasoning(name) {
                    model.efforts = levels;
                    model.default_effort = default;
                }
            }
        }
        models
    }
    pub fn split_effort<'a>(&self, id: &'a str) -> Option<(&'a str, &'static str)> {
        let id = id.trim();
        if self.routes.iter().any(|r| r.name.trim() == id) {
            return None;
        }
        let (base, suffix) = id.rsplit_once(':')?;
        let level = LEVELS
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(suffix))?
            .0;
        self.routes
            .iter()
            .any(|r| r.name.trim() == base && !r.image() && !r.audio)
            .then_some((base, level))
    }
    pub fn antigravity(&self, home: &std::path::Path) -> Value {
        let mut models: Vec<_> = self
            .models()
            .into_iter()
            .filter(|(_, m)| m.chat && m.window.is_some())
            .collect();
        models.sort_by_key(|(name, _)| name.to_lowercase());
        if models.is_empty() {
            return json!({"list": []});
        }
        let start = std::fs::read(home.join(".gemini/config/config.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["models"]["defaultModelId"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let name = self.split_effort(&start).map_or(start.as_str(), |v| v.0);
        let mut first = models.iter().position(|(n, _)| *n == name).unwrap_or(0);
        if first >= 32 {
            models.swap(31, first);
            first = 31
        }
        models.truncate(32);
        let levels: Vec<_> = models
            .iter()
            .map(|(_, m)| {
                LEVELS
                    .iter()
                    .copied()
                    .filter(|(k, _)| m.efforts.iter().any(|e| e == k))
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut counts = vec![1; models.len()];
        let mut room = 32 - models.len();
        let mut order: Vec<_> = (0..models.len()).collect();
        order.sort_by_key(|i| *i != first);
        // First offer a second choice to every eligible model, with the
        // configured default first. Only after that pass does the default
        // model receive its remaining reasoning ladder. Remaining slots are
        // then distributed by level across the other models.
        for &i in &order {
            if room > 0 && levels[i].len() >= 2 {
                counts[i] = 2;
                room -= 1;
            }
        }
        if counts[first] >= 2 && levels[first].len() > 2 {
            let extra = room.min(levels[first].len() - 2);
            counts[first] += extra;
            room -= extra;
        }
        for n in 3..=LEVELS.len() {
            for &i in &order {
                if i != first && room > 0 && levels[i].len() >= n && counts[i] < n {
                    counts[i] += 1;
                    room -= 1;
                }
            }
        }
        let mut list = vec![];
        for (i, (name, m)) in models.into_iter().enumerate() {
            let window = m.window.unwrap();
            let plain = [("", "")];
            let chosen = if counts[i] == 1 {
                &plain[..]
            } else {
                &levels[i][..counts[i]]
            };
            for level in chosen {
                let (id, label) = if counts[i] == 1 {
                    (name.into(), name.into())
                } else {
                    let (k, l) = *level;
                    (format!("{name}:{k}"), format!("{name} ({l})"))
                };
                let default_output = if name.eq_ignore_ascii_case("deepseek-v4.1-flash") {
                    393_216
                } else {
                    32_768
                };
                let output = window.min(m.output.unwrap_or(default_output));
                let mut row = json!({"modelId":id,"displayName":label,"maxTokens":window + output,"maxOutputTokens":output});
                if m.efforts
                    .iter()
                    .any(|s| !matches!(s.as_str(), "none" | "off"))
                {
                    row["supportsThinking"] = true.into()
                }
                if m.vision {
                    row["supportsImages"] = true.into()
                }
                list.push(row)
            }
        }
        json!({"list":list})
    }

    pub fn antigravity_listing(
        &self,
        listing: &Value,
        home: &std::path::Path,
        hide_generators: bool,
    ) -> Value {
        #[derive(Clone)]
        struct Facts {
            levels: Option<Vec<String>>,
            window: Option<u64>,
            output: Option<u64>,
            vision: Option<bool>,
        }

        struct Info {
            levels: Vec<&'static str>,
            thinks: bool,
            window: u64,
            output: u64,
            vision: bool,
        }

        let positive = |value: &Value| value.as_u64().filter(|number| *number > 0);
        let mut facts = HashMap::<String, Facts>::new();
        let mut names = Vec::<String>::new();
        let mut seen = std::collections::HashSet::<String>::new();
        for row in listing["data"].as_array().into_iter().flatten() {
            let name = row["id"]
                .as_str()
                .or_else(|| row["model_name"].as_str())
                .map(str::trim)
                .unwrap_or("");
            if name.is_empty() || (hide_generators && row_is_generation(row)) {
                continue;
            }
            if seen.insert(name.to_owned()) {
                names.push(name.to_owned());
            }
            let levels = row
                .get("supported_efforts")
                .or_else(|| row.get("supported_reasoning_levels"))
                .and_then(Value::as_array)
                .map(|values| {
                    let mut cleaned = Vec::new();
                    for value in values.iter().filter_map(Value::as_str) {
                        let spelling = value.trim().to_ascii_lowercase();
                        if !spelling.is_empty() && !cleaned.contains(&spelling) {
                            cleaned.push(spelling);
                        }
                    }
                    cleaned
                });
            let window = positive(&row["context_window"])
                .or_else(|| positive(&row["max_input_tokens"]))
                .or_else(|| positive(&row["context_length"]));
            let output = positive(&row["max_output_tokens"]);
            let vision = row["supports_images"]
                .as_bool()
                .or_else(|| row["supports_vision"].as_bool());
            facts.insert(
                name.to_owned(),
                Facts {
                    levels,
                    window,
                    output,
                    vision,
                },
            );
        }
        names.sort_by_key(|name| name.to_ascii_lowercase());

        let catalog = self.models();
        let known = catalog
            .iter()
            .map(|(name, model)| {
                (
                    *name,
                    (
                        model.chat && !model.generator,
                        model.efforts.clone(),
                        model.vision,
                        model.window,
                        model.generator,
                    ),
                )
            })
            .collect::<HashMap<_, _>>();
        if hide_generators {
            names.retain(|name| {
                let route_is_chat = known.get(name.as_str()).is_none_or(|row| row.0);
                route_is_chat && !generation_only(name)
            });
        }
        names.retain(|name| {
            let generator = known.get(name.as_str()).is_some_and(|row| row.4);
            let supplied_window = facts.get(name).and_then(|entry| entry.window).is_some();
            !generator || supplied_window
        });
        let unknown = self.unknown_context_window();
        let mut infos = HashMap::<String, Info>::new();
        for name in &names {
            let fact = facts.get(name);
            let fallback = known.get(name.as_str());
            let declared = fact
                .and_then(|facts| facts.levels.clone())
                .or_else(|| fallback.map(|row| row.1.clone()));
            let (levels, thinks) = match declared {
                Some(declared) => (
                    LEVELS
                        .iter()
                        .filter_map(|(level, _)| {
                            declared
                                .iter()
                                .any(|item| item.eq_ignore_ascii_case(level))
                                .then_some(*level)
                        })
                        .collect::<Vec<_>>(),
                    declared
                        .iter()
                        .any(|level| !matches!(level.as_str(), "none" | "off")),
                ),
                None => (
                    LEVELS.iter().map(|(level, _)| *level).collect::<Vec<_>>(),
                    true,
                ),
            };
            let window = fact
                .and_then(|facts| facts.window)
                .or_else(|| fallback.and_then(|row| row.3))
                .unwrap_or(unknown);
            let output = fact.and_then(|facts| facts.output).unwrap_or(32_768);
            let vision = fact
                .and_then(|facts| facts.vision)
                .unwrap_or_else(|| fallback.is_some_and(|row| row.2));
            infos.insert(
                name.clone(),
                Info {
                    levels,
                    thinks,
                    window,
                    output,
                    vision,
                },
            );
        }
        if names.is_empty() {
            return json!({"list": []});
        }
        let configured = std::fs::read(home.join(".gemini/config/config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|value| {
                value["models"]["defaultModelId"]
                    .as_str()
                    .map(|value| value.trim().to_owned())
            })
            .unwrap_or_default();
        let mut start_name = if names.contains(&configured) {
            configured
        } else {
            configured
                .rsplit_once(':')
                .filter(|(base, level)| {
                    names.contains(&(*base).to_owned())
                        && LEVELS
                            .iter()
                            .any(|(key, _)| key.eq_ignore_ascii_case(level))
                })
                .map_or_else(String::new, |(base, _)| base.to_owned())
        };
        let mut models = names.iter().take(32).cloned().collect::<Vec<_>>();
        if !start_name.is_empty() && !models.contains(&start_name) {
            models[31] = start_name.clone();
        }
        if start_name.is_empty() {
            start_name = models[0].clone();
        }
        let mut priority = vec![start_name.clone()];
        priority.extend(models.iter().filter(|name| **name != start_name).cloned());
        let mut picked = models
            .iter()
            .map(|name| (name.clone(), Vec::<&'static str>::new()))
            .collect::<HashMap<_, _>>();
        let mut room = 32usize.saturating_sub(models.len());
        for name in &priority {
            if room == 0 {
                break;
            }
            let Some(levels) = infos.get(name).map(|info| &info.levels) else {
                continue;
            };
            if levels.len() >= 2 {
                picked.insert(name.clone(), levels[..2].to_vec());
                room -= 1;
            }
        }
        if picked
            .get(&start_name)
            .is_some_and(|levels| levels.len() >= 2)
        {
            let start_levels = infos[&start_name].levels.clone();
            for level in start_levels.into_iter().skip(2) {
                if room == 0 {
                    break;
                }
                picked
                    .get_mut(&start_name)
                    .expect("start model")
                    .push(level);
                room -= 1;
            }
        }
        let max_levels = infos
            .values()
            .map(|info| info.levels.len())
            .max()
            .unwrap_or(0);
        for index in 2..max_levels {
            if room == 0 {
                break;
            }
            for name in &priority {
                if room == 0 {
                    break;
                }
                if name == &start_name {
                    continue;
                }
                let Some(info) = infos.get(name) else {
                    continue;
                };
                if index < info.levels.len()
                    && picked
                        .get(name)
                        .is_none_or(|levels| levels.len() < index + 1)
                {
                    let level = info.levels[index];
                    picked.get_mut(name).expect("listed model").push(level);
                    room -= 1;
                }
            }
        }
        let mut list = Vec::new();
        for name in models {
            let info = &infos[&name];
            let chosen = &picked[&name];
            let variants: Vec<Option<&'static str>> = if chosen.len() >= 2 {
                chosen.iter().copied().map(Some).collect()
            } else {
                vec![None]
            };
            for level in variants {
                let (id, label) = match level {
                    Some(level) => {
                        let label = LEVELS
                            .iter()
                            .find(|(key, _)| *key == level)
                            .map_or(level, |(_, label)| label);
                        (format!("{name}:{level}"), format!("{name} ({label})"))
                    }
                    None => (name.clone(), name.clone()),
                };
                let output = info.window.min(info.output);
                let mut row = json!({
                    "modelId": id,
                    "displayName": label,
                    "maxTokens": info.window + output,
                    "maxOutputTokens": output,
                });
                if info.thinks {
                    row["supportsThinking"] = Value::Bool(true);
                }
                if info.vision {
                    row["supportsImages"] = Value::Bool(true);
                }
                list.push(row);
            }
        }
        json!({"list": list})
    }

    /// Complete Antigravity conversational route listing for the native bridge.
    /// The built-in gateway catalog is intentionally capped to 32 rows, while
    /// the standalone bridge can publish every route and reasoning variant.
    pub fn antigravity_native(&self) -> Value {
        let mut models: Vec<_> = self
            .models()
            .into_iter()
            .filter(|(_, model)| model.chat && model.window.is_some())
            .collect();
        models.sort_by_key(|(name, _)| name.to_ascii_lowercase());
        let mut list = Vec::new();
        for (name, model) in models {
            let levels: Vec<_> = LEVELS
                .iter()
                .copied()
                .filter(|(level, _)| model.efforts.iter().any(|effort| effort == level))
                .collect();
            let variants: Vec<(String, String)> = if levels.len() < 2 {
                // Antigravity only renders an effort menu when a model has
                // at least two choices. A single supported level remains a
                // plain model id, matching the gateway and Python bridge.
                vec![(name.to_string(), name.to_string())]
            } else {
                levels
                    .iter()
                    .map(|(level, label)| (format!("{name}:{level}"), format!("{name} ({label})")))
                    .collect()
            };
            let window = model.window.unwrap_or_default();
            let default_output = if name.eq_ignore_ascii_case("deepseek-v4.1-flash") {
                393_216
            } else {
                32_768
            };
            for (id, label) in variants {
                let output = window.min(model.output.unwrap_or(default_output));
                let mut row = json!({
                    "modelId": id,
                    "displayName": label,
                    "maxTokens": window + output,
                    "maxOutputTokens": output
                });
                if model
                    .efforts
                    .iter()
                    .any(|level| !matches!(level.as_str(), "none" | "off"))
                {
                    row["supportsThinking"] = true.into();
                }
                if model.vision {
                    row["supportsImages"] = true.into();
                }
                list.push(row);
            }
        }
        json!({"list": list})
    }
    pub fn resolve(&self, id: &str) -> Option<&str> {
        let raw = id.trim();
        if raw.is_empty() {
            return None;
        }
        if let Some(r) = self.routes.iter().find(|r| r.name.trim() == raw) {
            return Some(&r.name);
        }
        let stripped = bare(raw);
        for route in &self.routes {
            let public = route.name.trim();
            if public.is_empty() || desktop_keeps_model_id(public) {
                continue;
            }
            let current = claude_desktop_alias(public);
            let digest = current
                .strip_prefix(CLAUDE_ALIAS_PREFIX)
                .expect("derived Claude alias prefix");
            let legacy = format!("{LEGACY_CLAUDE_ALIAS_PREFIX}{digest}");
            if [raw, stripped]
                .iter()
                .any(|candidate| *candidate == current || *candidate == legacy)
            {
                return Some(&route.name);
            }
        }
        if stripped != raw
            && !stripped.is_empty()
            && let Some(route) = self.routes.iter().find(|r| r.name.trim() == stripped)
        {
            return Some(&route.name);
        }
        None
    }
    pub fn listing(&self, path: &str, codex: bool, anthropic: bool) -> Value {
        let native = crate::native_codex_catalog::cached();
        self.listing_inner_with_native(path, codex, anthropic, false, true, &native)
    }

    pub fn listing_base(&self, path: &str, anthropic: bool) -> Value {
        let native = crate::native_codex_catalog::cached();
        self.listing_inner_with_native(path, false, anthropic, false, false, &native)
    }

    pub fn listing_versioned_codex(&self, path: &str) -> Value {
        let native = crate::native_codex_catalog::cached();
        self.listing_inner_with_native(path, true, false, true, false, &native)
    }

    pub fn listing_codex_release(&self, path: &str, native: &[Value]) -> Value {
        self.listing_inner_with_native(path, true, false, false, true, native)
    }

    fn listing_inner_with_native(
        &self,
        path: &str,
        codex: bool,
        anthropic: bool,
        preserve_codex_order: bool,
        registry_reasoning: bool,
        native_catalog: &[Value],
    ) -> Value {
        let selector = path.strip_prefix("/api/model_selector/");
        let mut rows = vec![];
        let catalog_models = self.models_with_native(native_catalog);
        let catalog_base_slug = codex
            .then(|| self.catalog_base_slug(native_catalog))
            .flatten();
        for (name, m) in catalog_models {
            let (_alias, tier) = claude(name, m.window);
            if codex {
                if m.chat {
                    let native_match =
                        native_profile_for_name(name, native_catalog, catalog_base_slug.as_deref());
                    let (native_profile, native_exact) = match native_match {
                        Some((profile, exact)) => (Some(profile), exact),
                        None => (None, false),
                    };
                    let exact_native = native_exact && !preserve_codex_order;
                    let persistent_native = if exact_native {
                        native_profile
                    } else {
                        m.upstream_models.iter().find_map(|upstream| {
                            let slug = upstream.rsplit('/').next().unwrap_or(upstream);
                            native_catalog
                                .iter()
                                .find(|profile| profile["slug"].as_str() == Some(slug))
                        })
                    };
                    let native_persistent = persistent_native.is_some_and(|profile| {
                        profile["supported_reasoning_levels"]
                            .as_array()
                            .is_some_and(|levels| {
                                levels.iter().any(|level| level["effort"] == "persistent")
                            })
                    });
                    let native_persistent_budget = persistent_native
                        .and_then(|profile| {
                            profile["model_messages"]["persistent_turn_budget"].as_object()
                        })
                        .map(|_| {
                            persistent_native.unwrap()["model_messages"]["persistent_turn_budget"]
                                .clone()
                        });
                    let persistent_enabled =
                        m.persistent || (!preserve_codex_order && native_persistent);
                    let levels = reasoning_levels(&m.efforts);
                    let mut messages = json!({"instructions_template":""});
                    if m.persistent && !m.image && !m.video && !m.audio {
                        if let Some(b) = &m.budget {
                            messages["persistent_turn_budget"] = b.clone();
                        }
                    }
                    let base_profile = catalog_base_slug
                        .as_deref()
                        .and_then(|slug| {
                            native_catalog.iter().find(|profile| {
                                profile["slug"].as_str() == Some(slug)
                                    && profile_has_instructions(profile)
                            })
                        })
                        .or_else(|| select_inherited_profile(native_catalog));
                    let inherited_profile = native_profile.or(base_profile).cloned();
                    let inherited_ultra = inherited_profile.as_ref().and_then(|profile| {
                        profile["supported_reasoning_levels"]
                            .as_array()?
                            .iter()
                            .find(|level| level["effort"] == "ultra")
                            .cloned()
                    });
                    let mut row = if preserve_codex_order && !exact_native {
                        let mut fallback = json!({
                            "slug": name,
                            "display_name": name,
                            "description": Value::Null,
                            "default_reasoning_level": Value::Null,
                            "supported_reasoning_levels": [],
                            "shell_type": "unified_exec",
                            "visibility": "list",
                            "supported_in_api": true,
                            "priority": rows.len(),
                            "service_tiers": [],
                            "availability_nux": Value::Null,
                            "upgrade": Value::Null,
                            "support_verbosity": false,
                            "supports_reasoning_summary_parameter": !m.efforts.is_empty(),
                            "supports_reasoning_summaries": !m.efforts.is_empty(),
                            "supports_parallel_tool_calls": name.to_ascii_lowercase().contains("claude") || name.to_ascii_lowercase().contains("deepseek"),
                            "default_verbosity": Value::Null,
                            "apply_patch_tool_type": if name.to_ascii_lowercase().contains("claude") || name.to_ascii_lowercase().contains("deepseek") { json!("freeform") } else { Value::Null },
                            "truncation_policy": {"mode": "tokens", "limit": 10000},
                            "experimental_supported_tools": [],
                            "input_modalities": if name.to_ascii_lowercase().contains("claude") { json!(["text", "image"]) } else { json!(["text"]) },
                            "base_instructions": include_str!("../resources/codex_base_instructions.md"),
                            "supports_search_tool": name.to_ascii_lowercase().contains("claude"),
                        });
                        fallback["supported_reasoning_levels"] = json!(m.efforts.iter().filter(|effort| effort.as_str() != "persistent").map(|effort| json!({"effort":effort,"description":format!("Sends reasoning_effort={effort} upstream")})).collect::<Vec<_>>());
                        fallback
                    } else {
                        inherited_profile.unwrap_or_else(|| json!({"slug":name,"supported_reasoning_levels":levels,"display_name":name,"visibility":"list","supported_in_api":true,"model_messages":messages}))
                    };
                    row["slug"] = json!(name);
                    if !exact_native {
                        row["display_name"] = json!(name);
                        if !preserve_codex_order {
                            row.as_object_mut().unwrap().remove("base_instructions");
                        }
                        row.as_object_mut()
                            .unwrap()
                            .remove("multi_agent_reasoning_effort");
                        if row["tool_mode"] == "code_mode_only" {
                            row["tool_mode"] = json!("code_mode");
                        }
                        row["default_reasoning_summary"] = json!("auto");
                        if !m.efforts.is_empty() {
                            row["supported_reasoning_levels"] = if preserve_codex_order {
                                json!(m.efforts.iter().map(|effort| json!({"effort":effort,"description":format!("Sends reasoning_effort={effort} upstream")})).collect::<Vec<_>>())
                            } else {
                                let mut levels = reasoning_levels(&m.efforts);
                                let has_ultra =
                                    levels.iter().any(|level| level["effort"] == "ultra");
                                let has_delegation_level = m
                                    .efforts
                                    .iter()
                                    .any(|level| level != "none" && level != "off");
                                if !has_ultra
                                    && has_delegation_level
                                    && let Some(ultra) = &inherited_ultra
                                {
                                    levels.push(ultra.clone());
                                }
                                json!(levels)
                            };
                        } else {
                            row["supported_reasoning_levels"] = json!([]);
                        }
                    }
                    if let Some(levels) = row["supported_reasoning_levels"].as_array_mut() {
                        let mut fixed: Vec<Value> = levels
                            .drain(..)
                            .filter(|level| level["effort"] != "persistent")
                            .collect();
                        if persistent_enabled {
                            let position = if fixed.iter().any(|level| level["effort"] == "ultra")
                                && !fixed.iter().any(|level| level["effort"] == "max")
                            {
                                0
                            } else {
                                fixed.len()
                            };
                            fixed.insert(
                                position,
                                json!({"effort":"persistent","description":"Keep working on long-running tasks"}),
                            );
                        }
                        *levels = fixed;
                    }
                    row["visibility"] = json!("list");
                    row["supported_in_api"] = json!(true);
                    // Discovery order must not change the public window. A null
                    // window lets Codex substitute its bundled model profile.
                    if let Some(window) = codex_default_window(name, &m) {
                        row["context_window"] = window.into();
                        row["max_context_window"] = m.max_window.unwrap_or(window).into();
                        row["effective_context_window_percent"] =
                            m.effective_window_percent.unwrap_or(95).into();
                    }
                    if let Some(value) = &m.input_modalities {
                        row["input_modalities"] = json!(value);
                    }
                    if name.eq_ignore_ascii_case("gpt-6.3-astra") {
                        row["input_modalities"] = json!(["text", "image", "audio"]);
                    }
                    if let Some(value) = &m.output_modalities {
                        row["output_modalities"] = json!(value);
                    }
                    if let Some(value) = &m.default_effort {
                        let value =
                            if preserve_codex_order && name.eq_ignore_ascii_case("gpt-6.3-astra") {
                                "medium"
                            } else {
                                value.as_str()
                            };
                        row["default_reasoning_level"] = json!(value);
                    }
                    let preserve_messages = preserve_codex_order && !exact_native;
                    let persistent_budget = if persistent_enabled {
                        m.budget
                            .clone()
                            .or_else(|| {
                                row["model_messages"]
                                    .get("persistent_turn_budget")
                                    .filter(|value| value.is_object())
                                    .cloned()
                            })
                            .or_else(|| native_persistent_budget.clone())
                    } else {
                        None
                    };
                    if preserve_messages
                        && persistent_budget.is_some()
                        && !row["model_messages"].is_object()
                    {
                        row["model_messages"] = json!({});
                    }
                    if let Some(messages) =
                        row.get_mut("model_messages").and_then(Value::as_object_mut)
                    {
                        let template = messages
                            .get("instructions_template")
                            .cloned()
                            .unwrap_or(json!(""));
                        messages.clear();
                        if !preserve_messages {
                            messages.insert("instructions_template".into(), template);
                        }
                        if let Some(value) = persistent_budget {
                            messages.insert("persistent_turn_budget".into(), value);
                        }
                    }
                    if !preserve_codex_order
                        && row["model_messages"]["instructions_template"]
                            .as_str()
                            .is_some_and(|template| !template.trim().is_empty())
                    {
                        row.as_object_mut().unwrap().remove("base_instructions");
                    }
                    if preserve_codex_order && !exact_native {
                        let allowed = [
                            "slug",
                            "display_name",
                            "description",
                            "priority",
                            "visibility",
                            "supported_in_api",
                            "upgrade",
                            "service_tiers",
                            "availability_nux",
                            "support_verbosity",
                            "shell_type",
                            "supports_reasoning_summary_parameter",
                            "supports_reasoning_summaries",
                            "supports_parallel_tool_calls",
                            "default_verbosity",
                            "apply_patch_tool_type",
                            "truncation_policy",
                            "experimental_supported_tools",
                            "input_modalities",
                            "context_window",
                            "max_context_window",
                            "effective_context_window_percent",
                            "supports_search_tool",
                            "use_responses_lite",
                            "supported_reasoning_levels",
                            "default_reasoning_level",
                            "base_instructions",
                            "model_messages",
                        ];
                        if let Some(object) = row.as_object_mut() {
                            object.retain(|key, _| allowed.contains(&key.as_str()));
                            object.entry("description").or_insert(Value::Null);
                            object.entry("context_window").or_insert(Value::Null);
                            object.entry("availability_nux").or_insert(Value::Null);
                            object.entry("upgrade").or_insert(Value::Null);
                            object.entry("service_tiers").or_insert(json!([]));
                            object.entry("support_verbosity").or_insert(json!(false));
                            object.entry("default_verbosity").or_insert(Value::Null);
                            object.entry("apply_patch_tool_type").or_insert(Value::Null);
                            object
                                .entry("truncation_policy")
                                .or_insert(json!({"mode":"tokens","limit":10000}));
                            object
                                .entry("experimental_supported_tools")
                                .or_insert(json!([]));
                            object.entry("supports_search_tool").or_insert(json!(false));
                            object.entry("use_responses_lite").or_insert(json!(false));
                        }
                    }
                    rows.push(row);
                }
                continue;
            }
            if selector.is_some() && (m.image || m.audio) && !m.chat {
                continue;
            }
            if selector.is_some() {
                if m.chat {
                    let mut row = json!({"id":name,"section":"main"});
                    if let Some(n) = m.max_input.or(m.window) {
                        row["runtime"] = json!({"max_input_tokens":n})
                    }
                    if let Some(t) = tier {
                        row["behaves_as"] = json!(t)
                    }
                    rows.push(row)
                }
                continue;
            }
            let (cost_mode, cost_input, cost_output) =
                crate::model_contexts::facts_for(&self.doc, name);
            let exact_mode = m.mode.clone().or(cost_mode);
            let mut row = json!({
                "id": name,
                "object": "model",
                "created": 1677610602,
                "owned_by": "openai"
            });
            if !anthropic && !m.descriptions.is_empty() {
                row["description"] = json!(m.descriptions.join("\n"));
            }
            let lower_name = name.to_ascii_lowercase();
            let generation_only_name = generation_only(name);
            let conversation = m.conversation(name);
            if conversation && !anthropic {
                row["pi_compat"] =
                    json!({"openai-responses":{"supportsMidConvoSystemMessages":true}});
            }
            let fallback_mode = m.mode.as_deref().or_else(|| {
                if m.audio {
                    Some("audio_generation")
                } else if m.video {
                    Some("video_generation")
                } else if m.image || lower_name.contains("gpt-image") {
                    Some("image_generation")
                } else if m.embedding {
                    Some("embedding")
                } else if m.chat
                    && !generation_only_name
                    && (lower_name.contains("claude") || lower_name.contains("deepseek"))
                {
                    Some("chat")
                } else {
                    None
                }
            });
            if let Some(mode) = exact_mode.or_else(|| {
                (!self.runtime_config.is_some() || !generation_only_name)
                    .then(|| fallback_mode.map(str::to_owned))
                    .flatten()
            }) {
                row["mode"] = json!(mode);
            }
            if let Some(value) = m.max_input.or(cost_input).or_else(|| {
                name.to_ascii_lowercase()
                    .contains("claude")
                    .then(|| m.window.unwrap_or(1_000_000))
            }) {
                row["max_input_tokens"] = value.into();
            }
            if let Some(value) = m.output.or(cost_output) {
                row["max_output_tokens"] = value.into();
            } else if lower_name.contains("deepseek-v4.1-flash") {
                row["max_output_tokens"] = json!(393_216);
            }
            let context = m
                .window
                .zip(m.max_window.or(m.window))
                .map(|(context, maximum)| {
                    (context, maximum, m.effective_window_percent.unwrap_or(95))
                });
            if let Some((context, maximum, percent)) = context {
                row["context_window"] = context.into();
                row["max_context_window"] = maximum.into();
                row["effective_context_window_percent"] = percent.into();
            }
            if !conversation {
                row["conversation"] = json!(false);
            }
            if conversation {
                if m.vision_known {
                    row["input_modalities"] = json!(normalized_vision_modalities(m.vision));
                    row["supports_vision"] = json!(m.vision);
                } else if let Some(value) = &m.input_modalities {
                    row["input_modalities"] = json!(value);
                }
                let (efforts, default_effort) = if registry_reasoning && !codex && !anthropic {
                    m.public_reasoning()
                } else {
                    (m.efforts.as_slice(), m.default_effort.as_ref())
                };
                let efforts: Vec<_> = efforts
                    .iter()
                    .filter(|effort| effort.as_str() != "persistent")
                    .map(|effort| {
                        if effort == "none" {
                            "off".to_owned()
                        } else {
                            effort.clone()
                        }
                    })
                    .collect();
                if !efforts.is_empty()
                    || (registry_reasoning && !codex && !anthropic && self.runtime_config.is_some())
                {
                    row["supported_efforts"] = json!(efforts);
                }
                if let Some(effort) = default_effort {
                    let effort = if name.eq_ignore_ascii_case("gpt-6.3-astra") {
                        "medium"
                    } else {
                        effort.as_str()
                    };
                    row["default_reasoning_level"] = json!(effort);
                }
                if let Some(value) = &m.output_modalities {
                    row["output_modalities"] = json!(value);
                }
            }
            rows.push(row);
        }
        if codex && preserve_codex_order {
            let order = self.public_order();
            rows.sort_by_key(|row| {
                order
                    .get(row["slug"].as_str().unwrap_or(""))
                    .copied()
                    .unwrap_or(usize::MAX)
            });
            for (priority, row) in rows.iter_mut().enumerate() {
                row["priority"] = json!(priority);
            }
        } else if codex {
            rows.sort_by_key(|row| {
                let id = row["slug"]
                    .as_str()
                    .or_else(|| row["id"].as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                (!id.starts_with("gpt-"), id)
            });
            for (priority, row) in rows.iter_mut().enumerate() {
                row["priority"] = json!(priority + 1);
            }
        } else {
            let order = self.public_order();
            rows.sort_by_key(|row| {
                order
                    .get(row["id"].as_str().unwrap_or(""))
                    .copied()
                    .unwrap_or(usize::MAX)
            });
        }
        if codex {
            return json!({"models":rows});
        }
        if let Some(s) = selector {
            return json!({"model_selector_config":[{"id":s,"models":rows}]});
        }
        if anthropic {
            let mut shaped = Vec::with_capacity(rows.len());
            for row in rows {
                let name = row["id"].as_str().unwrap_or("").to_owned();
                let generation = row["conversation"] == false || row_is_generation(&row);
                let window = row["context_window"]
                    .as_u64()
                    .or_else(|| row["max_input_tokens"].as_u64())
                    .map(|window| window.min(1_000_000));
                let (alias, tier) = claude(&name, window);
                let mut result = json!({
                    "type": if generation { "image" } else { "model" },
                    "id": name,
                    "display_name": name,
                    "created_at": "2023-02-28T18:56:42Z",
                    "max_input_tokens": window,
                    "max_tokens": row["max_output_tokens"].as_u64(),
                });
                if !generation {
                    result["claude_alias"] = alias.into();
                    if let Some(tier) = tier {
                        result["behaves_as"] = tier.into();
                    }
                    if let Some(modalities) = row.get("input_modalities") {
                        result["input_modalities"] = modalities.clone();
                    }
                    if let Some(vision) = row.get("supports_vision").and_then(Value::as_bool) {
                        result["supports_vision"] = vision.into();
                    }
                    let levels = row["supported_efforts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(|level| if level == "off" { "none" } else { level })
                        .collect::<Vec<_>>();
                    if !levels.is_empty() {
                        let mut effort = serde_json::Map::from_iter([(
                            "supported".to_owned(),
                            Value::Bool(true),
                        )]);
                        for level in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
                            effort.insert(
                                level.to_owned(),
                                json!({"supported": levels.contains(&level)}),
                            );
                        }
                        result["capabilities"] = json!({
                            "effort": effort,
                            "thinking": {
                                "supported": true,
                                "types": {
                                    "enabled": {"supported": true},
                                    "disabled": {"supported": levels.contains(&"none")}
                                }
                            }
                        });
                    }
                }
                shaped.push(result);
            }
            rows = shaped;
            let first_id = rows
                .first()
                .map(|row| row["id"].clone())
                .unwrap_or(Value::Null);
            let last_id = rows
                .last()
                .map(|row| row["id"].clone())
                .unwrap_or(Value::Null);
            return json!({
                "data":rows,
                "has_more":false,
                "first_id":first_id,
                "last_id":last_id
            });
        }
        json!({"data":rows,"object":"list"})
    }
}

#[cfg(test)]
mod tests {
    use crate::config::Config;
    use serde_json::json;

    #[test]
    fn chat_picker_uses_public_identity_order_windows_and_only_conversational_children() {
        let config = Config::parse(
            r#"
model_list:
  - model_name: 'Demo[1m]'
    litellm_params: {model: openai/first, api_base: 'http://127.0.0.1:1', order: 4}
    model_info: {id: 'aaaa1111', mode: chat, max_input_tokens: 1000000}
  - model_name: 'demo[1m]'
    litellm_params: {model: openai/second, api_base: 'http://127.0.0.1:1', order: 1}
    model_info: {id: 'bbbb2222', mode: chat}
  - model_name: 'Demo[1m]'
    litellm_params: {model: openai/third, api_base: 'http://127.0.0.1:1', order: 2}
    model_info: {id: 'cccc3333', mode: embedding}
  - model_name: 'Demo[1m]'
    litellm_params: {model: openai/fourth, api_base: 'http://127.0.0.1:1', order: 3}
    model_info: {id: 'dddd4444', mode: chat, max_input_tokens: 1000000}
  - model_name: 'Picture'
    litellm_params: {model: openai/gpt-image-1, api_base: 'http://127.0.0.1:1'}
    model_info: {id: 'eeee5555', mode: image_generation}
"#,
        )
        .unwrap();
        let choices = config.chat_choices();
        let listing = config.listing("/v1/models", false, false);
        let public = listing["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["conversation"] != false)
            .collect::<Vec<_>>();
        assert_eq!(choices.len(), 2);
        assert_eq!(choices.len(), public.len());
        for (choice, row) in choices.iter().zip(public) {
            assert_eq!(choice.id, row["id"]);
            assert_eq!(choice.context_window, row["context_window"].as_u64());
            assert!(row.get("deployments").is_none());
        }
        assert_eq!(choices[0].id, "Demo[1m]");
        assert_eq!(
            choices[0]
                .deployments
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            ["dddd4444", "aaaa1111"]
        );
        assert_eq!(choices[1].deployments[0].id, "bbbb2222");
    }

    #[test]
    fn public_and_claude_ids_resolve_without_folding_public_case() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: MyGPT
    litellm_params: {model: openai/gpt-4.1, order: 1}
    model_info: {provider: relay, api_key_name: primary, max_input_tokens: 1000000}
"#;
        let config = Config::parse(raw).unwrap();
        assert_eq!(config.resolve("MyGPT"), Some("MyGPT"));
        assert!(config.resolve("mygpt").is_none());
        assert_eq!(config.resolve("claude-mythos-804ae2"), Some("MyGPT"));
        let rows = config.listing("/v1/models", false, false);
        assert_eq!(rows["data"][0]["max_input_tokens"], 1_000_000);
        assert_eq!(
            rows["data"][0]["pi_compat"]["openai-responses"]["supportsMidConvoSystemMessages"],
            true
        );
        assert!(rows["data"][0]["claude_alias"].is_null());
        let selector = config.listing("/api/model_selector/cc", false, true);
        assert_eq!(
            selector["model_selector_config"][0]["models"][0]["runtime"]["max_input_tokens"],
            1_000_000
        );
    }

    #[test]
    fn claude_aliases_trim_names_and_accept_legacy_and_context_suffix_forms() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: deepseek-v4.1-flash
    litellm_params: {model: openai/deepseek-v4.1-flash, order: 1}
    model_info: {provider: relay, api_key_name: primary, max_input_tokens: 500000}
  - model_name: claude-opus-5-5
    litellm_params: {model: openai/claude-opus-5-5, order: 2}
    model_info: {provider: relay, api_key_name: primary, max_input_tokens: 500000}
  - model_name: "  padded-name  "
    litellm_params: {model: openai/padded-name, order: 3}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: Demo
    litellm_params: {model: openai/demo, order: 4}
    model_info: {provider: relay, api_key_name: primary}
"#;
        let config = Config::parse(raw).unwrap();
        assert_eq!(
            config.resolve("  deepseek-v4.1-flash  "),
            Some("deepseek-v4.1-flash")
        );
        assert_eq!(
            config.resolve("claude-mythos-eb1394"),
            Some("deepseek-v4.1-flash")
        );
        for spelling in [
            "claude-fable-eb1394",
            "claude-fable-eb1394[1m]",
            "claude-fable-eb1394[1M]",
            "  claude-fable-eb1394[1M]  ",
            "claude-mythos-eb1394[1m]",
        ] {
            assert_eq!(
                config.resolve(spelling),
                Some("deepseek-v4.1-flash"),
                "{spelling}"
            );
        }
        let padded_alias = super::claude_desktop_alias("padded-name");
        assert_eq!(
            super::claude_desktop_alias(" kimi-k3.1-pro "),
            "claude-mythos-f0bb7e"
        );
        assert!(super::desktop_keeps_model_id(" anthropic/claude-x "));
        assert!(!super::desktop_keeps_model_id(" claude-gpt-test "));
        assert_eq!(
            super::claude("  deepseek-v4.1-flash  ", Some(1_000_000)).0,
            "claude-mythos-eb1394[1m]"
        );
        assert_eq!(
            config.resolve(&format!(" {padded_alias}[1M] ")),
            Some("padded-name")
        );
        let padded_legacy = padded_alias.replacen("claude-mythos-", "claude-fable-", 1);
        assert_eq!(config.resolve(&padded_legacy), Some("padded-name"));

        for spelling in [
            "claude-opus-5-5[1m]",
            "claude-opus-5-5[1M]",
            "  claude-opus-5-5[1m]  ",
            "deepseek-v4.1-flash[1m]",
            "deepseek-v4.1-flash[1M]",
        ] {
            let expected = if spelling.contains("claude") {
                "claude-opus-5-5"
            } else {
                "deepseek-v4.1-flash"
            };
            assert_eq!(config.resolve(spelling), Some(expected), "{spelling}");
        }
        for spelling in [
            "claude-mythos-000000",
            "claude-fable-000000[1m]",
            "claude-mythos-eb1394[1m]junk",
            "claude-mythos-EB1394",
            "[1m]",
            "   ",
        ] {
            assert!(config.resolve(spelling).is_none(), "{spelling}");
        }
        let kept_alias = super::claude_desktop_alias("claude-opus-5-5");
        assert!(config.resolve(&kept_alias).is_none());
        assert_eq!(config.split_effort(" Demo:high "), Some(("Demo", "high")));
    }

    #[test]
    fn served_context_suffix_names_take_precedence_over_bare_resolution() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: claude-opus-5-5[1m]
    litellm_params: {model: openai/claude-opus-5-5, order: 1}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: deepseek-v4.1-flash
    litellm_params: {model: openai/deepseek-v4.1-flash, order: 2}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: deepseek-v4.1-flash[1m]
    litellm_params: {model: openai/deepseek-v4.1-flash, order: 3}
    model_info: {provider: relay, api_key_name: primary}
"#;
        let config = Config::parse(raw).unwrap();
        assert_eq!(
            config.resolve(" claude-opus-5-5[1m] "),
            Some("claude-opus-5-5[1m]")
        );
        assert!(config.resolve("claude-opus-5-5").is_none());
        assert!(config.resolve("claude-opus-5-5[1M]").is_none());
        assert_eq!(
            config.resolve("deepseek-v4.1-flash[1m]"),
            Some("deepseek-v4.1-flash[1m]")
        );
        assert_eq!(
            config.resolve("deepseek-v4.1-flash"),
            Some("deepseek-v4.1-flash")
        );
        assert_eq!(
            config.resolve("claude-mythos-eb1394"),
            Some("deepseek-v4.1-flash")
        );
        let suffixed_alias = super::claude_desktop_alias("deepseek-v4.1-flash[1m]");
        assert_eq!(
            config.resolve(&suffixed_alias),
            Some("deepseek-v4.1-flash[1m]")
        );
    }

    #[test]
    fn published_vision_capabilities_match_openai_and_anthropic_shapes() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: KnownVision
    litellm_params: {model: openai/vendor/known, order: 1}
    model_info:
      provider: relay
      api_key_name: primary
      supports_vision: true
      input_modalities: [text]
  - model_name: DisabledVision
    litellm_params: {model: openai/vendor/disabled, order: 2}
    model_info:
      provider: relay
      api_key_name: primary
      supports_vision: false
      input_modalities: [text, image]
  - model_name: ModalitiesOnly
    litellm_params: {model: openai/vendor/modalities, order: 3}
    model_info:
      provider: relay
      api_key_name: primary
      input_modalities: [text, image]
  - model_name: TextOnly
    litellm_params: {model: openai/vendor/text, order: 4}
    model_info:
      provider: relay
      api_key_name: primary
      input_modalities: [text]
  - model_name: claude-opus-5-5
    litellm_params: {model: openai/claude-opus-5-5, order: 5}
    model_info: {provider: relay, api_key_name: primary, supports_vision: false}
  - model_name: gpt-disabled
    litellm_params: {model: openai/gpt-disabled, order: 6}
    model_info: {provider: relay, api_key_name: primary, supports_vision: false}
  - model_name: Mixed
    litellm_params: {model: openai/vendor/sight, order: 7}
    model_info: {provider: relay, api_key_name: primary, supports_vision: true}
  - model_name: Mixed
    litellm_params: {model: openai/vendor/plain, order: 8}
    model_info: {provider: relay, api_key_name: primary, supports_vision: false}
  - model_name: plain-unknown
    litellm_params: {model: openai/vendor/unknown, order: 9}
    model_info: {provider: relay, api_key_name: primary}
"#;
        let config = Config::parse(raw).unwrap();
        for listing in [
            config.listing("/v1/models", false, false),
            config.listing("/v1/models", false, true),
        ] {
            let rows = listing["data"].as_array().unwrap();
            let row = |name: &str| {
                rows.iter()
                    .find(|row| row["id"] == name)
                    .unwrap_or_else(|| panic!("missing {name}: {listing}"))
            };
            for name in ["KnownVision", "ModalitiesOnly"] {
                assert_eq!(row(name)["supports_vision"], true, "{name}");
                assert_eq!(
                    row(name)["input_modalities"],
                    json!(["text", "image"]),
                    "{name}"
                );
            }
            for name in [
                "DisabledVision",
                "TextOnly",
                "claude-opus-5-5",
                "gpt-disabled",
                "Mixed",
            ] {
                assert_eq!(row(name)["supports_vision"], false, "{name}");
                assert_eq!(row(name)["input_modalities"], json!(["text"]), "{name}");
            }
            assert!(row("plain-unknown").get("supports_vision").is_none());
            assert!(row("plain-unknown").get("input_modalities").is_none());
        }
    }

    #[test]
    fn generation_catalog_row_is_not_advertised_as_chat() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: CustomGPT
    litellm_params: {model: openai/gpt-4.1, order: 1}
    model_info: {provider: relay, api_key_name: primary, max_input_tokens: 1000000}
  - model_name: Generate
    litellm_params: {model: openai/dall-e-3, order: 2}
    model_info: {provider: relay, api_key_name: primary}
"#;
        let config = Config::parse(raw).unwrap();
        let selector = config.listing("/api/model_selector/cc", false, true);
        assert_eq!(
            selector["model_selector_config"][0]["models"][0]["id"],
            "CustomGPT"
        );
        assert_eq!(
            selector["model_selector_config"][0]["models"][0]["behaves_as"],
            "claude-opus-5-5"
        );
        let listing = config.listing("/v1/models", false, false);
        assert!(
            listing["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| { r["id"] == "Generate" && r["conversation"] == false })
        );
        assert_eq!(listing["object"], "list");
    }

    #[test]
    fn declared_route_catalog_metadata_reaches_openai_and_codex_surfaces() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: Capable
    litellm_params: {model: openai/gpt-4.1, order: 1}
    model_info:
      provider: relay
      api_key_name: primary
      max_input_tokens: 256000
      context_window: 128000
      max_context_window: 256000
      effective_context_window_percent: 85
      input_modalities: [text, image]
      output_modalities: [text]
      supports_vision: true
      supported_reasoning_levels: [low, high]
      default_reasoning_level: high
"#;
        let config = Config::parse(raw).unwrap();
        let openai = config.listing("/v1/models", false, false)["data"][0].clone();
        assert_eq!(openai["context_window"], 128000);
        assert_eq!(openai["max_context_window"], 256000);
        assert_eq!(openai["effective_context_window_percent"], 85);
        assert_eq!(openai["input_modalities"], json!(["text", "image"]));
        assert_eq!(openai["output_modalities"], json!(["text"]));
        assert_eq!(openai["default_reasoning_level"], "high");
        assert_eq!(openai["supports_vision"], true);

        let codex = config.listing("/codex/models", true, false)["models"][0].clone();
        assert_eq!(codex["context_window"], 128000);
        assert_eq!(codex["max_context_window"], 256000);
        assert_eq!(codex["effective_context_window_percent"], 85);
        assert_eq!(codex["default_reasoning_level"], "high");
    }

    #[test]
    fn responses_adapter_prefix_does_not_override_persistent_surface_identity() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: chat-fallback
    litellm_params: {model: openai/responses/gpt-test, order: 1}
    model_info:
      provider: relay
      api_key_name: primary
      upstream_url_surface: openai/chat
      upstream_protocol_mode: fallback
      supports_codex_persistent_mode: true
  - model_name: implicit-prefix
    litellm_params: {model: openai/responses/gpt-test, order: 2}
    model_info:
      provider: relay
      api_key_name: primary
      supports_codex_persistent_mode: true
  - model_name: custom-chat
    litellm_params:
      model: gpt-test
      custom_llm_provider: relay
      order: 3
    model_info:
      provider: relay
      api_key_name: primary
      supports_codex_persistent_mode: true
  - model_name: responses-surface
    litellm_params: {model: openai/gpt-test, order: 4}
    model_info:
      provider: relay
      api_key_name: primary
      upstream_url_surface: openai/responses
      upstream_protocol_mode: fixed
      supports_codex_persistent_mode: true
"#;
        let config = Config::parse(raw).unwrap();
        let listing = config.listing("/codex/models", true, false);
        let has_persistent = |slug: &str| {
            listing["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["slug"] == slug)
                .unwrap()["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .any(|level| level["effort"] == "persistent")
        };
        for slug in ["chat-fallback", "implicit-prefix", "custom-chat"] {
            assert!(!has_persistent(slug), "{slug}");
        }
        assert!(has_persistent("responses-surface"));
    }

    #[test]
    fn versioned_codex_listing_preserves_native_persistent_mode_per_deployment() {
        let profile = json!({
            "slug":"gpt-6.3-astra",
            "supported_reasoning_levels":[
                {"effort":"high"},
                {"effort":"persistent","description":"Keep working"}
            ],
            "model_messages":{"persistent_turn_budget":{
                "instructions":"Check your work.",
                "deadline_template":"Finish by {{ deadline }}.",
                "budget_seconds":3600
            }}
        });
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: gpt-6.3-astra
    litellm_params: {model: openai/gpt-6.3-astra, order: 1}
    model_info: {provider: relay, api_key_name: primary}
"#;
        let config = Config::parse(raw).unwrap();
        let listing = config.listing_inner_with_native(
            "/codex/models",
            true,
            false,
            true,
            false,
            std::slice::from_ref(&profile),
        );
        let model = &listing["models"][0];
        assert!(
            model["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .any(|level| level["effort"] == "persistent")
        );
        assert_eq!(
            model["model_messages"]["persistent_turn_budget"]["budget_seconds"],
            3600
        );

        let mixed = Config::parse(&format!(
            "{raw}  - model_name: gpt-6.3-astra\n    litellm_params: {{model: openai/other-model, order: 2}}\n    model_info: {{provider: relay, api_key_name: primary}}\n"
        ))
        .unwrap();
        let listing = mixed.listing_inner_with_native(
            "/codex/models",
            true,
            false,
            true,
            false,
            std::slice::from_ref(&profile),
        );
        assert!(
            !listing["models"][0]["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .any(|level| level["effort"] == "persistent")
        );

        let explicit_false = Config::parse(&raw.replace(
            "model_info: {provider: relay, api_key_name: primary}",
            "model_info: {provider: relay, api_key_name: primary, supports_codex_persistent_mode: false}",
        ))
        .unwrap();
        let listing = explicit_false.listing_inner_with_native(
            "/codex/models",
            true,
            false,
            true,
            false,
            std::slice::from_ref(&profile),
        );
        assert!(
            !listing["models"][0]["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .any(|level| level["effort"] == "persistent")
        );
    }

    #[test]
    fn media_models_are_hidden_from_codex_and_explicit_types_override_detection() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: qwen-image
    litellm_params: {model: openai/qwen-image, order: 1}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: flux-3
    litellm_params: {model: openai/flux-3, order: 2}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: flux-3-klein
    litellm_params: {model: openai/flux-3-klein, order: 3}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: midjourney-v8.2
    litellm_params: {model: openai/midjourney-v8.2, order: 4}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: pixverse-v7(720p)
    litellm_params: {model: openai/pixverse-v7(720p), order: 5}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: wan-3.0-video(1080p)
    litellm_params: {model: openai/wan-3.0-video(1080p), order: 6}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: qwen4-max
    litellm_params: {model: openai/qwen4-max, order: 7}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: manual-chat
    litellm_params: {model: openai/qwen-image, order: 8}
    model_info: {provider: relay, api_key_name: primary, mode: chat}
  - model_name: manual-video
    litellm_params: {model: openai/gpt-5, order: 9}
    model_info: {provider: relay, api_key_name: primary, mode: video_generation}
  - model_name: manual-embedding
    litellm_params: {model: openai/gpt-5, order: 10}
    model_info: {provider: relay, api_key_name: primary, mode: embedding}
"#;
        let config = Config::parse(raw).unwrap();
        let native = [];
        let codex =
            config.listing_inner_with_native("/codex/models", true, false, true, false, &native);
        let codex_names: Vec<_> = codex["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["slug"].as_str())
            .collect();
        assert_eq!(codex_names, vec!["qwen4-max", "manual-chat"]);

        let openai =
            config.listing_inner_with_native("/v1/models", false, false, false, true, &native);
        let row = |name: &str| {
            openai["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == name)
                .unwrap()
        };
        assert_eq!(row("qwen-image")["conversation"], false);
        assert_eq!(row("qwen-image")["mode"], "image_generation");
        assert_eq!(row("pixverse-v7(720p)")["conversation"], false);
        assert_eq!(row("pixverse-v7(720p)")["mode"], "video_generation");
        assert_eq!(row("wan-3.0-video(1080p)")["mode"], "video_generation");
        assert_eq!(row("manual-chat")["mode"], "chat");
        assert_eq!(row("manual-chat").get("conversation"), None);
        assert_eq!(row("manual-video")["mode"], "video_generation");
        assert_eq!(row("manual-video")["conversation"], false);
        assert_eq!(row("manual-embedding")["mode"], "embedding");
        assert_eq!(row("manual-embedding")["conversation"], false);
    }

    #[test]
    fn generation_metadata_and_channel_names_are_consistent_across_catalogs() {
        let mut doc = json!({
            "general_settings":{"master_key":"client"},
            "providers":{"local":{"api_base":"http://127.0.0.1:9/v1","api_keys":[{"name":"default","value":"fixture"}]}},
            "model_list":[]
        });
        let cases = [
            ("MF-B-HappyWanPrime", json!({}), "video_generation"),
            ("QJ-PixVerseV7", json!({}), "video_generation"),
            ("wan-3.0-per-second", json!({}), "video_generation"),
            ("image2.6-pro", json!({}), "image_generation"),
            (
                "new-picture",
                json!({"output_modalities":["image"]}),
                "image_generation",
            ),
            (
                "new-voice",
                json!({"output_modalities":[{"type":"audio"}]}),
                "audio_generation",
            ),
            ("MF-MuseAudio2", json!({}), "audio_generation"),
            ("seedream-5-5", json!({}), "image_generation"),
            ("new-clip", json!({"type":"video"}), "video_generation"),
            (
                "new-task",
                json!({"supported_endpoint_types":["openai", "video-create"]}),
                "video_generation",
            ),
            (
                "vision-chat",
                json!({"input_modalities":["text","image","audio","video"],"output_modalities":["text"],"description":"支持: 视频", "remark":"支持: 图片"}),
                "chat",
            ),
            (
                "audio-chat",
                json!({"output_modalities":["text","audio"]}),
                "chat",
            ),
            (
                "manual-chat",
                json!({"mode":"chat","description":"支持: 视频"}),
                "chat",
            ),
        ];
        for (index, (name, info, _)) in cases.iter().enumerate() {
            let mut info = info.clone();
            info["provider"] = json!("local");
            info["api_key_name"] = json!("default");
            doc["model_list"].as_array_mut().unwrap().push(json!({
                "model_name":name,
                "litellm_params":{"model":format!("openai/{name}"),"order":index + 1},
                "model_info":info
            }));
        }
        let config = Config::parse(&serde_yaml::to_string(&doc).unwrap()).unwrap();
        let openai = config.listing_inner_with_native("/v1/models", false, false, false, true, &[]);
        for (name, _, mode) in &cases {
            let row = openai["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == *name)
                .unwrap();
            let route = config
                .routes
                .iter()
                .find(|route| route.name == *name)
                .unwrap();
            let chat = *mode == "chat";
            assert_eq!(row["conversation"] == false, !chat, "{name}: {row}");
            assert_eq!(
                !route.image() && !route.video() && !route.audio,
                chat,
                "{name}"
            );
            if !chat {
                assert_eq!(row["mode"], *mode, "{name}");
            }
        }
        for (path, codex) in [
            ("/codex/models", true),
            ("/v1/models", true),
            ("/api/model_selector/cc", false),
        ] {
            let listing = config.listing_inner_with_native(path, codex, false, true, false, &[]);
            let rows = if codex {
                &listing["models"]
            } else {
                &listing["model_selector_config"][0]["models"]
            }
            .as_array()
            .unwrap();
            let names: Vec<_> = rows
                .iter()
                .filter_map(|row| row[if codex { "slug" } else { "id" }].as_str())
                .collect();
            assert_eq!(names.len(), 3, "{path}: {names:?}");
            assert!(
                names
                    .iter()
                    .all(|name| ["vision-chat", "audio-chat", "manual-chat"].contains(name)),
                "{path}: {names:?}"
            );
        }
    }

    #[test]
    fn native_antigravity_listing_keeps_all_routes_and_reasoning_variants() {
        let mut raw = String::from(
            "general_settings: {master_key: sk-router}\nproviders: {default: {api_base: https://relay.example/v1, api_key: sk-upstream}}\nmodel_list:\n",
        );
        for index in 0..20 {
            raw.push_str(&format!(
                "  - model_name: model-{index}\n    litellm_params: {{model: openai/model-{index}, api_base: https://relay.example/v1, api_key: sk-upstream, order: {index}}}\n    model_info: {{provider: default, context_window: 128000, max_output_tokens: 8000, supported_reasoning_levels: [low, high]}}\n"
            ));
        }
        let config = Config::parse(&raw).unwrap();
        let gateway = config.antigravity(std::path::Path::new("/nonexistent"));
        let native = config.antigravity_native();
        assert_eq!(gateway["list"].as_array().unwrap().len(), 32);
        assert_eq!(native["list"].as_array().unwrap().len(), 40);
        assert!(
            native["list"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["modelId"] == "model-19:high")
        );
    }

    #[test]
    fn native_antigravity_listing_keeps_single_effort_as_plain_model() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers: {default: {api_base: https://relay.example/v1, api_key: sk-upstream}}
model_list:
  - model_name: one-effort
    litellm_params: {model: openai/one-effort}
    model_info: {context_window: 64000, max_output_tokens: 4000, supported_reasoning_levels: [high]}
  - model_name: many-efforts
    litellm_params: {model: openai/many-efforts}
    model_info: {context_window: 64000, max_output_tokens: 4000, supported_reasoning_levels: [low, high]}
"#;
        let config = Config::parse(raw).unwrap();
        let rows = config.antigravity_native()["list"]
            .as_array()
            .unwrap()
            .clone();
        assert!(rows.iter().any(|row| row["modelId"] == "one-effort"));
        let single = rows
            .iter()
            .find(|row| row["modelId"] == "one-effort")
            .unwrap();
        assert_eq!(single["maxTokens"], 68_000);
        assert_eq!(single["maxOutputTokens"], 4_000);
        let gateway = config.antigravity(std::path::Path::new("/nonexistent"));
        let gateway_single = gateway["list"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["modelId"] == "one-effort")
            .unwrap();
        assert_eq!(gateway_single["maxTokens"], 68_000);
        assert_eq!(gateway_single["maxOutputTokens"], 4_000);
        assert!(!rows.iter().any(|row| row["modelId"] == "one-effort:high"));
        assert!(rows.iter().any(|row| row["modelId"] == "many-efforts:low"));
        assert!(rows.iter().any(|row| row["modelId"] == "many-efforts:high"));
    }

    #[test]
    fn antigravity_gateway_spreads_second_efforts_before_extending_default() {
        let mut raw = String::from(
            "general_settings: {master_key: sk-router}\nproviders: {default: {api_base: https://relay.example/v1, api_key: sk-upstream}}\nmodel_list:\n",
        );
        for index in 0..20 {
            let levels = if index == 0 {
                "[low, medium, high, xhigh, max]"
            } else {
                "[low, medium]"
            };
            raw.push_str(&format!(
                "  - model_name: model-{index}\n    litellm_params: {{model: openai/model-{index}, api_base: https://relay.example/v1, api_key: sk-upstream}}\n    model_info: {{provider: default, context_window: 128000, supported_reasoning_levels: {levels}}}\n"
            ));
        }
        let config = Config::parse(&raw).unwrap();
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".gemini/config/config.json");
        crate::config::save(&path, r#"{"models":{"defaultModelId":"model-0:high"}}"#).unwrap();
        let rows = config.antigravity(home.path())["list"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(rows.len(), 32);
        assert!(rows.iter().any(|row| row["modelId"] == "model-19:medium"));
        assert!(!rows.iter().any(|row| row["modelId"] == "model-2:medium"));
        assert!(!rows.iter().any(|row| row["modelId"] == "model-0:high"));
    }

    #[test]
    fn versioned_codex_listing_keeps_public_order_and_route_defaults() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: zeta-model
    litellm_params: {model: openai/zeta, order: 1}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: alpha-model
    litellm_params: {model: openai/alpha, order: 2}
    model_info: {provider: relay, api_key_name: primary}
"#;
        let config = Config::parse(raw).unwrap();
        let ordered = config.listing_versioned_codex("/models");
        assert_eq!(ordered["models"][0]["slug"], "zeta-model");
        assert_eq!(ordered["models"][1]["slug"], "alpha-model");
        assert_eq!(ordered["models"][0]["priority"], 0);
        assert_eq!(ordered["models"][1]["priority"], 1);
        assert_eq!(
            ordered["models"][0]["base_instructions"],
            include_str!("../resources/codex_base_instructions.md")
        );
        assert_eq!(ordered["models"][0]["shell_type"], "unified_exec");
        assert!(ordered["models"][0].get("model_messages").is_none());
        let native_order = config.listing("/codex/models", true, false);
        assert_eq!(native_order["models"][0]["slug"], "alpha-model");
        assert_eq!(native_order["models"][1]["slug"], "zeta-model");
    }

    #[test]
    fn versioned_codex_listing_preserves_image_modalities() {
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: gpt-6.3-astra
    litellm_params: {model: openai/gpt-6.3-astra, order: 1}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: gpt-6.3-astra(pro)
    litellm_params: {model: openai/gpt-6.3-astra, order: 2}
    model_info: {provider: relay, api_key_name: primary, supports_vision: true}
  - model_name: gpt-6.3-astra(text)
    litellm_params: {model: openai/gpt-6.3-astra, order: 3}
    model_info: {provider: relay, api_key_name: primary, supports_vision: false}
"#;
        let config = Config::parse(raw).unwrap();
        let listing = config.listing_versioned_codex("/codex/models");
        let rows = listing["models"].as_array().unwrap();
        let base = rows
            .iter()
            .find(|row| row["slug"] == "gpt-6.3-astra")
            .unwrap();
        let pro = rows
            .iter()
            .find(|row| row["slug"] == "gpt-6.3-astra(pro)")
            .unwrap();
        let text = rows
            .iter()
            .find(|row| row["slug"] == "gpt-6.3-astra(text)")
            .unwrap();
        assert_eq!(base["input_modalities"], json!(["text", "image", "audio"]));
        assert_eq!(pro["input_modalities"], json!(["text", "image"]));
        assert_eq!(text["input_modalities"], json!(["text"]));
    }

    #[test]
    fn runtime_registry_metadata_reaches_catalog_surfaces() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("router.yaml");
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: cache-window
    litellm_params: {model: openai/vendor/cache-window, order: 1}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: cache-reasoning
    litellm_params: {model: openai/vendor/cache-reasoning, order: 2, api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_BASE}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: cache-video
    litellm_params: {model: openai/vendor/cache-video, order: 3}
    model_info: {provider: relay, api_key_name: primary}
"#;
        std::fs::write(&config_path, raw).unwrap();
        std::fs::write(
            directory.path().join("model-contexts.json"),
            json!({
                "records": {
                    "openai/vendor/cache-window": {
                        "context_window": 777_000,
                        "max_context_window": 888_000,
                        "effective_context_window_percent": 90,
                        "source": "test",
                        "priority": 40,
                        "supports_vision": true
                    },
                    "vendor/cache-reasoning": {
                        "context_window": 333_000,
                        "max_context_window": 333_000,
                        "source": "test",
                        "priority": 40
                    },
                    "vendor/cache-video": {
                        "type": "video",
                        "source": "test",
                        "priority": 40
                    }
                },
                "stated_reasoning": {
                    "vendor/cache-reasoning": {
                        "reasoning": true,
                        "supported_reasoning_levels": ["none", "low", "max"],
                        "default_reasoning_level": "max"
                    }
                },
                "stated_reasoning_by_provider": {
                    "workbuddy": {
                        "vendor/cache-reasoning": {
                            "reasoning": true,
                            "supported_reasoning_levels": ["none", "low", "max"],
                            "default_reasoning_level": "max"
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let mut config = Config::parse(raw).unwrap();
        config.set_runtime_config(&config_path);

        let plain = config.listing("/v1/models", false, false);
        let rows = plain["data"].as_array().unwrap();
        let window = rows.iter().find(|row| row["id"] == "cache-window").unwrap();
        assert_eq!(window["context_window"], 777_000);
        assert_eq!(window["max_context_window"], 888_000);
        assert_eq!(window["effective_context_window_percent"], 95);
        assert_eq!(window["supports_vision"], true);
        assert_eq!(window["input_modalities"], json!(["text", "image"]));

        let reasoning = rows
            .iter()
            .find(|row| row["id"] == "cache-reasoning")
            .unwrap();
        assert_eq!(reasoning["supported_efforts"], json!(["off", "low", "max"]));
        assert_eq!(reasoning["default_reasoning_level"], "max");

        let video = rows.iter().find(|row| row["id"] == "cache-video").unwrap();
        assert_eq!(video["conversation"], false);
        assert!(video.get("context_window").is_none());

        let codex = config.listing_versioned_codex("/codex/models");
        let codex_reasoning = codex["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["slug"] == "cache-reasoning")
            .unwrap();
        let efforts: Vec<_> = codex_reasoning["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|level| level["effort"].as_str())
            .collect();
        assert_eq!(efforts, vec!["none", "low", "max"]);
        assert_eq!(codex_reasoning["default_reasoning_level"], "max");

        let antigravity = config.antigravity_native();
        assert!(antigravity["list"].as_array().unwrap().iter().all(|row| {
            !row["modelId"]
                .as_str()
                .unwrap_or("")
                .starts_with("cache-video")
        }));
    }

    #[test]
    fn provider_scoped_stated_reasoning_stays_on_its_own_managed_routes() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("router.yaml");
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: sk-upstream}]
model_list:
  - model_name: gpt-6.3-astra(pro)
    litellm_params: {model: openai/gpt-6.3-astra, order: 1}
    model_info: {provider: relay, api_key_name: primary}
"#;
        std::fs::write(&config_path, raw).unwrap();
        let stale = json!({
            "reasoning": true,
            "supported_reasoning_levels": ["low", "medium", "high", "xhigh"],
            "default_reasoning_level": "high"
        });
        let workbuddy = json!({
            "reasoning": true,
            "supported_reasoning_levels": ["low", "medium", "high", "xhigh", "max"],
            "default_reasoning_level": "high"
        });
        std::fs::write(
            directory.path().join("model-contexts.json"),
            json!({
                "records": {"dummy-model": {
                    "context_window": 128000,
                    "max_context_window": 128000,
                    "source": "test",
                    "priority": 1
                }},
                "stated_reasoning": {
                    "gpt-6.3-astra": stale,
                    "deepseek-v4.1-flash": workbuddy
                },
                "stated_reasoning_by_provider": {
                    "workbuddy-global": {"gpt-6.3-astra": stale},
                    "workbuddy": {"deepseek-v4.1-flash": workbuddy}
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut config = Config::parse(raw).unwrap();
        config.set_runtime_config(&config_path);
        let listed = config.listing("/v1/models", false, false);
        let row = listed["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "gpt-6.3-astra(pro)")
            .unwrap();
        let efforts: Vec<_> = row["supported_efforts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|value| value.as_str())
            .collect();
        assert!(efforts.contains(&"max"), "pro ladder lost max: {efforts:?}");
        let mut metadata =
            crate::model_contexts::ListingMetadata::new(&json!({}), Some(&config_path));
        assert_eq!(metadata.stated_reasoning("gpt-6.3-astra(pro)"), None);

        let workbuddy_config = directory.path().join("workbuddy.yaml");
        std::fs::write(
            &workbuddy_config,
            "model_list:\n  - model_name: deepseek-v4.1-flash\n    litellm_params: {model: openai/deepseek-v4.1-flash, api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_BASE}\n",
        )
        .unwrap();
        let mut workbuddy_metadata =
            crate::model_contexts::ListingMetadata::new(&json!({}), Some(&workbuddy_config));
        assert_eq!(
            workbuddy_metadata.stated_reasoning("deepseek-v4.1-flash"),
            Some((
                vec![
                    "low".to_owned(),
                    "medium".to_owned(),
                    "high".to_owned(),
                    "xhigh".to_owned(),
                    "max".to_owned()
                ],
                Some("high".to_owned())
            ))
        );
    }
}
