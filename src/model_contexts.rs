use crate::{config::text, runtime::Runtime};
use serde_json::{Value, json};
use std::{
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const UNKNOWN_CONTEXT_WINDOW: u64 = 500_000;
const GPT_DEFAULT_CONTEXT_WINDOW: u64 = 500_000;
const UNKNOWN_CONTEXT_SETTING: &str = "YOUNG_ROUTER_UNKNOWN_MODEL_CONTEXT_WINDOW";
const REFRESH_SETTING: &str = "YOUNG_ROUTER_MODEL_CONTEXT_REFRESH_HOURS";
const DEFAULT_REFRESH_HOURS: u64 = 6;
const REFRESH_THROTTLE_SECONDS: f64 = 300.0;
const MAX_UPSTREAM_BYTES: usize = 8 * 1024 * 1024;
const CACHE_FILE: &str = "model-contexts.json";
const LEGACY_CACHE_FILES: [&str; 2] = [
    "young-router-model-contexts.json",
    "litellm-menu-model-contexts.json",
];
const PI_SOURCE: &str = "https://pi.dev/api/models";
const CODEX_SOURCE: &str =
    "https://raw.githubusercontent.com/openai/codex/main/codex-rs/models-manager/models.json";
const MODELS_DEV_SOURCE: &str = "https://models.dev/models.json";
const VIDEO_SOURCE: &str = "https://openrouter.ai/api/v1/videos/models";
const MODEL_CONTEXT_SOURCES: [&str; 4] = [PI_SOURCE, CODEX_SOURCE, MODELS_DEV_SOURCE, VIDEO_SOURCE];
const SOURCE_PRIORITIES: [u32; 4] = [40, 30, 20, 10];
pub(crate) const REASONING_LEVELS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
const PI_REASONING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

static CACHE_WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

type Fetcher = Box<dyn FnMut(&str) -> Result<Value, String> + Send + 'static>;
type Clock = Box<dyn Fn() -> f64 + Send + 'static>;

fn wall_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

#[derive(Default)]
struct CostEntry {
    max_input_tokens: Option<u64>,
    max_tokens: Option<u64>,
    mode: Option<String>,
}

struct CostMap {
    records: HashMap<String, CostEntry>,
    families: HashMap<Vec<String>, HashSet<String>>,
}

fn is_version_token(token: &str) -> bool {
    let digits = token.strip_prefix('v').unwrap_or(token);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn mode_family(model_id: &str) -> Vec<String> {
    let tokens: Vec<_> = model_id
        .trim()
        .to_ascii_lowercase()
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect();
    let mut family = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        if is_version_token(&tokens[index]) {
            while index < tokens.len() && is_version_token(&tokens[index]) {
                index += 1;
            }
            family.push("<version>".to_owned());
        } else {
            family.push(tokens[index].clone());
            index += 1;
        }
    }
    if family.last().is_some_and(|token| token == "<version>") {
        family.pop();
    }
    family
}

fn mode_family_candidates(model_id: &str) -> Vec<Vec<String>> {
    let mut raw = model_id.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return Vec::new();
    }
    if let Some((prefix, _)) = raw.split_once('@') {
        raw = prefix.to_owned();
    }
    if let Some(stripped) = raw.strip_prefix("models/") {
        raw = stripped.to_owned();
    }
    let parts: Vec<_> = raw.split('/').filter(|part| !part.is_empty()).collect();
    let mut candidates = vec![mode_family(&raw)];
    for index in 1..parts.len() {
        let tail = parts[index..].join("/");
        let count = tail
            .split(|character: char| !character.is_ascii_alphanumeric())
            .filter(|token| !token.is_empty())
            .count();
        if count >= 2 {
            candidates.push(mode_family(&tail));
        }
    }
    let mut unique = Vec::new();
    for family in candidates {
        if !family.is_empty()
            && family.first().is_some_and(|token| token != "<version>")
            && !unique.contains(&family)
        {
            unique.push(family);
        }
    }
    unique
}

impl CostMap {
    fn load() -> Self {
        const RAW: &str = include_str!("../resources/litellm-model-contexts.json");
        let payload: Value = serde_json::from_str(RAW).expect("bundled model context cost map");
        let mut records = HashMap::new();
        let mut families: HashMap<Vec<String>, HashSet<String>> = HashMap::new();
        for (name, row) in payload.as_object().into_iter().flatten() {
            let max_input_tokens = positive(&row["max_input_tokens"]);
            let max_tokens = positive(&row["max_tokens"]);
            let mode = row["mode"]
                .as_str()
                .map(str::trim)
                .filter(|mode| !mode.is_empty())
                .map(str::to_ascii_lowercase);
            records.insert(
                name.clone(),
                CostEntry {
                    max_input_tokens,
                    max_tokens,
                    mode: mode.clone(),
                },
            );
            if let Some(mode) = mode {
                for family in mode_family_candidates(name) {
                    families.entry(family).or_default().insert(mode.clone());
                }
            }
        }
        Self { records, families }
    }

    fn record(&self, model_ids: &[&str]) -> Option<Record> {
        for model_id in model_ids {
            for candidate in Registry::candidates(model_id) {
                let Some(entry) = self.records.get(&candidate) else {
                    continue;
                };
                if let Some(context) = entry.max_input_tokens.or(entry.max_tokens) {
                    return Some(Record::new(context, context, 15, false, "litellm"));
                }
            }
        }
        None
    }

    fn exact_facts(&self, model_ids: &[&str]) -> (Option<String>, Option<u64>, Option<u64>) {
        let mut mode = None;
        let mut input = None;
        let mut output = None;
        for model_id in model_ids {
            for candidate in Registry::candidates(model_id) {
                let Some(entry) = self.records.get(&candidate) else {
                    continue;
                };
                if mode.is_none() {
                    mode = entry.mode.clone();
                }
                if input.is_none() {
                    input = entry.max_input_tokens;
                }
                if output.is_none() {
                    output = entry.max_tokens;
                }
            }
        }
        (mode, input, output)
    }

    fn mode(&self, model_ids: &[&str]) -> Option<String> {
        for model_id in model_ids {
            for candidate in Registry::candidates(model_id) {
                if let Some(mode) = self
                    .records
                    .get(&candidate)
                    .and_then(|entry| entry.mode.as_ref())
                {
                    return Some(mode.clone());
                }
            }
        }
        for model_id in model_ids {
            for family in mode_family_candidates(model_id) {
                if let Some(modes) = self.families.get(&family)
                    && modes.len() == 1
                {
                    return modes.iter().next().cloned();
                }
            }
        }
        None
    }
}

static COST_MAP: LazyLock<CostMap> = LazyLock::new(CostMap::load);

pub(crate) fn claude_prompt_caching(model: &str, info: &Value) -> bool {
    let model = model.to_ascii_lowercase();
    if !model.contains("claude") {
        return false;
    }
    if let Some(supported) = info["supports_prompt_caching"].as_bool() {
        return supported;
    }
    // The bundled Anthropic Claude families all support explicit breakpoints.
    // Keep unknown relay aliases out unless their deployment declares support.
    let name = model.strip_suffix("[1m]").unwrap_or(&model);
    COST_MAP.records.contains_key(name) || COST_MAP.mode(&[name]).as_deref() == Some("chat")
}

/// Metadata resolved once for one model-listing request.
///
/// LiteLLM builds `/v1/models` from two independent registries: its cost map
/// supplies `mode` and token limits, while Mothaw's context registry
/// adds the managed context window and the generator/conversation marker.  The
/// runtime config path is required for the second half; tests that construct
/// an inline config without a file keep the deterministic catalog defaults.
pub struct ListingMetadata {
    registry: Option<Arc<Mutex<Registry>>>,
    committed: Value,
    route_models: HashMap<String, Vec<String>>,
}

pub fn unknown_context_window_for(config: Option<&Path>) -> u64 {
    config
        .and_then(|path| Runtime::open(&runtime_root(path)).ok())
        .map_or(UNKNOWN_CONTEXT_WINDOW, |settings| {
            runtime_context_window(&settings)
        })
}

impl ListingMetadata {
    pub fn new(doc: &Value, config: Option<&Path>) -> Self {
        let Some(config) = config else {
            return Self {
                registry: None,
                committed: doc.clone(),
                route_models: HashMap::new(),
            };
        };
        let committed: Value = fs::read_to_string(config)
            .ok()
            .and_then(|raw| serde_yaml::from_str(&raw).ok())
            .unwrap_or_else(|| doc.clone());
        let mut route_models = HashMap::<String, Vec<String>>::new();
        for row in committed["model_list"].as_array().into_iter().flatten() {
            let public_name = text(&row["model_name"]).trim();
            let model = route_model_id(row);
            if !public_name.is_empty() && !model.is_empty() {
                route_models
                    .entry(public_name.to_owned())
                    .or_default()
                    .push(model);
            }
        }
        Self {
            registry: Some(shared_listing_registry(config)),
            committed,
            route_models,
        }
    }

    pub fn record(&mut self, public_name: &str) -> Option<(u64, u64, u64)> {
        let registry = self.registry.as_ref()?;
        let mut registry = registry.lock().unwrap();
        let record = registry.record_for(public_name);
        Some((
            record.context_window,
            record.max_context_window,
            record.effective_context_window_percent,
        ))
    }

    pub fn vision(&mut self, public_name: &str) -> Option<bool> {
        self.registry
            .as_ref()?
            .lock()
            .unwrap()
            .vision_for(public_name)
    }

    /// Configured public model names in document order, unique by name.
    /// Mirrors the original registry's ``public_names()`` route index.
    pub fn public_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut seen = HashSet::new();
        for row in self.committed["model_list"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let name = text(&row["model_name"]).trim();
            if !name.is_empty() && seen.insert(name.to_owned()) {
                names.push(name.to_owned());
            }
        }
        names
    }

    fn route_model_ids(&self, public_name: &str) -> Vec<String> {
        self.route_models
            .get(public_name)
            .cloned()
            .unwrap_or_default()
    }

    /// Managed provider integrations configured for a public route group.
    /// Provider catalog statements are only shared with routes on the same
    /// integration, never with unrelated relays that spell the same model id.
    fn route_provider_ids(&self, public_name: &str) -> Vec<String> {
        let mut providers = Vec::new();
        for row in self.committed["model_list"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| text(&row["model_name"]).trim() == public_name)
        {
            let params = &row["litellm_params"];
            let mut configured = text(&params["api_base"]).trim();
            if configured.is_empty() {
                let provider = text(&row["model_info"]["provider"]);
                configured = text(&self.committed["providers"][provider]["api_base"]).trim();
            }
            if let Some(provider) = crate::config::managed_provider_for_base(configured)
                && !providers
                    .iter()
                    .any(|seen: &String| seen.eq_ignore_ascii_case(provider))
            {
                providers.push(provider.to_owned());
            }
        }
        providers
    }

    pub fn image_generation(&mut self, public_name: &str) -> bool {
        let mut ids = self.route_model_ids(public_name);
        if ids.is_empty() {
            ids.push(public_name.to_owned());
        }
        let names: Vec<&str> = ids.iter().map(String::as_str).collect();
        self.registry
            .as_ref()
            .is_some_and(|registry| registry.lock().unwrap().states_image_generation(&names))
    }

    pub fn video_generation(&mut self, public_name: &str) -> bool {
        let mut ids = self.route_model_ids(public_name);
        if ids.is_empty() {
            ids.push(public_name.to_owned());
        }
        let names: Vec<&str> = ids.iter().map(String::as_str).collect();
        self.registry
            .as_ref()
            .is_some_and(|registry| registry.lock().unwrap().states_video_generation(&names))
    }

    pub fn audio_generation(&mut self, public_name: &str) -> bool {
        let mut ids = self.route_model_ids(public_name);
        if ids.is_empty() {
            ids.push(public_name.to_owned());
        }
        let names: Vec<&str> = ids.iter().map(String::as_str).collect();
        self.registry
            .as_ref()
            .is_some_and(|registry| registry.lock().unwrap().states_audio_generation(&names))
    }

    // Each alias has its own ordered deployments. The first cost-map mode
    // is significant, so resolve each group before combining the results.
    pub fn media_generation(&self, public_name: &str, model_id: &str) -> (bool, bool, bool) {
        let Some(registry) = &self.registry else {
            return (false, false, false);
        };
        let mut registry = registry.lock().unwrap();
        registry.sync_cache();
        let resolve = |name: &str| {
            let names: Vec<&str> = match self.route_models.get(name) {
                Some(ids) if !ids.is_empty() => ids.iter().map(String::as_str).collect(),
                _ => vec![name],
            };
            (
                registry.image_generation_loaded(&names),
                registry.video_generation_loaded(&names),
                registry.audio_generation_loaded(&names),
            )
        };
        let public = resolve(public_name);
        if public_name == model_id {
            return public;
        }
        let upstream = resolve(model_id);
        (
            public.0 || upstream.0,
            public.1 || upstream.1,
            public.2 || upstream.2,
        )
    }

    /// Public routes the original ``_image_generation_models`` helper names:
    /// every configured public name whose deployment model ids (or whose own
    /// name) the context registry states as image generators.
    pub fn image_generation_models(&mut self) -> Vec<String> {
        let names = self.public_names();
        names
            .into_iter()
            .filter(|name| self.image_generation(name))
            .collect()
    }

    /// Public routes the original ``_video_generation_models`` helper names.
    pub fn video_generation_models(&mut self) -> Vec<String> {
        let names = self.public_names();
        names
            .into_iter()
            .filter(|name| self.video_generation(name))
            .collect()
    }

    /// Public routes the original ``_audio_generation_models`` helper names.
    pub fn audio_generation_models(&mut self) -> Vec<String> {
        let names = self.public_names();
        names
            .into_iter()
            .filter(|name| self.audio_generation(name))
            .collect()
    }

    pub fn catalog_reasoning(&self, public_name: &str) -> Option<(Vec<String>, Option<String>)> {
        let registry = self.registry.as_ref()?;
        let providers = self.route_provider_ids(public_name);
        let mut registry = registry.lock().unwrap();
        registry.sync_cache();
        let registry = &*registry;
        let route_ids = self.route_model_ids(public_name);
        let stated: Vec<_> = route_ids
            .iter()
            .filter_map(|model_id| registry.wire_stated_reasoning_scoped(model_id, &providers))
            .collect();
        if !stated.is_empty() {
            return common_reasoning(&stated).map(ReasoningCapability::into_listing);
        }
        let mut ids = route_ids;
        if !ids.iter().any(|id| id == public_name) {
            ids.push(public_name.to_owned());
        }
        let mut known = false;
        let mut declared = Vec::new();
        for model_id in &ids {
            if let Some(capability) = registry.wire_stated_reasoning_scoped(model_id, &providers) {
                known = true;
                declared.push(capability);
                continue;
            }
            if let Some(capability) = registry.wire_reasoning_with(model_id, Some(&providers)) {
                known = true;
                if let Some(capability) = capability {
                    declared.push(capability);
                }
            }
        }
        if !known {
            return Some(
                ReasoningCapability {
                    reasoning: Some(true),
                    levels: REASONING_LEVELS
                        .iter()
                        .map(|level| (*level).to_owned())
                        .collect(),
                    default: Some("medium".into()),
                    thinking_level_map: None,
                }
                .into_listing(),
            );
        }
        if declared.is_empty() {
            return Some((Vec::new(), None));
        }
        common_reasoning(&declared).map(ReasoningCapability::into_listing)
    }

    pub fn stated_reasoning(&mut self, public_name: &str) -> Option<(Vec<String>, Option<String>)> {
        let mut names = self.route_model_ids(public_name);
        if !names.iter().any(|name| name == public_name) {
            names.push(public_name.to_owned());
        }
        let registry = self.registry.as_ref()?;
        let providers = self.route_provider_ids(public_name);
        let mut registry = registry.lock().unwrap();
        registry.sync_cache();
        let registry = &*registry;
        for name in names {
            if let Some(capability) = registry.wire_stated_reasoning_scoped(&name, &providers) {
                return Some(capability.into_listing());
            }
        }
        None
    }

    /// The reasoning policy that applies to one deployment of ``public_name``.
    /// The candidate model ids follow the original deployment model-id list:
    /// the stored upstream model, ``model_info.model`` and the request's model
    /// name, each also qualified by the deployment's provider names.
    pub(crate) fn reasoning_for_route(
        &self,
        public_name: &str,
        stored_model: &str,
        model_info_model: Option<&str>,
        providers: &[String],
    ) -> Option<ReasoningCapability> {
        let registry = self.registry.as_ref()?;
        let mut registry = registry.lock().unwrap();
        registry.sync_cache();
        let registry = &*registry;
        let mut models: Vec<String> = Vec::new();
        for value in [Some(stored_model), model_info_model, Some(public_name)] {
            let Some(model_id) = value.map(str::trim).filter(|value| !value.is_empty()) else {
                continue;
            };
            let lowered = model_id.to_ascii_lowercase();
            let mut candidates: Vec<String> = Vec::new();
            for provider in providers {
                let provider = provider.trim().to_ascii_lowercase();
                if provider.is_empty() || lowered.starts_with(&format!("{provider}/")) {
                    continue;
                }
                let candidate = format!("{provider}/{model_id}");
                if !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
            if !candidates.iter().any(|candidate| candidate == model_id) {
                candidates.push(model_id.to_owned());
            }
            for candidate in candidates {
                if !models.contains(&candidate) {
                    models.push(candidate);
                }
            }
        }
        for model_id in &models {
            if let Some(capability) =
                registry.reasoning_for_model_id_scoped(model_id, Some(providers))
            {
                return Some(capability);
            }
        }
        for model_id in &models {
            if let Some(capability) =
                registry.reasoning_for_wire_model_id_scoped(model_id, Some(providers))
            {
                return Some(capability);
            }
        }
        if public_name.trim().is_empty() {
            None
        } else {
            registry.reasoning_for_wire_model_id_scoped(public_name.trim(), Some(providers))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReasoningCapability {
    pub(crate) reasoning: Option<bool>,
    pub(crate) levels: Vec<String>,
    pub(crate) default: Option<String>,
    pub(crate) thinking_level_map: Option<BTreeMap<String, Option<String>>>,
}

impl ReasoningCapability {
    fn into_listing(self) -> (Vec<String>, Option<String>) {
        (self.levels, self.default)
    }
}

fn default_reasoning_level(levels: &[String], preferred: Option<&str>) -> Option<String> {
    let preferred = preferred.map(|value| {
        let normalized = value.trim().to_ascii_lowercase();
        if normalized == "off" {
            "none".to_owned()
        } else {
            normalized
        }
    });
    if let Some(preferred) = preferred
        && levels.iter().any(|level| level == &preferred)
    {
        return Some(preferred);
    }
    [
        "medium", "low", "minimal", "high", "xhigh", "max", "ultra", "none",
    ]
    .into_iter()
    .find(|candidate| levels.iter().any(|level| level == candidate))
    .map(str::to_owned)
}

fn states_reasoning_levels(fields: &serde_json::Map<String, Value>) -> bool {
    fields.contains_key("supported_reasoning_levels") || fields.contains_key("thinking_level_map")
}

fn reasoning_from_fields(fields: &serde_json::Map<String, Value>) -> Option<ReasoningCapability> {
    let reasoning = fields.get("reasoning").and_then(Value::as_bool);
    let map = fields.get("thinking_level_map").and_then(Value::as_object);
    let declared_values = fields
        .get("supported_reasoning_levels")
        .and_then(Value::as_array);
    let declared: Option<Vec<String>> = declared_values.map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(|level| {
                if matches!(level, "off" | "none") {
                    "none".to_owned()
                } else {
                    level.to_owned()
                }
            })
            .filter(|level| REASONING_LEVELS.contains(&level.as_str()))
            .collect()
    });
    let levels = if reasoning == Some(false) {
        vec!["none".to_owned()]
    } else if let Some(map) = map {
        let supported: Vec<String> = PI_REASONING_LEVELS
            .iter()
            .filter_map(|level| {
                let present = map.contains_key(*level);
                let mapped = map.get(*level).and_then(Value::as_str);
                if mapped.is_none() && present {
                    return None;
                }
                if matches!(*level, "xhigh" | "max") && !present {
                    return None;
                }
                Some(if *level == "off" {
                    "none".to_owned()
                } else {
                    (*level).to_owned()
                })
            })
            .collect();
        if let Some(declared) = declared {
            declared
                .into_iter()
                .filter(|level| supported.contains(level))
                .collect()
        } else {
            supported
        }
    } else if let Some(declared) = declared {
        declared
    } else if reasoning == Some(true) {
        REASONING_LEVELS
            .iter()
            .take(5)
            .map(|level| (*level).to_owned())
            .collect()
    } else {
        return None;
    };
    // Fields are normalized on read, but keep the canonical order for cache
    // entries written directly by older publishers.
    let levels: Vec<String> = REASONING_LEVELS
        .iter()
        .filter(|level| levels.iter().any(|item| item == *level))
        .map(|level| (*level).to_owned())
        .collect();
    let thinking_level_map = map.map(|map| {
        map.iter()
            .map(|(level, mapped)| {
                let key = if level == "off" {
                    "none"
                } else {
                    level.as_str()
                };
                (key.to_owned(), mapped.as_str().map(str::to_owned))
            })
            .collect()
    });
    let default = default_reasoning_level(
        &levels,
        fields
            .get("default_reasoning_level")
            .and_then(Value::as_str),
    );
    Some(ReasoningCapability {
        reasoning,
        levels,
        default,
        thinking_level_map,
    })
}

fn common_reasoning(resolved: &[ReasoningCapability]) -> Option<ReasoningCapability> {
    let first = resolved.first()?;
    let levels: Vec<String> = REASONING_LEVELS
        .iter()
        .filter(|level| {
            resolved
                .iter()
                .all(|capability| capability.levels.iter().any(|item| item == **level))
        })
        .map(|level| (*level).to_owned())
        .collect();
    let reasoning_values: BTreeSet<_> = resolved
        .iter()
        .map(|capability| capability.reasoning)
        .collect();
    let reasoning = (reasoning_values.len() == 1)
        .then(|| reasoning_values.into_iter().next().flatten())
        .flatten();
    let common_map = first
        .thinking_level_map
        .as_ref()
        .filter(|mapping| {
            resolved
                .iter()
                .all(|capability| capability.thinking_level_map.as_ref() == Some(*mapping))
        })
        .cloned();
    let preferred = resolved
        .iter()
        .filter_map(|capability| capability.default.as_deref())
        .find(|level| levels.iter().any(|item| item == level))
        .or(first.default.as_deref());
    let default = default_reasoning_level(&levels, preferred);
    Some(ReasoningCapability {
        reasoning,
        levels,
        default,
        thinking_level_map: common_map,
    })
}

fn consensus_reasoning(resolved: &[ReasoningCapability]) -> Option<ReasoningCapability> {
    if resolved.is_empty() {
        return None;
    }
    let defaults: BTreeSet<_> = resolved
        .iter()
        .filter_map(|capability| capability.default.clone())
        .collect();
    let agreed_default = (defaults.len() == 1).then(|| defaults.into_iter().next().unwrap());
    let reasons: BTreeSet<_> = resolved
        .iter()
        .map(|capability| capability.reasoning)
        .collect();
    let reasoning = (reasons.len() == 1)
        .then(|| reasons.into_iter().next().flatten())
        .flatten();
    let mapped = resolved.iter().any(|capability| {
        capability
            .thinking_level_map
            .as_ref()
            .is_some_and(|map| !map.is_empty())
    });
    let voters: Vec<_> = resolved
        .iter()
        .filter(|capability| !capability.levels.is_empty())
        .collect();
    if voters.is_empty() {
        return Some(ReasoningCapability {
            reasoning,
            levels: Vec::new(),
            default: None,
            thinking_level_map: None,
        });
    }
    if !mapped {
        let levels: Vec<String> = REASONING_LEVELS
            .iter()
            .filter(|level| {
                let count = voters
                    .iter()
                    .filter(|capability| capability.levels.iter().any(|item| item == **level))
                    .count();
                count * 2 > voters.len()
            })
            .map(|level| (*level).to_owned())
            .collect();
        let preferred = agreed_default
            .clone()
            .filter(|level| levels.contains(level));
        return Some(ReasoningCapability {
            reasoning,
            default: default_reasoning_level(&levels, preferred.as_deref()),
            levels,
            thinking_level_map: None,
        });
    }
    let mut ladder = BTreeMap::new();
    let mut served_levels = Vec::new();
    for level in REASONING_LEVELS {
        let serving: Vec<_> = voters
            .iter()
            .filter(|capability| capability.levels.iter().any(|item| item == level))
            .collect();
        if serving.len() * 2 <= voters.len() {
            ladder.insert(level.to_owned(), None);
            continue;
        }
        served_levels.push((*level).to_owned());
        let values: Vec<String> = serving
            .iter()
            .filter_map(|capability| {
                capability
                    .thinking_level_map
                    .as_ref()
                    .and_then(|map| map.get(level))
                    .cloned()
                    .flatten()
            })
            .collect();
        let mut best: Option<(&String, usize)> = None;
        for value in &values {
            let count = values
                .iter()
                .filter(|candidate| *candidate == value)
                .count();
            if best.is_none_or(|(_, current)| count > current) {
                best = Some((value, count));
            }
        }
        if let Some((value, _)) = best {
            ladder.insert((*level).to_owned(), Some(value.clone()));
        }
    }
    if served_levels.is_empty() {
        return None;
    }
    let preferred = agreed_default
        .as_deref()
        .filter(|level| served_levels.iter().any(|item| item == level));
    Some(ReasoningCapability {
        reasoning,
        default: default_reasoning_level(&served_levels, preferred),
        levels: served_levels,
        thinking_level_map: Some(ladder),
    })
}

pub fn facts_for(doc: &Value, public_name: &str) -> (Option<String>, Option<u64>, Option<u64>) {
    let mut models: Vec<&str> = doc["model_list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| text(&row["model_name"]).trim() == public_name)
        .filter_map(|row| {
            let model = text(&row["litellm_params"]["model"]).trim();
            (!model.is_empty()).then_some(model)
        })
        .collect();
    models.push(public_name);
    COST_MAP.exact_facts(&models)
}

/// LiteLLM's `get_model_info(model).max_input_tokens` equivalent.
/// Keep this separate from the listing registry, which describes the
/// user-facing model context and can intentionally expose a different tier.
pub(crate) fn litellm_input_context_window(model: &str) -> Option<u64> {
    COST_MAP.exact_facts(&[model]).1
}

#[derive(Clone, Debug)]
struct Record {
    context: u64,
    max: u64,
    priority: u32,
    bundled: bool,
    effective_percent: u64,
    source: String,
    data: serde_json::Map<String, Value>,
}

impl Record {
    fn new(context: u64, max: u64, priority: u32, bundled: bool, source: &str) -> Self {
        Self {
            context,
            max: max.max(context),
            priority,
            bundled,
            effective_percent: 95,
            source: source.to_owned(),
            data: Default::default(),
        }
    }

    fn to_value(&self) -> Value {
        let mut row = serde_json::Map::new();
        row.insert("context_window".into(), self.context.into());
        row.insert("max_context_window".into(), self.max.into());
        row.insert(
            "effective_context_window_percent".into(),
            self.effective_percent.into(),
        );
        row.insert("source".into(), self.source.clone().into());
        row.insert("priority".into(), self.priority.into());
        for (key, value) in &self.data {
            row.insert(key.clone(), value.clone());
        }
        Value::Object(row)
    }
}

fn positive(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_i64()
                .filter(|number| *number > 0)
                .map(|number| number as u64)
        })
        .or_else(|| value.as_str()?.trim().parse::<u64>().ok())
        .filter(|number| *number > 0)
}

fn positive_nested(value: &Value, path: &[&str]) -> Option<u64> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    positive(current)
}

fn input_modalities(value: &Value) -> Vec<Value> {
    let architecture = &value["architecture"];
    let modalities = &value["modalities"];
    let candidates = [
        value.get("input_modalities"),
        architecture.get("input_modalities"),
        modalities.get("input"),
        value.get("input"),
    ];
    for items in candidates.into_iter().flatten() {
        if let Some(items) = items.as_array().filter(|items| !items.is_empty()) {
            return items.clone();
        }
    }
    Vec::new()
}

fn vision_from_payload(value: &Value) -> Option<bool> {
    let flags: Vec<bool> = ["supports_vision", "supports_responses_image_input"]
        .iter()
        .filter_map(|key| value.get(*key).and_then(Value::as_bool))
        .collect();
    if !flags.is_empty() {
        return Some(flags.iter().all(|flag| *flag));
    }
    let inputs: HashSet<String> = input_modalities(value)
        .into_iter()
        .filter_map(|item| item.as_str().map(|text| text.trim().to_ascii_lowercase()))
        .collect();
    if inputs.contains("text") || inputs.contains("image") {
        Some(inputs.contains("image"))
    } else {
        None
    }
}

pub(crate) fn video_from_payload(value: &Value) -> bool {
    if value["generates_video"] == true
        || value["supported_endpoint_types"]
            .as_array()
            .is_some_and(|endpoints| endpoints.iter().any(|endpoint| endpoint == "video-create"))
        || value["type"]
            .as_str()
            .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("video"))
    {
        return true;
    }
    let architecture = &value["architecture"];
    let modalities = &value["modalities"];
    for outputs in [
        architecture.get("output_modalities"),
        modalities.get("output"),
        value.get("output_modalities"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_array)
    {
        for item in outputs {
            let kind = item.get("type").unwrap_or(item);
            if kind
                .as_str()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("video"))
            {
                return true;
            }
        }
    }
    architecture["modality"]
        .as_str()
        .and_then(|modality| modality.rsplit("->").next())
        .is_some_and(|tail| tail.to_ascii_lowercase().contains("video"))
}

fn image_metadata_contract(value: &Value) -> Value {
    let mut metadata = serde_json::Map::new();
    metadata.insert("type".into(), "image".into());
    let input = input_modalities(value);
    let outputs = value
        .get("output_modalities")
        .or_else(|| value["architecture"].get("output_modalities"))
        .or_else(|| value["modalities"].get("output"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (key, items) in [("input_modalities", input), ("output_modalities", outputs)] {
        let normalized: Vec<Value> = items
            .into_iter()
            .take(16)
            .filter_map(|item| {
                let text = item.as_str()?.trim();
                (!text.is_empty()).then(|| text.to_owned().into())
            })
            .collect();
        if !normalized.is_empty() {
            metadata.insert(key.into(), Value::Array(normalized));
        }
    }
    if let Some(supported) = value.get("supported_parameters").and_then(Value::as_array) {
        let mut seen = HashSet::new();
        let normalized: Vec<Value> = supported
            .iter()
            .take(128)
            .filter_map(|item| {
                let text = item.as_str()?.trim();
                (!text.is_empty() && seen.insert(text.to_owned())).then(|| text.to_owned().into())
            })
            .collect();
        if !normalized.is_empty() {
            metadata.insert("supported_parameters".into(), Value::Array(normalized));
        }
    }
    if let Some(defaults) = value.get("default_parameters").and_then(Value::as_object) {
        let safe: serde_json::Map<String, Value> = defaults
            .iter()
            .take(64)
            .filter(|(key, item)| {
                !key.trim().is_empty()
                    && (item.is_null() || item.is_string() || item.is_number() || item.is_boolean())
            })
            .map(|(key, item)| (key.trim().to_owned(), item.clone()))
            .collect();
        if !safe.is_empty() {
            metadata.insert("default_parameters".into(), Value::Object(safe));
        }
    }
    for key in [
        "id",
        "canonical_slug",
        "canonical_model_id",
        "name",
        "last_updated",
    ] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            let text = text.trim();
            if !text.is_empty() {
                metadata.insert(key.into(), text.to_owned().into());
            }
        }
    }
    if let Some(limits) = value
        .get("input_limits")
        .or_else(|| value.get("inputLimits"))
        .and_then(Value::as_object)
    {
        let safe: serde_json::Map<String, Value> = limits
            .iter()
            .take(16)
            .filter(|(key, item)| {
                !key.trim().is_empty()
                    && (item.is_string() || item.is_number() || item.is_boolean())
            })
            .map(|(key, item)| (key.trim().to_owned(), item.clone()))
            .collect();
        if !safe.is_empty() {
            metadata.insert("input_limits".into(), Value::Object(safe));
        }
    }
    Value::Object(metadata)
}

pub(crate) fn image_metadata_from_payload(value: &Value) -> Option<Value> {
    if value
        .get("image_model_metadata")
        .is_some_and(Value::is_object)
    {
        return Some(image_metadata_contract(&value["image_model_metadata"]));
    }
    let architecture = &value["architecture"];
    let modalities = &value["modalities"];
    let outputs = value
        .get("output_modalities")
        .or_else(|| architecture.get("output_modalities"))
        .or_else(|| modalities.get("output"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let is_image = value["type"]
        .as_str()
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("image"))
        || value["supported_endpoint_types"]
            .as_array()
            .is_some_and(|endpoints| {
                endpoints
                    .iter()
                    .any(|endpoint| endpoint == "image-generation")
            })
        || outputs.iter().any(|item| {
            item.get("type")
                .unwrap_or(item)
                .as_str()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("image"))
        })
        || architecture["modality"]
            .as_str()
            .and_then(|modality| modality.rsplit("->").next())
            .is_some_and(|tail| tail.to_ascii_lowercase().contains("image"));
    is_image.then(|| image_metadata_contract(value))
}

/// Only output modalities and explicit generation declarations identify task
/// models. Input vision/audio support alone leaves a chat model eligible.
pub(crate) fn declared_generation_kind(value: &Value) -> (bool, bool, bool) {
    let kind = value["type"].as_str().unwrap_or_default().trim();
    let image = image_metadata_from_payload(value).is_some();
    let video = video_from_payload(value);
    let mut audio = kind.eq_ignore_ascii_case("audio");
    for outputs in [
        value.get("output_modalities"),
        value["architecture"].get("output_modalities"),
        value["modalities"].get("output"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_array)
    {
        let declares = |modality: &str| {
            outputs.iter().any(|item| {
                item.get("type")
                    .unwrap_or(item)
                    .as_str()
                    .is_some_and(|kind| kind.trim().eq_ignore_ascii_case(modality))
            })
        };
        if !declares("text") {
            audio |= declares("audio");
        }
    }
    (image || video, video, audio)
}

fn pi_reasoning_level(value: &str) -> Option<&'static str> {
    let normalized = value.trim().to_ascii_lowercase();
    let normalized = if normalized == "none" {
        "off".to_owned()
    } else {
        normalized
    };
    PI_REASONING_LEVELS
        .iter()
        .find(|level| **level == normalized)
        .copied()
}

fn codex_reasoning_level(value: &str) -> Option<&'static str> {
    if value.trim().eq_ignore_ascii_case("ultra") {
        return Some("ultra");
    }
    pi_reasoning_level(value).map(|level| if level == "off" { "none" } else { level })
}

fn reasoning_fields_from_payload(value: &Value) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    if let Some(reasoning) = value.get("reasoning").and_then(Value::as_bool) {
        fields.insert("reasoning".into(), reasoning.into());
    }
    if let Some(map) = value
        .get("thinking_level_map")
        .or_else(|| value.get("thinkingLevelMap"))
        .and_then(Value::as_object)
    {
        let mut normalized = serde_json::Map::new();
        for (raw_level, raw_mapped) in map {
            let Some(level) = pi_reasoning_level(raw_level) else {
                continue;
            };
            let mapped = match raw_mapped {
                Value::Null => Some(Value::Null),
                Value::String(text) => {
                    let text = text.trim();
                    (!text.is_empty()).then(|| text.to_owned().into())
                }
                _ => None,
            };
            if let Some(mapped) = mapped {
                normalized.insert(level.to_owned(), mapped);
            }
        }
        fields.insert("thinking_level_map".into(), Value::Object(normalized));
    }
    if let Some(supported) = value
        .get("supported_reasoning_levels")
        .or_else(|| value.get("supportedReasoningLevels"))
        .and_then(Value::as_array)
    {
        let mut found = HashSet::new();
        for item in supported {
            let raw = item
                .get("effort")
                .and_then(Value::as_str)
                .or_else(|| item.as_str());
            if let Some(level) = raw.and_then(codex_reasoning_level) {
                found.insert(level);
            }
        }
        let levels: Vec<Value> = REASONING_LEVELS
            .iter()
            .filter(|level| found.contains(**level))
            .map(|level| (*level).to_owned().into())
            .collect();
        fields.insert("supported_reasoning_levels".into(), Value::Array(levels));
    }
    if let Some(raw) = value
        .get("default_reasoning_level")
        .or_else(|| value.get("defaultReasoningLevel"))
        .and_then(Value::as_str)
        .and_then(codex_reasoning_level)
    {
        fields.insert("default_reasoning_level".into(), raw.into());
    }
    fields
}

fn camel_case_boundaries(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 4);
    let mut previous = false;
    for character in value.chars() {
        if character.is_ascii_uppercase() && previous {
            output.push('-');
        }
        output.push(character);
        previous = character.is_ascii_lowercase() || character.is_ascii_digit();
    }
    output
}

#[derive(Clone, Copy)]
enum FamilyBoundary {
    /// ``[-_.:]|$``
    Punctuation,
    /// ``[-_.:]|\d|$``
    Compact,
    /// ``[-_.:(]|\d|$``
    Extended,
}

fn left_family_boundary(name: &[u8], start: usize) -> bool {
    start == 0 || !name[start - 1].is_ascii_alphanumeric()
}

fn family_boundary(next: Option<u8>, boundary: FamilyBoundary) -> bool {
    next.is_none_or(|byte| {
        (byte.is_ascii_digit() && !matches!(boundary, FamilyBoundary::Punctuation))
            || matches!(byte, b'-' | b'_' | b'.' | b':')
            || matches!(boundary, FamilyBoundary::Extended) && byte == b'('
    })
}

fn bounded_family(name: &str, family: &str, boundary: FamilyBoundary) -> bool {
    let name = name.as_bytes();
    let family = family.as_bytes();
    if family.len() > name.len() {
        return false;
    }
    (0..=name.len() - family.len()).any(|start| {
        left_family_boundary(name, start)
            && &name[start..start + family.len()] == family
            && family_boundary(name.get(start + family.len()).copied(), boundary)
    })
}

// The bundled video regexes have three families with structure beyond a
// fixed name boundary. Keep their exact ASCII matching rules here without
// pulling a regex dependency into the context registry.
fn vidu_q_family(name: &str) -> bool {
    const PREFIX: &[u8] = b"vidu-q";
    let name = name.as_bytes();
    for start in 0..name.len() {
        if !left_family_boundary(name, start) || !name[start..].starts_with(PREFIX) {
            continue;
        }
        let mut index = start + PREFIX.len();
        let digits = index;
        while name.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index > digits
            && name
                .get(index)
                .is_none_or(|byte| matches!(byte, b'-' | b'_' | b'.' | b':'))
        {
            return true;
        }
    }
    false
}

fn kk_muse_family(name: &str) -> bool {
    const PREFIX: &[u8] = b"kk-muse-";
    let name = name.as_bytes();
    for start in 0..name.len() {
        if !left_family_boundary(name, start) || !name[start..].starts_with(PREFIX) {
            continue;
        }
        let mut index = start + PREFIX.len();
        let digits = index;
        while name.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == digits || name.get(index) != Some(&b's') {
            continue;
        }
        index += 1;
        if name
            .get(index)
            .is_none_or(|byte| matches!(byte, b'-' | b'_' | b'.' | b':'))
        {
            return true;
        }
    }
    false
}

fn wan_video_family(name: &str) -> bool {
    const PREFIX: &[u8] = b"wan";
    const SUFFIX: &[u8] = b"-video";
    let name = name.as_bytes();
    for start in 0..name.len() {
        if !left_family_boundary(name, start) || !name[start..].starts_with(PREFIX) {
            continue;
        }
        let mut index = start + PREFIX.len();
        let separated_version = name
            .get(index)
            .is_some_and(|byte| matches!(byte, b'-' | b'_'));
        if separated_version {
            index += 1;
        }
        let integer = index;
        while name.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == integer {
            continue;
        }
        if name.get(index) == Some(&b'.') {
            index += 1;
            let fraction = index;
            while name.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
            }
            if index == fraction {
                continue;
            }
        }
        for suffix in [SUFFIX, b"-per-second".as_slice()] {
            if name[index..].starts_with(suffix) {
                let end = index + suffix.len();
                if family_boundary(name.get(end).copied(), FamilyBoundary::Compact)
                    || separated_version && name.get(end) == Some(&b'(')
                {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Clone, Copy)]
enum GenerationModality {
    Image,
    Video,
    Audio,
}

pub(crate) fn minimax_h3_video(value: &str) -> bool {
    let name = value.trim().to_ascii_lowercase();
    ["minimax-h3", "minimax_h3", "minimaxh3"]
        .iter()
        .any(|family| bounded_family(&name, family, FamilyBoundary::Extended))
}

pub(crate) fn generation_kind_by_name(value: &str) -> (bool, bool, bool) {
    (
        name_states_generation(value, GenerationModality::Image),
        name_states_generation(value, GenerationModality::Video),
        name_states_generation(value, GenerationModality::Audio),
    )
}

fn name_states_generation(value: &str, modality: GenerationModality) -> bool {
    if matches!(modality, GenerationModality::Video) && minimax_h3_video(value) {
        return true;
    }
    let split = camel_case_boundaries(value.trim());
    let mut candidates = Registry::candidates(value);
    for candidate in Registry::candidates(&split) {
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates.iter().any(|candidate| match modality {
        GenerationModality::Image => [
            "gpt-image",
            "image2.6",
            "seedream",
            "grok-imagine-image",
            "nano-banana",
            "museimage",
            "muse-image",
            "muse_image",
            "qwen-image",
            "flux",
            "midjourney",
            "dall-e",
            "dalle",
            "imagen",
            "stable-diffusion",
            "recraft",
            "ideogram",
        ]
        .iter()
        .any(|family| bounded_family(candidate, family, FamilyBoundary::Extended)),
        GenerationModality::Video => {
            [
                ("magi", FamilyBoundary::Compact),
                ("gemini-omni", FamilyBoundary::Punctuation),
                ("muse-video", FamilyBoundary::Compact),
                ("muse-podcast", FamilyBoundary::Compact),
                ("musevideo", FamilyBoundary::Compact),
                ("omni-fast", FamilyBoundary::Punctuation),
                ("omni-v2v", FamilyBoundary::Punctuation),
                ("seedance", FamilyBoundary::Compact),
                ("kling", FamilyBoundary::Compact),
                ("grok-imagine-video", FamilyBoundary::Compact),
                ("happywan", FamilyBoundary::Punctuation),
                ("happywanprime", FamilyBoundary::Compact),
                ("sora", FamilyBoundary::Compact),
                ("veo", FamilyBoundary::Compact),
                ("hailuo", FamilyBoundary::Compact),
                ("cogvideo", FamilyBoundary::Compact),
                ("pixverse", FamilyBoundary::Extended),
                ("pixversev", FamilyBoundary::Compact),
                ("video-upscale", FamilyBoundary::Extended),
                ("videoupscale", FamilyBoundary::Extended),
            ]
            .iter()
            .any(|(family, boundary)| bounded_family(candidate, family, *boundary))
                || vidu_q_family(candidate)
                || kk_muse_family(candidate)
                || wan_video_family(candidate)
        }
        GenerationModality::Audio => [
            "seedaudio",
            "seed-audio",
            "seed_audio",
            "muse-audio",
            "muse_audio",
            "museaudio",
        ]
        .iter()
        .any(|family| bounded_family(candidate, family, FamilyBoundary::Extended)),
    })
}

fn record_from_payload(payload: &Value, source: &str, priority: u32) -> Option<Record> {
    if !payload.is_object() {
        return None;
    }
    let context = positive_nested(payload, &["context_window"])
        .or_else(|| positive_nested(payload, &["contextWindow"]))
        .or_else(|| positive_nested(payload, &["limit", "context"]));
    let maximum = positive_nested(payload, &["max_context_window"])
        .or_else(|| positive_nested(payload, &["max_input_tokens"]))
        .or_else(|| positive_nested(payload, &["limit", "input"]));
    let image_metadata = image_metadata_from_payload(payload);
    let video_generation = video_from_payload(payload);
    let context = context.or(maximum);
    let context_known = context.is_some();
    if context.is_none() && image_metadata.is_none() && !video_generation {
        return None;
    }
    if (image_metadata.is_some() || video_generation) && !context_known {
        let mut record = Record::new(0, 0, 0, false, source);
        record.data = reasoning_fields_from_payload(payload);
        if let Some(metadata) = image_metadata {
            record.data.insert("image_model_metadata".into(), metadata);
        }
        if video_generation {
            record.data.insert("generates_video".into(), true.into());
        }
        return Some(record);
    }
    let context = context.unwrap_or(UNKNOWN_CONTEXT_WINDOW);
    let maximum = maximum.unwrap_or(context).max(context);
    let percent = positive(
        payload
            .get("effective_context_window_percent")
            .unwrap_or(&Value::Null),
    )
    .filter(|percent| *percent <= 100)
    .unwrap_or(95);
    let mut record = Record::new(context, maximum, priority, false, source);
    record.effective_percent = percent;
    if let Some(auto_compact) = positive(
        payload
            .get("auto_compact_token_limit")
            .unwrap_or(&Value::Null),
    ) {
        record
            .data
            .insert("auto_compact_token_limit".into(), auto_compact.into());
    }
    if let Some(metadata) = image_metadata {
        record.data.insert("image_model_metadata".into(), metadata);
    }
    if video_generation {
        record.data.insert("generates_video".into(), true.into());
    }
    if let Some(vision) = vision_from_payload(payload) {
        record.data.insert("supports_vision".into(), vision.into());
    }
    record.data.extend(reasoning_fields_from_payload(payload));
    Some(record)
}

fn bundled_reasoning_data(name: &str) -> Option<serde_json::Map<String, Value>> {
    if name != "glm-5.3-flash" {
        return None;
    }
    let mut data = serde_json::Map::new();
    data.insert("reasoning".into(), Value::Bool(true));
    data.insert(
        "thinking_level_map".into(),
        json!({
            "off": null,
            "minimal": null,
            "low": "low",
            "medium": null,
            "high": "max",
            "xhigh": null,
            "max": "max",
        }),
    );
    Some(data)
}

fn bundled_records() -> Vec<(String, Record)> {
    let record = |context, max, priority| Record::new(context, max, priority, true, "bundled");
    [
        ("gpt-5.6", record(500_000, 500_000, 25)),
        ("gpt-5.6-sol", record(500_000, 500_000, 25)),
        ("gpt-5.6-terra", record(500_000, 500_000, 25)),
        ("gpt-5.6-luna", record(500_000, 500_000, 25)),
        ("gpt-5.5", record(500_000, 500_000, 25)),
        ("gpt-5.2", record(500_000, 500_000, 25)),
        ("gemini-3.1-pro-preview", record(1_048_576, 1_048_576, 10)),
        ("gemini-3.1-flash-lite", record(1_048_576, 1_048_576, 10)),
        (
            "gemini-3.1-flash-lite-preview",
            record(1_048_576, 1_048_576, 10),
        ),
        ("gemini-3.1-flash-image", record(65_536, 65_536, 10)),
        ("claude-fable-5", record(1_000_000, 1_000_000, 10)),
        ("claude-sonnet-5", record(1_000_000, 1_000_000, 10)),
        ("claude-opus-5", record(1_000_000, 1_000_000, 10)),
        ("glm-5.3", record(1_000_000, 1_000_000, 10)),
        ("glm-5.3-flash", record(1_000_000, 1_000_000, 45)),
        ("kimi-k3", record(262_144, 1_048_576, 25)),
        ("k3-256k", record(262_144, 262_144, 25)),
        ("gpt-image-2", record(65_536, 65_536, 10)),
    ]
    .into_iter()
    .map(|(name, mut record)| {
        if let Some(data) = bundled_reasoning_data(name) {
            record.data.extend(data);
        }
        (name.to_owned(), record)
    })
    .collect()
}

fn runtime_root(config: &Path) -> PathBuf {
    crate::runtime_paths::install_root(config)
}

fn legacy_cache_paths() -> Vec<PathBuf> {
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".codex"))
        });
    codex_home
        .into_iter()
        .flat_map(|home| LEGACY_CACHE_FILES.iter().map(move |name| home.join(name)))
        .collect()
}

fn cache_file_identity(path: &Path) -> Option<(u64, u128, u64)> {
    cache_identity(&fs::metadata(path).ok()?)
}

fn cache_identity(details: &fs::Metadata) -> Option<(u64, u128, u64)> {
    let mtime = details
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        details.ino()
    };
    #[cfg(not(unix))]
    let inode = 0;
    Some((inode, mtime, details.len()))
}

pub(crate) fn media_cache_generation(config: &Path) -> u64 {
    let cache = runtime_root(config).join(CACHE_FILE);
    // Use the same cache generation as the listing registry. A missing file
    // is a stable state until the first catalog or probe publishes results.
    match fs::metadata(cache) {
        Ok(meta) => cache_identity(&meta).map_or(0, |identity| {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut generation = DefaultHasher::new();
            identity.hash(&mut generation);
            generation.finish()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => u64::MAX,
        Err(_) => 0,
    }
}

fn cache_file_mtime_ns(path: &Path) -> Option<u128> {
    let details = fs::metadata(path).ok()?;
    Some(
        details
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    )
}

type ListingRegistryKey = (PathBuf, PathBuf, PathBuf, Option<u128>);

/// Keep the current cache generation for each runtime. In-flight readers may
/// finish using an older registry after a cache write replaces it.
static LISTING_REGISTRIES: LazyLock<Mutex<HashMap<ListingRegistryKey, Arc<Mutex<Registry>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn shared_listing_registry(config: &Path) -> Arc<Mutex<Registry>> {
    let root = runtime_root(config);
    let cache = root.join(CACHE_FILE);
    let key = (
        config.to_path_buf(),
        root.join("runtime-settings.env"),
        cache.clone(),
        cache_file_mtime_ns(&cache),
    );
    if let Some(registry) = LISTING_REGISTRIES.lock().unwrap().get(&key).cloned() {
        return registry;
    }
    // Cache parsing can be expensive. Only publish the completed registry under the map lock.
    let registry = Arc::new(Mutex::new(Registry::load(config)));
    let mut registries = LISTING_REGISTRIES.lock().unwrap();
    registries.retain(|existing, _| {
        existing.0 != key.0 || existing.1 != key.1 || existing.2 != key.2 || existing.3 == key.3
    });
    registries.entry(key).or_insert(registry).clone()
}

fn read_json_object(path: &Path) -> Option<Value> {
    let bytes = fs::read(path).ok()?;
    let payload = serde_json::from_slice::<Value>(&bytes).ok()?;
    payload.is_object().then_some(payload)
}

fn usable_cache(payload: &Value) -> bool {
    payload["records"]
        .as_object()
        .is_some_and(|records| !records.is_empty())
}

fn sorted_json(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let sorted: BTreeMap<_, _> = object.iter().collect();
            let mut output = serde_json::Map::new();
            for (key, item) in sorted {
                output.insert(key.clone(), sorted_json(item));
            }
            Value::Object(output)
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_json).collect()),
        _ => value.clone(),
    }
}

fn write_json_atomic(path: &Path, payload: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let encoded =
        serde_json::to_vec_pretty(&sorted_json(payload)).map_err(|error| error.to_string())?;
    if encoded.len() + 1 > 16 * 1024 * 1024 {
        return Err("Core state exceeds the size limit".into());
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = path.with_extension(format!("tmp-{}-{sequence}", std::process::id()));
    let result = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        use std::io::Write as _;
        file.write_all(&encoded)
            .map_err(|error| error.to_string())?;
        file.write_all(b"\n").map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        drop(file);
        fs::rename(&temporary, path).map_err(|error| error.to_string())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn merge_record(target: &mut Record, incoming: &Record) {
    let current_priority = target.priority;
    let mut merged = target.clone();
    if incoming.priority >= current_priority {
        merged.context = incoming.context;
        merged.max = incoming.max;
        merged.priority = incoming.priority;
        merged.source = incoming.source.clone();
        merged.bundled = incoming.bundled;
        merged.effective_percent = incoming.effective_percent;
        for (key, value) in &incoming.data {
            merged.data.insert(key.clone(), value.clone());
        }
    }
    for key in [
        "supports_vision",
        "reasoning",
        "thinking_level_map",
        "supported_reasoning_levels",
        "default_reasoning_level",
    ] {
        if incoming.data.contains_key(key)
            && (!target.data.contains_key(key) || incoming.priority >= current_priority)
        {
            merged.data.insert(key.into(), incoming.data[key].clone());
        }
    }
    if let Some(incoming_image) = incoming
        .data
        .get("image_model_metadata")
        .and_then(Value::as_object)
    {
        let mut merged_image = target
            .data
            .get("image_model_metadata")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (key, value) in incoming_image {
            merged_image
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        if !merged_image.is_empty() {
            merged
                .data
                .insert("image_model_metadata".into(), Value::Object(merged_image));
        }
    }
    if incoming.data.get("generates_video") == Some(&Value::Bool(true)) {
        merged.data.insert("generates_video".into(), true.into());
    }
    *target = merged;
}

fn merge_records(target: &mut Vec<(String, Record)>, incoming: Vec<(String, Record)>) {
    let mut positions: HashMap<_, _> = target
        .iter()
        .enumerate()
        .map(|(index, (key, _))| (key.clone(), index))
        .collect();
    for (raw_id, record) in incoming {
        let model_id = raw_id.trim().to_ascii_lowercase();
        if model_id.is_empty() {
            continue;
        }
        if let Some(&index) = positions.get(&model_id) {
            merge_record(&mut target[index].1, &record);
        } else {
            positions.insert(model_id.clone(), target.len());
            target.push((model_id, record));
        }
    }
}

fn source_records(payload: &Value, source: &str, priority: u32) -> Vec<(String, Record)> {
    let wrapped;
    let payload = if source == VIDEO_SOURCE && payload.is_object() {
        wrapped = json!({"models": payload.get("data").cloned().unwrap_or_else(|| json!([]))});
        &wrapped
    } else {
        payload
    };
    let Some(object) = payload.as_object() else {
        return Vec::new();
    };
    if source == PI_SOURCE {
        let mut records = Vec::new();
        for (raw_provider, models) in object {
            let provider = raw_provider.trim().to_ascii_lowercase();
            let Some(models) = models.as_object() else {
                continue;
            };
            if provider.is_empty() {
                continue;
            }
            for item in models.values() {
                let Some(model_id) = item["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                if let Some(record) = record_from_payload(item, source, priority) {
                    records.push((
                        format!("{provider}/{}", model_id.to_ascii_lowercase()),
                        record,
                    ));
                }
            }
        }
        return records;
    }
    let nested = object.values().any(|value| value["models"].is_object());
    let mut records = Vec::new();
    if nested {
        for (raw_provider, provider) in object {
            let Some(models) = provider.get("models").and_then(Value::as_object) else {
                continue;
            };
            let provider = raw_provider.trim().to_ascii_lowercase();
            if provider.is_empty() {
                continue;
            }
            for (raw_id, item) in models {
                let model_id = item["id"]
                    .as_str()
                    .or_else(|| Some(raw_id.as_str()))
                    .map(str::trim)
                    .unwrap_or("");
                if model_id.is_empty() {
                    continue;
                }
                if let Some(record) = record_from_payload(item, source, priority) {
                    records.push((
                        format!("{provider}/{}", model_id.to_ascii_lowercase()),
                        record,
                    ));
                }
            }
        }
        return records;
    }
    if let Some(items) = payload.get("models").and_then(Value::as_array) {
        for item in items {
            let model_id = item["slug"]
                .as_str()
                .or_else(|| item["id"].as_str())
                .or_else(|| item["model"].as_str())
                .map(str::trim)
                .unwrap_or("");
            if model_id.is_empty() {
                continue;
            }
            if let Some(record) = record_from_payload(item, source, priority) {
                records.push((model_id.to_ascii_lowercase(), record));
            }
        }
        return records;
    }
    for (raw_id, item) in object {
        let model_id = raw_id.trim().to_ascii_lowercase();
        if model_id.is_empty() {
            continue;
        }
        if let Some(record) = record_from_payload(item, source, priority) {
            records.push((model_id, record));
        }
    }
    records
}

struct RegistryOptions {
    runtime_config_path: Option<PathBuf>,
    runtime_settings_path: Option<PathBuf>,
    cache_path: Option<PathBuf>,
    legacy_cache_paths: Vec<PathBuf>,
    refresh_enabled: bool,
    fetcher: Option<Fetcher>,
    clock: Option<Clock>,
}

impl Default for RegistryOptions {
    fn default() -> Self {
        Self {
            runtime_config_path: None,
            runtime_settings_path: None,
            cache_path: None,
            legacy_cache_paths: Vec::new(),
            refresh_enabled: false,
            fetcher: None,
            clock: None,
        }
    }
}

struct Registry {
    records: Vec<(String, Record)>,
    by_suffix: OnceCell<HashMap<String, Vec<usize>>>,
    stated: HashMap<String, u64>,
    stated_reasoning: HashMap<String, Value>,
    stated_reasoning_by_provider: HashMap<String, HashMap<String, Value>>,
    image_generators: HashMap<String, bool>,
    video_generators: HashMap<String, bool>,
    provider_lookups: Value,
    lookup_cache: RefCell<HashMap<String, Option<Record>>>,
    runtime_config_path: Option<PathBuf>,
    runtime_config: Option<Arc<Value>>,
    runtime_config_identity: Option<(u64, u128, u64)>,
    runtime_settings_path: Option<PathBuf>,
    cache_path: Option<PathBuf>,
    legacy_cache_paths: Vec<PathBuf>,
    cache_loaded: bool,
    cache_identity: Option<(u64, u128, u64)>,
    fetched_at: Option<f64>,
    last_refresh_attempt: Option<f64>,
    refresh_enabled: bool,
    fetcher: Option<Fetcher>,
    clock: Clock,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            records: bundled_records(),
            by_suffix: OnceCell::new(),
            stated: HashMap::new(),
            stated_reasoning: HashMap::new(),
            stated_reasoning_by_provider: HashMap::new(),
            image_generators: HashMap::new(),
            video_generators: HashMap::new(),
            provider_lookups: json!({"litellm_version": null, "records": {}}),
            lookup_cache: RefCell::new(HashMap::new()),
            runtime_config_path: None,
            runtime_config: None,
            runtime_config_identity: None,
            runtime_settings_path: None,
            cache_path: None,
            legacy_cache_paths: Vec::new(),
            cache_loaded: true,
            cache_identity: None,
            fetched_at: None,
            last_refresh_attempt: None,
            refresh_enabled: false,
            fetcher: None,
            clock: Box::new(wall_clock),
        }
    }
}

impl Registry {
    fn with_options(options: RegistryOptions) -> Self {
        Self {
            records: bundled_records(),
            by_suffix: OnceCell::new(),
            stated: HashMap::new(),
            stated_reasoning: HashMap::new(),
            stated_reasoning_by_provider: HashMap::new(),
            image_generators: HashMap::new(),
            video_generators: HashMap::new(),
            provider_lookups: json!({"litellm_version": null, "records": {}}),
            lookup_cache: RefCell::new(HashMap::new()),
            runtime_config_path: options.runtime_config_path,
            runtime_config: None,
            runtime_config_identity: None,
            runtime_settings_path: options.runtime_settings_path,
            cache_path: options.cache_path,
            legacy_cache_paths: options.legacy_cache_paths,
            cache_loaded: false,
            cache_identity: None,
            fetched_at: None,
            last_refresh_attempt: None,
            refresh_enabled: options.refresh_enabled,
            fetcher: options.fetcher,
            clock: options.clock.unwrap_or_else(|| Box::new(wall_clock)),
        }
    }

    fn load(config: &Path) -> Self {
        let root = runtime_root(config);
        let mut registry = Self::with_options(RegistryOptions {
            runtime_config_path: Some(config.to_path_buf()),
            runtime_settings_path: Some(root.join("runtime-settings.env")),
            cache_path: Some(root.join(CACHE_FILE)),
            legacy_cache_paths: legacy_cache_paths(),
            refresh_enabled: true,
            ..RegistryOptions::default()
        });
        registry.sync_cache();
        registry
    }

    fn read_cache(&self) -> Option<Value> {
        let primary = self.cache_path.as_deref();
        if let Some(cache) = primary
            && let Some(payload) = read_json_object(cache)
            && usable_cache(&payload)
        {
            self.remove_legacy_caches();
            return Some(payload);
        }
        for legacy in &self.legacy_cache_paths {
            if primary.is_some_and(|cache| cache == legacy) {
                continue;
            }
            let Some(payload) = read_json_object(legacy) else {
                continue;
            };
            if usable_cache(&payload) {
                if let Some(cache) = primary
                    && write_json_atomic(cache, &payload).is_ok()
                {
                    self.remove_legacy_caches();
                    return Some(payload);
                }
                return Some(payload);
            }
        }
        None
    }

    fn remove_legacy_caches(&self) {
        let Some(cache) = self.cache_path.as_deref() else {
            return;
        };
        for legacy in &self.legacy_cache_paths {
            if legacy != cache {
                let _ = fs::remove_file(legacy);
            }
        }
    }

    fn load_cache(&mut self) {
        if self.cache_loaded {
            return;
        }
        self.lookup_cache.borrow_mut().clear();
        self.cache_loaded = true;
        self.cache_identity = self.cache_path.as_deref().and_then(cache_file_identity);
        self.records = bundled_records();
        self.by_suffix.take();
        self.stated.clear();
        self.stated_reasoning.clear();
        self.stated_reasoning_by_provider.clear();
        self.image_generators.clear();
        self.video_generators.clear();
        self.fetched_at = None;
        if self.cache_path.is_none() {
            return;
        }
        let Some(payload) = self.read_cache() else {
            return;
        };
        self.fetched_at = payload["fetched_at"]
            .as_f64()
            .filter(|value| value.is_finite());
        if let Some(lookups) = payload
            .get("provider_lookups")
            .filter(|value| value.is_object())
        {
            self.provider_lookups = lookups.clone();
        }
        if let Some(section) = payload["stated_windows"].as_object() {
            self.stated = section
                .iter()
                .filter_map(|(name, value)| {
                    let window = positive(value)?;
                    Some((name.clone(), window))
                })
                .collect();
        }
        if let Some(section) = payload["stated_reasoning"].as_object() {
            self.stated_reasoning = section.clone().into_iter().collect();
        }
        if let Some(section) = payload["stated_reasoning_by_provider"].as_object() {
            self.stated_reasoning_by_provider = section
                .iter()
                .filter_map(|(provider, readings)| {
                    let readings = readings.as_object()?;
                    let readings: HashMap<String, Value> = readings
                        .iter()
                        .filter_map(|(name, fact)| {
                            fact.is_object().then(|| (name.clone(), fact.clone()))
                        })
                        .collect();
                    (!readings.is_empty()).then(|| (provider.clone(), readings))
                })
                .collect();
        }
        if let Some(section) = payload["image_generators"].as_object() {
            self.image_generators = section
                .iter()
                .filter_map(|(name, value)| value.as_bool().map(|flag| (name.clone(), flag)))
                .collect();
        }
        if let Some(section) = payload["video_generators"].as_object() {
            self.video_generators = section
                .iter()
                .filter_map(|(name, value)| value.as_bool().map(|flag| (name.clone(), flag)))
                .collect();
        }
        let Some(cached) = payload["records"].as_object() else {
            return;
        };
        let has_pi_inputs = cached.values().any(|record| {
            record["source"].as_str() == Some(PI_SOURCE) && record["supports_vision"].is_boolean()
        });
        let mut parsed = Vec::new();
        for (raw_name, raw) in cached {
            let Some(source) = raw.get("source").and_then(Value::as_str) else {
                if !raw.is_object() {
                    continue;
                }
                let priority =
                    positive(raw.get("priority").unwrap_or(&Value::Null)).unwrap_or(1) as u32;
                if let Some(record) = record_from_payload(raw, "cache", priority) {
                    parsed.push((raw_name.clone(), record));
                }
                continue;
            };
            let priority =
                positive(raw.get("priority").unwrap_or(&Value::Null)).unwrap_or(1) as u32;
            if let Some(record) = record_from_payload(raw, source, priority) {
                parsed.push((raw_name.clone(), record));
            }
        }
        merge_records(&mut self.records, parsed);
        if self.fetched_at.is_some() && !has_pi_inputs {
            self.fetched_at = None;
        }
    }

    fn sync_cache(&mut self) {
        if self.cache_loaded {
            let identity = self.cache_path.as_deref().and_then(cache_file_identity);
            if let Some(identity) = identity
                && Some(identity) != self.cache_identity
            {
                self.lookup_cache.borrow_mut().clear();
                self.cache_loaded = false;
                self.provider_lookups = json!({"litellm_version": null, "records": {}});
                self.stated.clear();
                self.stated_reasoning.clear();
                self.stated_reasoning_by_provider.clear();
                self.image_generators.clear();
                self.video_generators.clear();
            }
        }
        self.load_cache();
    }

    fn runtime_values(&self) -> (u64, u64) {
        let mut unknown = UNKNOWN_CONTEXT_WINDOW;
        let mut refresh_hours = DEFAULT_REFRESH_HOURS;
        let Some(path) = &self.runtime_settings_path else {
            return (unknown, refresh_hours);
        };
        let Ok(text) = fs::read_to_string(path) else {
            return (unknown, refresh_hours);
        };
        for line in text.lines() {
            let line = line.trim();
            let line = line.strip_prefix("export ").unwrap_or(line);
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key.trim() == UNKNOWN_CONTEXT_SETTING
                && let Ok(value) = value.trim().parse::<i64>()
            {
                unknown = value.max(1) as u64;
            }
            if key.trim() == REFRESH_SETTING
                && let Ok(value) = value.trim().parse::<i64>()
            {
                refresh_hours = value.max(0) as u64;
            }
        }
        (unknown, refresh_hours)
    }

    fn cache_payload(&self, stored: Option<&Value>) -> Value {
        let mut payload = serde_json::Map::new();
        payload.insert(
            "fetched_at".into(),
            self.fetched_at.map_or(Value::Null, Value::from),
        );
        let mut records = serde_json::Map::new();
        let ordered: BTreeMap<_, _> = self
            .records
            .iter()
            .map(|(name, record)| (name.clone(), record.to_value()))
            .collect();
        for (name, record) in ordered {
            records.insert(name, record);
        }
        payload.insert("records".into(), Value::Object(records));
        payload.insert("provider_lookups".into(), self.provider_lookups.clone());

        let mut stated = stored
            .and_then(|value| value.get("stated_windows"))
            .and_then(Value::as_object)
            .map(|section| {
                section
                    .iter()
                    .filter_map(|(name, value)| {
                        positive(value).map(|window| (name.clone(), window))
                    })
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        for (name, window) in &self.stated {
            stated.insert(name.clone(), *window);
        }
        payload.insert(
            "stated_windows".into(),
            Value::Object(
                stated
                    .into_iter()
                    .map(|(key, value)| (key, value.into()))
                    .collect(),
            ),
        );

        let mut reasoning = stored
            .and_then(|value| value.get("stated_reasoning"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (name, value) in &self.stated_reasoning {
            reasoning.insert(name.clone(), value.clone());
        }
        payload.insert("stated_reasoning".into(), Value::Object(reasoning));

        let mut reasoning_by_provider: BTreeMap<String, BTreeMap<String, Value>> = stored
            .and_then(|value| value.get("stated_reasoning_by_provider"))
            .and_then(Value::as_object)
            .map(|section| {
                section
                    .iter()
                    .filter_map(|(provider, readings)| {
                        let readings = readings.as_object()?;
                        let readings: BTreeMap<String, Value> = readings
                            .iter()
                            .filter_map(|(name, fact)| {
                                fact.is_object().then(|| (name.clone(), fact.clone()))
                            })
                            .collect();
                        (!readings.is_empty()).then(|| (provider.clone(), readings))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (provider, readings) in &self.stated_reasoning_by_provider {
            let target = reasoning_by_provider.entry(provider.clone()).or_default();
            for (name, fact) in readings {
                target.insert(name.clone(), fact.clone());
            }
        }
        payload.insert(
            "stated_reasoning_by_provider".into(),
            Value::Object(
                reasoning_by_provider
                    .into_iter()
                    .map(|(provider, readings)| {
                        (
                            provider,
                            Value::Object(
                                readings
                                    .into_iter()
                                    .map(|(name, fact)| (name, fact))
                                    .collect(),
                            ),
                        )
                    })
                    .collect(),
            ),
        );

        let mut images = stored
            .and_then(|value| value.get("image_generators"))
            .and_then(Value::as_object)
            .map(|section| {
                section
                    .iter()
                    .filter_map(|(name, value)| value.as_bool().map(|flag| (name.clone(), flag)))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        for (name, flag) in &self.image_generators {
            images.insert(name.clone(), *flag);
        }
        payload.insert(
            "image_generators".into(),
            Value::Object(
                images
                    .into_iter()
                    .map(|(key, value)| (key, value.into()))
                    .collect(),
            ),
        );

        let mut videos = stored
            .and_then(|value| value.get("video_generators"))
            .and_then(Value::as_object)
            .map(|section| {
                section
                    .iter()
                    .filter_map(|(name, value)| value.as_bool().map(|flag| (name.clone(), flag)))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        for (name, flag) in &self.video_generators {
            videos.insert(name.clone(), *flag);
        }
        payload.insert(
            "video_generators".into(),
            Value::Object(
                videos
                    .into_iter()
                    .map(|(key, value)| (key, value.into()))
                    .collect(),
            ),
        );
        Value::Object(payload)
    }

    fn write_cache(&mut self) {
        let Some(cache) = self.cache_path.clone() else {
            return;
        };
        let _guard = CACHE_WRITE_LOCK.lock().unwrap();
        let stored = read_json_object(&cache);
        let payload = self.cache_payload(stored.as_ref());
        if write_json_atomic(&cache, &payload).is_ok() {
            self.cache_identity = cache_file_identity(&cache);
            self.remove_legacy_caches();
        }
    }

    fn begin_refresh(&mut self, force: bool, sync_cache: bool) -> Option<(f64, Option<Fetcher>)> {
        if sync_cache {
            self.sync_cache();
        } else {
            self.load_cache();
        }
        if !self.refresh_enabled {
            return None;
        }
        let (_, refresh_hours) = self.runtime_values();
        if refresh_hours == 0 {
            return None;
        }
        let refresh_seconds = refresh_hours as f64 * 3600.0;
        let now = (self.clock)();
        if !force
            && self
                .fetched_at
                .is_some_and(|fetched| now - fetched < refresh_seconds)
        {
            return None;
        }
        if !force
            && self
                .last_refresh_attempt
                .is_some_and(|attempted| now - attempted < REFRESH_THROTTLE_SECONDS)
        {
            return None;
        }
        self.last_refresh_attempt = Some(now);
        Some((now, self.fetcher.take()))
    }

    fn fetch_records(mut fetcher: Option<Fetcher>) -> (Vec<(String, Record)>, Option<Fetcher>) {
        let mut incoming_all = Vec::new();
        if let Some(fetcher) = &mut fetcher {
            for (source, priority) in MODEL_CONTEXT_SOURCES.into_iter().zip(SOURCE_PRIORITIES) {
                if let Ok(payload) = fetcher(source) {
                    merge_records(
                        &mut incoming_all,
                        source_records(&payload, source, priority),
                    );
                }
            }
        } else {
            let fetched = std::thread::scope(|scope| {
                MODEL_CONTEXT_SOURCES
                    .map(|source| scope.spawn(move || Self::fetch_json_inner(source)))
                    .map(|task| task.join().expect("model metadata fetch thread"))
            });
            for ((source, priority), result) in MODEL_CONTEXT_SOURCES
                .into_iter()
                .zip(SOURCE_PRIORITIES)
                .zip(fetched)
            {
                if let Ok(payload) = result {
                    merge_records(
                        &mut incoming_all,
                        source_records(&payload, source, priority),
                    );
                }
            }
        }
        (incoming_all, fetcher)
    }

    fn finish_refresh(
        &mut self,
        now: f64,
        incoming: Vec<(String, Record)>,
        fetcher: Option<Fetcher>,
    ) -> bool {
        self.fetcher = fetcher;
        if incoming.is_empty() {
            return false;
        }
        let mut merged = self.records.clone();
        merge_records(&mut merged, incoming);
        self.records = merged;
        self.by_suffix.take();
        self.lookup_cache.borrow_mut().clear();
        self.fetched_at = Some(now);
        self.write_cache();
        true
    }

    #[cfg(test)]
    fn refresh_if_due(&mut self, force: bool, sync_cache: bool) -> bool {
        let Some((now, fetcher)) = self.begin_refresh(force, sync_cache) else {
            return false;
        };
        let (incoming, fetcher) = Self::fetch_records(fetcher);
        self.finish_refresh(now, incoming, fetcher)
    }

    fn refresh_shared(registry: Arc<Mutex<Self>>) -> Result<bool, String> {
        let started = {
            let mut current = registry
                .lock()
                .map_err(|_| "Model context refresh is unavailable".to_owned())?;
            current.begin_refresh(false, false)
        };
        let Some((now, fetcher)) = started else {
            return Ok(false);
        };
        let (incoming, fetcher) = Self::fetch_records(fetcher);
        let mut current = registry
            .lock()
            .map_err(|_| "Model context refresh is unavailable".to_owned())?;
        Ok(current.finish_refresh(now, incoming, fetcher))
    }

    fn fetch_json_inner(url: &str) -> Result<Value, String> {
        let user_agent = if cfg!(target_os = "windows") {
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36 Edg/141.0.0.0"
        } else {
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.6 Safari/605.1.15"
        };
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.8")
            .header(reqwest::header::USER_AGENT, user_agent)
            .send()
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("upstream status {}", response.status()));
        }
        let mut bytes = Vec::new();
        response
            .take((MAX_UPSTREAM_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() > MAX_UPSTREAM_BYTES {
            return Err("upstream model metadata is too large".into());
        }
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())
    }

    // Index only whole slash-delimited suffixes. A record can match several
    // candidates, so restore document order and visit each match once.
    fn suffixes(&self, candidate: &str) -> &[usize] {
        let index = self.by_suffix.get_or_init(|| {
            let mut index = HashMap::<String, Vec<usize>>::new();
            for (position, (name, _)) in self.records.iter().enumerate() {
                let mut suffix = name.as_str();
                loop {
                    index.entry(suffix.to_owned()).or_default().push(position);
                    let Some((_, tail)) = suffix.split_once('/') else {
                        break;
                    };
                    suffix = tail;
                }
            }
            index
        });
        index.get(candidate).map(Vec::as_slice).unwrap_or_default()
    }

    fn matching<'a>(
        &'a self,
        candidates: &[String],
    ) -> impl Iterator<Item = &'a (String, Record)> + use<'a> {
        let mut indices: Vec<_> = candidates
            .iter()
            .flat_map(|id| self.suffixes(id))
            .copied()
            .collect();
        indices.sort_unstable();
        indices.dedup();
        indices.into_iter().map(|i| &self.records[i])
    }

    fn exact(&self, candidate: &str) -> Option<&Record> {
        self.suffixes(candidate)
            .iter()
            .map(|&i| &self.records[i])
            .find(|(name, _)| name == candidate)
            .map(|(_, record)| record)
    }

    fn candidates(model: &str) -> Vec<String> {
        let mut raw = model.trim().to_ascii_lowercase();
        if raw.is_empty() {
            return vec![];
        }
        if let Some((prefix, _)) = raw.split_once('@') {
            raw = prefix.to_owned();
        }
        if let Some(stripped) = raw.strip_prefix("models/") {
            raw = stripped.to_owned();
        }
        let mut candidates = vec![raw.clone()];
        if raw.contains('.') && !raw.contains('/') {
            candidates.push(raw.split_once('.').map_or("", |(_, tail)| tail).to_owned());
        }
        let parts: Vec<_> = raw.split('/').collect();
        for index in 1..parts.len() {
            candidates.push(parts[index..].join("/"));
        }
        if let Some(last) = parts.last() {
            candidates.push((*last).to_owned());
        }
        if let Some(stripped) = raw.strip_prefix("openai.") {
            candidates.push(stripped.to_owned());
        }
        let mut unique = Vec::new();
        for candidate in candidates {
            let candidate = candidate.trim();
            if !candidate.is_empty() && !unique.iter().any(|seen: &String| seen == candidate) {
                unique.push(candidate.to_owned());
            }
        }
        unique
    }

    fn lookup(&self, model: &str) -> Option<Record> {
        if let Some(cached) = self.lookup_cache.borrow().get(model) {
            return cached.clone();
        }
        let result = self.lookup_uncached(model);
        self.lookup_cache
            .borrow_mut()
            .insert(model.to_owned(), result.clone());
        result
    }

    fn lookup_uncached(&self, model: &str) -> Option<Record> {
        let candidates = Self::candidates(model);
        if candidates.is_empty() {
            return None;
        }
        let mut direct: Option<(u32, std::cmp::Reverse<usize>, &Record)> = None;
        let mut suffix_priority: Option<u32> = None;
        let mut suffix_context = 0;
        let mut suffix_max = 0;
        for (name, record) in self.matching(&candidates) {
            if let Some(index) = candidates.iter().position(|candidate| name == candidate) {
                let key = (record.priority, std::cmp::Reverse(index));
                if direct.is_none_or(|(priority, position, _)| {
                    key.0 > priority || (key.0 == priority && key.1 > position)
                }) {
                    direct = Some((record.priority, std::cmp::Reverse(index), record));
                }
            }
            match suffix_priority {
                None => {
                    suffix_priority = Some(record.priority);
                    suffix_context = record.context;
                    suffix_max = record.max;
                }
                Some(priority) if record.priority > priority => {
                    suffix_priority = Some(record.priority);
                    suffix_context = record.context;
                    suffix_max = record.max;
                }
                Some(priority) if record.priority == priority => {
                    suffix_context = suffix_context.min(record.context);
                    suffix_max = suffix_max.min(record.max);
                }
                _ => {}
            }
        }
        if let Some(top_priority) = suffix_priority {
            if let Some((priority, _, record)) = direct {
                if !record.bundled || priority >= top_priority {
                    return Some(record.clone());
                }
            }
            return Some(Record::new(
                suffix_context,
                suffix_max,
                top_priority,
                false,
                "",
            ));
        }
        direct.map(|(_, _, record)| record.clone())
    }

    fn resolve(&self, model: &str) -> Option<Record> {
        if let Some(record) = self.lookup(model) {
            return Some(record);
        }
        let candidates = Self::candidates(model);
        if candidates
            .iter()
            .any(|candidate| candidate == "gemini-3.1-pro")
        {
            if let Some(record) = self.lookup("gemini-3.1-pro-preview") {
                return Some(record);
            }
        }
        COST_MAP.record(&[model])
    }

    fn states_id_exactly(&self, model: &str) -> bool {
        Self::candidates(model)
            .iter()
            .any(|candidate| self.exact(candidate).is_some())
    }

    fn same_window(left: u64, right: u64) -> bool {
        left > 0 && right > 0 && (left.max(right) as f64 / left.min(right) as f64) < 3.0
    }

    fn contradicted(&self, model: &str, stated: u64) -> bool {
        if self.states_id_exactly(model) {
            return false;
        }
        let Some(resolved) = self.lookup(model) else {
            return false;
        };
        if resolved.context == 0 || stated == 0 {
            return false;
        }
        let larger = resolved.context.max(stated);
        let smaller = resolved.context.min(stated);
        if larger as f64 / (smaller as f64) < 3.0 {
            return false;
        }
        let candidates = Self::candidates(model);
        self.matching(&candidates).any(|(_, record)| {
            record.context != resolved.context && Self::same_window(record.context, stated)
        })
    }

    fn stated_for_route(&self, model: &str) -> Option<u64> {
        let wire = model.trim();
        let wire = wire.split_once('/').map_or(wire, |(_, rest)| rest);
        if let Some(window) = self.stated.get(wire) {
            return Some(*window);
        }
        let key = wire.to_ascii_lowercase();
        self.stated.get(&key).copied().or_else(|| {
            self.stated
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(&key))
                .map(|(_, window)| *window)
        })
    }

    fn image_generator(&self, names: &[&str]) -> bool {
        if COST_MAP.mode(names).as_deref() == Some("image_generation") {
            return true;
        }
        if names.iter().any(|name| {
            self.image_generators.iter().any(|(key, enabled)| {
                *enabled
                    && (*key == name.trim().to_ascii_lowercase()
                        || key.rsplit('/').next()
                            == Some(name.trim().to_ascii_lowercase().as_str()))
            })
        }) {
            return true;
        }
        names
            .iter()
            .any(|name| name_states_generation(name, GenerationModality::Image))
    }

    fn image_metadata_for_model_id_inner(&self, model_id: &str) -> Option<Value> {
        let candidates = Self::candidates(model_id);
        if candidates.is_empty() {
            return None;
        }
        self.matching(&candidates)
            .filter_map(|(_, record)| {
                let metadata = record.data.get("image_model_metadata")?.as_object()?;
                Some((record.priority, metadata))
            })
            .min_by_key(|(priority, _)| std::cmp::Reverse(*priority))
            .map(|(_, metadata)| Value::Object(metadata.clone()))
    }

    fn image_metadata_for_model_ids(&mut self, model_ids: &[String]) -> BTreeMap<String, Value> {
        self.sync_cache();
        let mut resolved = BTreeMap::new();
        for model_id in model_ids {
            let key = model_id.trim();
            if let Some(metadata) = self.image_metadata_for_model_id_inner(key) {
                resolved.insert(key.to_owned(), metadata);
            }
        }
        resolved
    }

    #[cfg(test)]
    fn image_metadata_for_model_id(&mut self, model_id: &str) -> Option<Value> {
        self.sync_cache();
        self.image_metadata_for_model_id_inner(model_id)
    }

    fn remembered_generator(records: &HashMap<String, bool>, names: &[&str]) -> bool {
        for name in names {
            let raw = name.trim().to_ascii_lowercase();
            if records.get(&raw) == Some(&true) {
                return true;
            }
            if let Some((_, stripped)) = raw.split_once('/')
                && records.get(stripped) == Some(&true)
            {
                return true;
            }
        }
        false
    }

    fn states_image_generation(&mut self, names: &[&str]) -> bool {
        self.sync_cache();
        self.image_generation_loaded(names)
    }

    fn image_generation_loaded(&self, names: &[&str]) -> bool {
        if names
            .iter()
            .any(|name| self.image_metadata_for_model_id_inner(name).is_some())
        {
            return true;
        }
        COST_MAP.mode(names).as_deref() == Some("image_generation")
            || names
                .iter()
                .any(|name| name_states_generation(name, GenerationModality::Image))
            || Self::remembered_generator(&self.image_generators, names)
    }

    fn states_video_generation(&mut self, names: &[&str]) -> bool {
        self.sync_cache();
        self.video_generation_loaded(names)
    }

    fn video_generation_loaded(&self, names: &[&str]) -> bool {
        if COST_MAP.mode(names).as_deref() == Some("video_generation") {
            return true;
        }
        if names
            .iter()
            .any(|name| name_states_generation(name, GenerationModality::Video))
        {
            return true;
        }
        let candidates: Vec<String> = names
            .iter()
            .flat_map(|name| Self::candidates(name))
            .collect();
        if self
            .matching(&candidates)
            .any(|(_, record)| record.data.get("generates_video") == Some(&Value::Bool(true)))
        {
            return true;
        }
        Self::remembered_generator(&self.video_generators, names)
    }

    fn states_audio_generation(&mut self, names: &[&str]) -> bool {
        self.sync_cache();
        self.audio_generation_loaded(names)
    }

    fn audio_generation_loaded(&self, names: &[&str]) -> bool {
        COST_MAP.mode(names).as_deref() == Some("audio_generation")
            || names
                .iter()
                .any(|name| name_states_generation(name, GenerationModality::Audio))
    }

    fn vision_for(&mut self, model_id: &str) -> Option<bool> {
        self.sync_cache();
        self.load_runtime_config();
        let mut values = Vec::new();
        if let Some(doc) = self.runtime_config.clone() {
            for row in doc["model_list"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| text(&row["model_name"]).trim() == model_id)
            {
                let mut vision = vision_from_payload(&row["model_info"]);
                if vision.is_none() {
                    let route = route_model_id(row);
                    if !route.is_empty() {
                        vision = self.lookup(&route).and_then(|record| {
                            record.data.get("supports_vision").and_then(Value::as_bool)
                        });
                    }
                }
                if let Some(value) = vision {
                    values.push(value);
                }
            }
        }
        if !values.is_empty() {
            return Some(values.into_iter().all(|value| value));
        }
        self.lookup(model_id)
            .and_then(|record| record.data.get("supports_vision").and_then(Value::as_bool))
    }

    fn remember_generator(&mut self, video: bool, model_ids: &[&str], generator: bool) {
        let mut recorded = BTreeMap::new();
        for model_id in model_ids {
            let raw = model_id.trim().to_ascii_lowercase();
            if raw.is_empty() {
                continue;
            }
            recorded.insert(raw.clone(), generator);
            if let Some((_, stripped)) = raw.split_once('/')
                && !stripped.is_empty()
            {
                recorded.insert(stripped.to_owned(), generator);
            }
        }
        if recorded.is_empty() {
            return;
        }
        self.sync_cache();
        let target = if video {
            &mut self.video_generators
        } else {
            &mut self.image_generators
        };
        if recorded
            .iter()
            .all(|(name, value)| target.get(name) == Some(value))
        {
            return;
        }
        target.extend(recorded);
        self.write_cache();
    }

    fn remember_image_generator(&mut self, model_ids: &[&str], generator: bool) {
        self.remember_generator(false, model_ids, generator);
    }

    fn remember_video_generator(&mut self, model_ids: &[&str], generator: bool) {
        self.remember_generator(true, model_ids, generator);
    }

    #[cfg(test)]
    fn stated_windows(&mut self) -> HashMap<String, u64> {
        self.sync_cache();
        self.stated.clone()
    }

    fn remember_stated_windows(&mut self, windows: impl IntoIterator<Item = (String, u64)>) {
        let stated: BTreeMap<String, u64> = windows
            .into_iter()
            .filter(|(name, window)| !name.trim().is_empty() && *window > 0)
            .collect();
        if stated.is_empty() {
            return;
        }
        self.sync_cache();
        if stated
            .iter()
            .all(|(name, window)| self.stated.get(name) == Some(window))
        {
            return;
        }
        self.stated.extend(stated);
        self.write_cache();
    }

    fn remember_stated_reasoning(
        &mut self,
        provider: Option<&str>,
        readings: impl IntoIterator<Item = (String, Value)>,
    ) {
        let stated: BTreeMap<String, Value> = readings
            .into_iter()
            .filter(|(name, fact)| {
                !name.trim().is_empty()
                    && fact["supported_reasoning_levels"]
                        .as_array()
                        .is_some_and(|levels| !levels.is_empty())
            })
            .collect();
        if stated.is_empty() {
            return;
        }
        self.sync_cache();
        let mut changed = false;
        for (name, fact) in &stated {
            if self.stated_reasoning.get(name) != Some(fact) {
                self.stated_reasoning.insert(name.clone(), fact.clone());
                changed = true;
            }
        }
        if let Some(provider) = provider.map(str::trim).filter(|value| !value.is_empty()) {
            let provider = provider.to_ascii_lowercase();
            let entries = self
                .stated_reasoning_by_provider
                .entry(provider)
                .or_default();
            for (name, fact) in stated {
                if entries.get(&name) != Some(&fact) {
                    entries.insert(name, fact);
                    changed = true;
                }
            }
        }
        if changed {
            self.write_cache();
        }
    }

    #[cfg(test)]
    fn stated_reasoning(&mut self) -> HashMap<String, Value> {
        self.sync_cache();
        self.stated_reasoning.clone()
    }

    fn stated_reasoning_lookup_in(
        source: &HashMap<String, Value>,
        names: &[String],
    ) -> Option<Value> {
        for raw in names {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            let wire = raw.split('@').next().unwrap_or(raw).trim();
            let mut candidates = vec![wire.to_owned()];
            if let Some((_, stripped)) = wire.split_once('/') {
                let stripped = stripped.trim();
                if !stripped.is_empty() && !candidates.iter().any(|seen| seen == stripped) {
                    candidates.push(stripped.to_owned());
                }
            }
            for candidate in candidates {
                if let Some(value) = source.get(&candidate) {
                    return Some(value.clone());
                }
                if let Some((_, value)) = source
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&candidate))
                {
                    return Some(value.clone());
                }
            }
        }
        None
    }

    fn stated_reasoning_for(&self, names: &[String]) -> Option<Value> {
        Self::stated_reasoning_lookup_in(&self.stated_reasoning, names)
    }

    /// Provider-scoped lookup.  Catalog reads belong to the integration that
    /// served them; a model id from another provider (or a route without a
    /// managed provider) must not inherit a sibling provider's ladder.  The
    /// unscoped global map remains for callers outside a route context and for
    /// showing the shared cache document, but route decisions use this map.
    fn stated_reasoning_for_providers(
        &self,
        names: &[String],
        providers: &[String],
    ) -> Option<Value> {
        for provider in providers {
            let key = provider.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            let entries = self.stated_reasoning_by_provider.get(&key).or_else(|| {
                self.stated_reasoning_by_provider
                    .iter()
                    .find(|(known, _)| known.eq_ignore_ascii_case(&key))
                    .map(|(_, entries)| entries)
            });
            if let Some(value) =
                entries.and_then(|entries| Self::stated_reasoning_lookup_in(entries, names))
            {
                return Some(value);
            }
        }
        None
    }

    fn wire_stated_reasoning_from_value(value: &Value) -> Option<ReasoningCapability> {
        let mut fields = reasoning_fields_from_payload(value);
        if fields
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        {
            return None;
        }
        fields.insert("reasoning".into(), true.into());
        reasoning_from_fields(&fields)
    }

    fn wire_stated_reasoning(&self, model_id: &str) -> Option<ReasoningCapability> {
        let value = self.stated_reasoning_for(&[model_id.to_owned()])?;
        Self::wire_stated_reasoning_from_value(&value)
    }

    fn wire_stated_reasoning_scoped(
        &self,
        model_id: &str,
        providers: &[String],
    ) -> Option<ReasoningCapability> {
        let value = self.stated_reasoning_for_providers(&[model_id.to_owned()], providers)?;
        Self::wire_stated_reasoning_from_value(&value)
    }

    /// The capability a record states, or `Some(None)` when the record exists
    /// but declares no reasoning ladder (a known context-only profile).
    #[allow(dead_code)]
    fn wire_reasoning(&self, model_id: &str) -> Option<Option<ReasoningCapability>> {
        self.wire_reasoning_with(model_id, None)
    }

    fn wire_reasoning_with(
        &self,
        model_id: &str,
        providers: Option<&[String]>,
    ) -> Option<Option<ReasoningCapability>> {
        let stated = match providers {
            Some(providers) => self.wire_stated_reasoning_scoped(model_id, providers),
            None => self.wire_stated_reasoning(model_id),
        };
        if let Some(capability) = stated {
            return Some(Some(capability));
        }
        let normalized = model_id
            .split('@')
            .next()
            .unwrap_or(model_id)
            .trim()
            .to_ascii_lowercase();
        if let Some(record) = self.exact(&normalized) {
            let fields = self.reasoning_record_fields(record, &normalized);
            let capability = reasoning_from_fields(&fields);
            if capability.is_some() || !normalized.contains('/') {
                return Some(capability);
            }
            let bare = normalized.rsplit('/').next().unwrap_or(&normalized);
            return match self.reasoning_for_unqualified(bare) {
                Some(Some(capability)) => Some(Some(capability)),
                _ => Some(None),
            };
        }
        if normalized.contains('/') {
            let bare = normalized.rsplit('/').next().unwrap_or(&normalized);
            return self.reasoning_for_unqualified(bare);
        }
        self.reasoning_for_unqualified(&normalized)
    }

    /// A provider-qualified copy that states only ``reasoning: true`` takes
    /// its ladder from the matching Codex record when one states levels.  The
    /// copy's own reasoning flag is kept; its unstated ladder is not allowed
    /// to hide tiers the Codex catalogue names.
    fn reasoning_record_fields(
        &self,
        record: &Record,
        normalized: &str,
    ) -> serde_json::Map<String, Value> {
        if record.data.get("reasoning") == Some(&Value::Bool(true))
            && normalized.contains('/')
            && !states_reasoning_levels(&record.data)
            && let Some(bare) = normalized.rsplit('/').next()
            && let Some(declared) = self.exact(bare)
            && declared.source == CODEX_SOURCE
            && states_reasoning_levels(&declared.data)
        {
            let mut merged = declared.data.clone();
            merged.insert("reasoning".into(), Value::Bool(true));
            return merged;
        }
        record.data.clone()
    }

    /// The capability stated for this exact model or alias (the record-first
    /// lookup the original uses before its wire-id fallback).
    #[allow(dead_code)]
    fn reasoning_for_model_id(&self, model_id: &str) -> Option<ReasoningCapability> {
        self.reasoning_for_model_id_scoped(model_id, None)
    }

    fn reasoning_for_model_id_scoped(
        &self,
        model_id: &str,
        providers: Option<&[String]>,
    ) -> Option<ReasoningCapability> {
        let stated = match providers {
            Some(providers) => self.wire_stated_reasoning_scoped(model_id, providers),
            None => self.wire_stated_reasoning(model_id),
        };
        if let Some(capability) = stated {
            return Some(capability);
        }
        let normalized = model_id
            .split('@')
            .next()
            .unwrap_or(model_id)
            .trim()
            .to_ascii_lowercase();
        if let Some(record) = self.exact(&normalized) {
            let fields = self.reasoning_record_fields(record, &normalized);
            return reasoning_from_fields(&fields);
        }
        if normalized.contains('/') {
            let bare = normalized.rsplit('/').next().unwrap_or(&normalized);
            return bundled_reasoning_data(bare).and_then(|fields| reasoning_from_fields(&fields));
        }
        self.reasoning_for_unqualified(&normalized).flatten()
    }

    #[allow(dead_code)]
    fn reasoning_for_wire_model_id(&self, model_id: &str) -> Option<ReasoningCapability> {
        self.wire_reasoning(model_id).flatten()
    }

    fn reasoning_for_wire_model_id_scoped(
        &self,
        model_id: &str,
        providers: Option<&[String]>,
    ) -> Option<ReasoningCapability> {
        self.wire_reasoning_with(model_id, providers).flatten()
    }

    fn reasoning_for_unqualified(&self, model_id: &str) -> Option<Option<ReasoningCapability>> {
        let candidates = Self::candidates(model_id);
        if let Some(record) = self
            .matching(&candidates)
            .find(|(name, _)| candidates.iter().any(|candidate| name == candidate))
            .map(|(_, record)| record)
        {
            return Some(reasoning_from_fields(&record.data));
        }
        let matches: Vec<&Record> = self
            .matching(&candidates)
            .map(|(_, record)| record)
            .collect();
        if matches.is_empty() {
            return None;
        }
        let top_priority = matches
            .iter()
            .map(|record| record.priority)
            .max()
            .unwrap_or(0);
        let top: Vec<&Record> = matches
            .into_iter()
            .filter(|record| record.priority == top_priority)
            .collect();
        let capabilities: Vec<ReasoningCapability> = top
            .iter()
            .filter_map(|record| reasoning_from_fields(&record.data))
            .collect();
        if let Some(consensus) = consensus_reasoning(&capabilities) {
            return Some(Some(consensus));
        }
        if let Some(capability) = capabilities.into_iter().next() {
            return Some(Some(capability));
        }
        Some(None)
    }

    fn load_runtime_config(&mut self) {
        if let Some(config) = self.runtime_config_path.clone() {
            let identity = cache_file_identity(&config);
            if self.runtime_config.is_none() || identity != self.runtime_config_identity {
                self.runtime_config_identity = identity;
                self.runtime_config = fs::read_to_string(&config)
                    .ok()
                    .and_then(|raw| serde_yaml::from_str::<Value>(&raw).ok())
                    .map(Arc::new);
            }
        }
    }

    fn record_for_config(
        &mut self,
        public_name: &str,
        relay_floor: bool,
        honor_declaration: bool,
    ) -> (u64, u64, u64) {
        self.sync_cache();
        let (unknown, _) = self.runtime_values();
        self.load_runtime_config();
        if let Some(doc) = self.runtime_config.clone() {
            let rows: Vec<&Value> = doc["model_list"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| text(&row["model_name"]).trim() == public_name)
                .collect();
            if !rows.is_empty() {
                if honor_declaration {
                    let declared: Vec<u64> = rows
                        .iter()
                        .filter_map(|row| positive(&row["model_info"]["max_input_tokens"]))
                        .collect();
                    if !declared.is_empty() {
                        let context = *declared.iter().min().unwrap_or(&unknown);
                        return (context, context, 95);
                    }
                }
                let (context, maximum) =
                    resolve_public(self, &doc, &rows, public_name, unknown, relay_floor);
                return (context, maximum, 95);
            }
        }
        if let Some(record) = self
            .lookup(public_name)
            .or_else(|| self.resolve(public_name))
        {
            return (record.context, record.max, record.effective_percent);
        }
        if self.image_generator(&[public_name]) {
            return (0, 0, 95);
        }
        (unknown, unknown, 95)
    }

    fn record_for(&mut self, public_name: &str) -> ContextRecord {
        let (context, maximum, percent) = self.record_for_config(public_name, true, true);
        ContextRecord {
            context_window: context,
            max_context_window: maximum,
            effective_context_window_percent: percent,
        }
    }

    #[cfg(test)]
    fn default_record_for(&mut self, public_name: &str) -> ContextRecord {
        let (context, maximum, percent) = self.record_for_config(public_name, true, false);
        ContextRecord {
            context_window: context,
            max_context_window: maximum,
            effective_context_window_percent: percent,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContextRecord {
    pub context_window: u64,
    pub max_context_window: u64,
    pub effective_context_window_percent: u64,
}

fn runtime_context_window(settings: &Runtime) -> u64 {
    settings
        .get(UNKNOWN_CONTEXT_SETTING)
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(UNKNOWN_CONTEXT_WINDOW)
}

fn route_model_id(row: &Value) -> String {
    let params = &row["litellm_params"];
    let model = text(&params["model"]).trim();
    if model.is_empty() {
        return String::new();
    }
    let provider = text(&params["custom_llm_provider"]).trim();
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

fn route_base<'a>(doc: &'a Value, row: &'a Value) -> &'a str {
    let params = &row["litellm_params"];
    let configured = params["api_base"].as_str().unwrap_or_default();
    if configured.is_empty() {
        let provider = text(&row["model_info"]["provider"]);
        text(&doc["providers"][provider]["api_base"])
    } else {
        configured
    }
}

fn relay_gpt(rows: &[&Value], doc: &Value) -> bool {
    !rows.is_empty()
        && rows.iter().all(|row| {
            let model = route_model_id(row);
            let upstream = model.rsplit('/').next().unwrap_or(&model);
            let lower = upstream.to_ascii_lowercase();
            let gpt = lower
                .strip_prefix("gpt-")
                .and_then(|tail| tail.chars().next())
                .is_some_and(|digit| digit.is_ascii_digit());
            let host = reqwest::Url::parse(route_base(doc, row))
                .ok()
                .and_then(|url| url.host_str().map(str::to_ascii_lowercase));
            gpt && host.is_some_and(|host| host != "api.openai.com")
        })
}

fn group_record(records: &[Record], unknown: u64) -> (u64, u64) {
    if records.is_empty() {
        return (unknown, unknown);
    }
    if records.iter().any(|record| record.context == 0) {
        return (0, 0);
    }
    (
        records
            .iter()
            .map(|record| record.context)
            .min()
            .unwrap_or(0),
        records.iter().map(|record| record.max).min().unwrap_or(0),
    )
}

fn resolve_public(
    registry: &Registry,
    doc: &Value,
    rows: &[&Value],
    public_name: &str,
    unknown: u64,
    relay_floor: bool,
) -> (u64, u64) {
    let mut resolved_routes: Vec<(String, Record)> = Vec::new();
    for row in rows {
        let id = route_model_id(row);
        if !id.is_empty()
            && let Some(record) = registry.resolve(&id)
        {
            resolved_routes.push((id, record));
        }
    }
    if resolved_routes.is_empty()
        && let Some(record) = registry.resolve(public_name)
    {
        resolved_routes.push((public_name.to_owned(), record));
    }

    let route_records: Vec<_> = resolved_routes
        .iter()
        .map(|(_, record)| record.clone())
        .collect();
    let base = group_record(&route_records, unknown);
    let mut stated = Vec::new();
    let mut resolved_floor = Vec::new();
    for row in rows {
        let id = route_model_id(row);
        if id.is_empty() {
            continue;
        }
        let match_record = resolved_routes
            .iter()
            .find(|(route, _)| *route == id)
            .map(|(_, record)| record);
        let stated_window = registry.stated_for_route(&id);
        if let Some(window) = stated_window {
            let contradicted = registry.contradicted(&id, window);
            if match_record.is_none() || contradicted {
                stated.push(window);
            }
        }
        if let Some(record) = match_record {
            let keep = stated_window.is_none_or(|window| !registry.contradicted(&id, window));
            if keep {
                resolved_floor.push(record.context);
            }
        }
    }
    if !stated.is_empty() {
        let mut window = *stated.iter().min().unwrap_or(&unknown);
        if !resolved_floor.is_empty() {
            let floor = if resolved_floor.iter().any(|value| *value == 0) {
                0
            } else {
                *resolved_floor.iter().min().unwrap_or(&window)
            };
            window = window.min(floor);
        }
        return (window, window);
    }

    if base.0 == 0 {
        return base;
    }
    if base.0 == unknown && route_records.is_empty() {
        let names: Vec<_> = rows
            .iter()
            .map(|row| route_model_id(row))
            .chain(std::iter::once(public_name.to_owned()))
            .collect();
        let references: Vec<_> = names.iter().map(String::as_str).collect();
        if registry.image_generator(&references)
            || rows.iter().any(|row| {
                row["model_info"]["mode"] == "image_generation"
                    || row["litellm_params"]["mode"] == "image_generation"
            })
        {
            return (0, 0);
        }
    }
    if relay_floor && base.0 > 0 && base.0 < GPT_DEFAULT_CONTEXT_WINDOW && relay_gpt(rows, doc) {
        return (
            GPT_DEFAULT_CONTEXT_WINDOW,
            base.1.max(GPT_DEFAULT_CONTEXT_WINDOW),
        );
    }
    base
}

pub(crate) fn projection(
    doc: &Value,
    metadata: &ListingMetadata,
    config: &Path,
    settings: &Runtime,
) -> Value {
    let registry = Registry::load(config);
    let unknown = runtime_context_window(settings);
    let committed = &metadata.committed;
    // The pane's names come from the staged draft, while route declarations
    // and upstream profiles come from the committed document the registry
    // reads. That keeps a staged rename or context edit from relabelling the
    // inspector before Apply, matching the original projection.
    let draft_rows = doc["model_list"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let rows = committed["model_list"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut by_name: HashMap<&str, Vec<&Value>> = HashMap::new();
    for row in rows {
        by_name
            .entry(text(&row["model_name"]).trim())
            .or_default()
            .push(row);
    }
    let mut output = serde_json::Map::new();
    for row in draft_rows {
        let name = text(&row["model_name"]).trim();
        if name.is_empty() || output.contains_key(name) {
            continue;
        }
        let matching = by_name.get(name).map(Vec::as_slice).unwrap_or_default();
        let (recommended, _) = resolve_public(&registry, committed, matching, name, unknown, false);
        let declared: Vec<_> = matching
            .iter()
            .filter_map(|row| positive(&row["model_info"]["max_input_tokens"]))
            .collect();
        let (context, max) = if declared.is_empty() {
            resolve_public(&registry, committed, matching, name, unknown, true)
        } else {
            let context = *declared.iter().min().unwrap_or(&unknown);
            (context, context)
        };
        output.insert(
            name.to_owned(),
            json!({
                "context_window": context,
                "max_context_window": max,
                "recommended_context_window": recommended,
            }),
        );
    }
    Value::Object(output)
}

/// Publish catalog-stated windows and reasoning ladders into the shared cache.
pub(crate) fn remember_published(
    config: &Path,
    provider: &str,
    windows: impl IntoIterator<Item = (String, u64)>,
    reasoning: impl IntoIterator<Item = (String, Value)>,
) {
    let mut registry = Registry::load(config);
    registry.remember_stated_windows(windows);
    registry.remember_stated_reasoning(Some(provider), reasoning);
}

/// Resolve existing public image metadata for the model IDs one catalog read
/// returned. This reads the cache and never starts a network refresh.
pub(crate) fn listing_image_metadata(
    config: &Path,
    model_ids: &[String],
) -> BTreeMap<String, Value> {
    if model_ids.is_empty() {
        return BTreeMap::new();
    }
    let registry = shared_listing_registry(config);
    let mut registry = registry.lock().unwrap();
    registry.image_metadata_for_model_ids(model_ids)
}

/// Persist generator evidence a completed provider catalog read returned.
pub(crate) fn remember_listing_generators(
    config: &Path,
    video_models: &[String],
    image_models: &[String],
) {
    if video_models.is_empty() && image_models.is_empty() {
        return;
    }
    let registry = shared_listing_registry(config);
    let mut registry = registry.lock().unwrap();
    if !video_models.is_empty() {
        let names: Vec<&str> = video_models.iter().map(String::as_str).collect();
        registry.remember_video_generator(&names, true);
    }
    if !image_models.is_empty() {
        let names: Vec<&str> = image_models.iter().map(String::as_str).collect();
        registry.remember_image_generator(&names, true);
    }
}

pub fn model_concurrency_default(settings: &Runtime) -> u64 {
    settings
        .get(crate::concurrency::SETTING)
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value <= 4096)
        .unwrap_or(128)
}

pub(crate) async fn scheduler(config: PathBuf) {
    if std::env::var_os("YOUNG_ROUTER_DISABLE_MODEL_CONTEXT_REFRESH").is_some() {
        return;
    }
    loop {
        let refresh_config = config.clone();
        let registry = shared_listing_registry(&refresh_config);
        let refreshed =
            tokio::task::spawn_blocking(move || Registry::refresh_shared(registry)).await;
        if !matches!(refreshed, Ok(Ok(_))) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(300)).await;
    }
}

/// Run the context refresh hook from the client-model sync pass.
///
/// The Codex domain owns one registry in the original; sharing the listing
/// registry keeps the background timer and client-model sync from refreshing
/// separate in-memory generations of the same cache.
pub(crate) async fn refresh_model_contexts_if_due(config: PathBuf) -> Result<bool, String> {
    if std::env::var_os("YOUNG_ROUTER_DISABLE_MODEL_CONTEXT_REFRESH").is_some() {
        return Ok(false);
    }
    refresh_model_contexts(config).await
}

async fn refresh_model_contexts(config: PathBuf) -> Result<bool, String> {
    let registry = shared_listing_registry(&config);
    tokio::task::spawn_blocking(move || Registry::refresh_shared(registry))
        .await
        .map_err(|_| "Model context refresh could not be completed".to_owned())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn litellm_input_windows_are_separate_from_listing_contexts() {
        assert_eq!(
            litellm_input_context_window("openai/gpt-6.3-astra"),
            Some(922_000)
        );
        assert_eq!(
            litellm_input_context_window("anthropic/claude-fable-5-2"),
            Some(1_000_000)
        );
        assert_eq!(litellm_input_context_window("unknown-model"), None);
    }

    fn registry_with(
        cache: Option<&Path>,
        settings: Option<&Path>,
        refresh_enabled: bool,
        fetcher: Option<Fetcher>,
        clock: Option<f64>,
    ) -> Registry {
        Registry::with_options(RegistryOptions {
            runtime_settings_path: settings.map(Path::to_path_buf),
            cache_path: cache.map(Path::to_path_buf),
            refresh_enabled,
            fetcher,
            clock: clock.map(|value| Box::new(move || value) as Clock),
            ..RegistryOptions::default()
        })
    }

    fn json_fetcher<F>(mut fetch: F) -> Option<Fetcher>
    where
        F: FnMut(&str) -> Result<Value, String> + Send + 'static,
    {
        Some(Box::new(move |source| fetch(source)))
    }

    #[test]
    fn lookup_honors_case_suffix_priority_and_narrowest_policy() {
        let mut registry = Registry::default();
        registry.records.push((
            "openai/deepseek-v4.1-flash".into(),
            Record::new(1_000_000, 1_000_000, 40, false, "test"),
        ));
        registry.records.push((
            "nvidia/deepseek-v4.1-flash".into(),
            Record::new(262_144, 262_144, 40, false, "test"),
        ));
        let selected = registry.lookup("DeepSeek-V4.1-Flash").unwrap();
        assert_eq!((selected.context, selected.max), (262_144, 262_144));
    }

    #[test]
    fn an_upstream_reading_replaces_only_a_contradicted_suffix_inference() {
        let mut registry = Registry::default();
        for (name, context) in [
            ("minimax/minimax-m3.1-flash", 1_000_000),
            ("openrouter/minimax-m3.1-flash", 1_048_576),
            ("nvidia/minimaxai/minimax-m3.1-flash", 262_144),
        ] {
            registry.records.push((
                name.into(),
                Record::new(context, context, 40, false, "test"),
            ));
        }
        registry
            .stated
            .insert("minimax-m3.1-flash".into(), 1_000_000);
        assert!(registry.contradicted("minimax-m3.1-flash", 1_000_000));
        registry.by_suffix.take();
        registry.records.push((
            "deepseek-v4.1-flash".into(),
            Record::new(1_000_000, 1_000_000, 25, true, "bundled"),
        ));
        assert!(!registry.contradicted("deepseek-v4.1-flash", 64_000));
    }

    #[test]
    fn public_catalogs_supply_image_metadata_and_survive_reload() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let settings = root.join("runtime-settings.env");
        fs::write(&settings, "YOUNG_ROUTER_MODEL_CONTEXT_REFRESH_HOURS=24\n").unwrap();
        let cache = root.join("contexts.json");
        let fetcher = json_fetcher(|source| {
            Ok(if source == PI_SOURCE {
                json!({
                    "openai": {
                        "gpt-image-public": {
                            "id": "gpt-image-public",
                            "type": "image",
                            "modalities": {"input": ["text"], "output": ["image"]}
                        }
                    }
                })
            } else if source == MODELS_DEV_SOURCE {
                json!({
                    "openai/gpt-image-public": {
                        "id": "openai/gpt-image-public",
                        "type": "image",
                        "modalities": {"input": ["text", "image"], "output": ["image"]},
                        "supported_parameters": ["size", "quality"],
                        "default_parameters": {"quality": "auto"}
                    }
                })
            } else {
                json!({})
            })
        });
        let mut registry = registry_with(
            Some(&cache),
            Some(&settings),
            true,
            fetcher,
            Some(1_000_000.0),
        );
        assert!(registry.refresh_if_due(true, true));
        let metadata = registry
            .image_metadata_for_model_id("openai/gpt-image-public")
            .unwrap();
        assert_eq!(metadata["type"], "image");
        assert_eq!(metadata["supported_parameters"], json!(["size", "quality"]));
        assert_eq!(metadata["default_parameters"], json!({"quality":"auto"}));

        let mut reloaded = registry_with(Some(&cache), None, false, None, Some(1_000_001.0));
        let metadata = reloaded
            .image_metadata_for_model_id("openai/gpt-image-public")
            .unwrap();
        assert_eq!(metadata["supported_parameters"], json!(["size", "quality"]));
    }

    #[test]
    fn refresh_merges_sources_by_priority_and_persists_records() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("contexts.json");
        let fetcher = json_fetcher(|source| {
            Ok(if source == PI_SOURCE {
                json!({
                    "openai": {
                        "gpt-5.6-sol": {
                            "id": "gpt-5.6-sol",
                            "contextWindow": 272_000,
                            "maxTokens": 128_000
                        }
                    },
                    "openrouter": {
                        "openai/gpt-5.6-sol": {
                            "id": "openai/gpt-5.6-sol",
                            "contextWindow": 1_050_000,
                            "maxTokens": 128_000
                        }
                    }
                })
            } else if source == CODEX_SOURCE {
                json!({
                    "models": [{
                        "slug": "gpt-5.6-sol",
                        "context_window": 300_000,
                        "max_context_window": 300_000
                    }]
                })
            } else {
                json!({
                    "vendor/new-agent": {"limit": {"context": 400_000, "input": 500_000}},
                    "openai/gpt-5.6-sol": {"limit": {"context": 1_050_000, "input": 922_000}},
                    "moonshotai/kimi-k3": {"limit": {"context": 1_048_576, "input": 1_048_576}}
                })
            })
        });
        let mut registry = registry_with(Some(&cache), None, true, fetcher, Some(1_000_000.0));
        assert!(registry.refresh_if_due(true, true));
        assert_eq!(
            registry.record_for("vendor/new-agent").context_window,
            400_000
        );
        assert_eq!(registry.record_for("gpt-5.6-sol").context_window, 300_000);
        assert_eq!(
            registry.record_for("openai/gpt-5.6-sol").context_window,
            272_000
        );
        assert_eq!(
            registry
                .record_for("openrouter/openai/gpt-5.6-sol")
                .context_window,
            1_050_000
        );
        assert_eq!(
            registry.record_for("openai/kimi-k3").context_window,
            262_144
        );
        assert!(cache.exists());

        let mut cached = registry_with(Some(&cache), None, false, None, Some(1_000_001.0));
        assert_eq!(
            cached.record_for("vendor/new-agent").context_window,
            400_000
        );
    }

    #[test]
    fn refresh_respects_expiry_force_and_sync_cache_loading() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let settings = root.join("runtime-settings.env");
        fs::write(&settings, "YOUNG_ROUTER_MODEL_CONTEXT_REFRESH_HOURS=1\n").unwrap();
        let cache = root.join("contexts.json");
        fs::write(
            &cache,
            json!({
                "fetched_at": 1_000_000.0,
                "records": {
                    "vendor/kept-model": {
                        "context_window": 400_000,
                        "max_context_window": 400_000,
                        "source": PI_SOURCE,
                        "priority": 20,
                        "supports_vision": false
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let fetcher = json_fetcher(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"vendor/fresh-model": {"limit": {"context": 100_000}}}))
        });
        let mut registry = registry_with(
            Some(&cache),
            Some(&settings),
            true,
            fetcher,
            Some(1_000_100.0),
        );
        assert!(!registry.refresh_if_due(false, false));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            registry.record_for("vendor/kept-model").context_window,
            400_000
        );

        registry.clock = Box::new(|| 1_004_000.0);
        assert!(registry.refresh_if_due(false, true));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert_eq!(
            registry.record_for("vendor/fresh-model").context_window,
            100_000
        );

        registry.clock = Box::new(|| 1_004_010.0);
        assert!(!registry.refresh_if_due(false, true));
        assert_eq!(calls.load(Ordering::SeqCst), 4);

        registry.clock = Box::new(|| 1_004_020.0);
        assert!(registry.refresh_if_due(true, true));
        assert_eq!(calls.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn refresh_attempt_is_throttled_after_failures() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let settings = root.join("runtime-settings.env");
        fs::write(&settings, "YOUNG_ROUTER_MODEL_CONTEXT_REFRESH_HOURS=1\n").unwrap();
        let cache = root.join("contexts.json");
        fs::write(
            &cache,
            json!({"fetched_at": 1_000_000.0, "records": {
                "vendor/kept": {"context_window": 400_000, "max_context_window": 400_000,
                    "source": PI_SOURCE, "priority": 20, "supports_vision": false}
            }})
            .to_string(),
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_fetch = fail.clone();
        let fetcher = json_fetcher(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            if fail_fetch.load(Ordering::SeqCst) {
                Err("offline".into())
            } else {
                Ok(json!({"vendor/retry": {"limit": {"context": 123_000}}}))
            }
        });
        let clock = Arc::new(Mutex::new(1_004_000.0));
        let observed_clock = clock.clone();
        let mut registry = registry_with(Some(&cache), Some(&settings), true, fetcher, None);
        registry.clock = Box::new(move || *observed_clock.lock().unwrap());
        assert!(!registry.refresh_if_due(false, true));
        assert_eq!(calls.load(Ordering::SeqCst), 4);

        *clock.lock().unwrap() = 1_004_299.0;
        assert!(!registry.refresh_if_due(false, true));
        assert_eq!(calls.load(Ordering::SeqCst), 4);

        *clock.lock().unwrap() = 1_004_301.0;
        fail.store(false, Ordering::SeqCst);
        assert!(registry.refresh_if_due(false, true));
        assert_eq!(calls.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn legacy_pi_cache_backfills_vision_and_survives_reload() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("contexts.json");
        fs::write(
            &cache,
            json!({
                "fetched_at": 1000.0,
                "records": {"vendor/eye": {
                    "context_window": 4096,
                    "source": PI_SOURCE,
                    "priority": 40
                }}
            })
            .to_string(),
        )
        .unwrap();
        let fetcher = json_fetcher(|source| {
            Ok(if source == PI_SOURCE {
                json!({"vendor": {"eye": {
                    "id": "eye", "contextWindow": 4096, "input": ["text", "image"]
                }}})
            } else if source == CODEX_SOURCE {
                json!({"models": [{
                    "slug": "plain", "context_window": 2048, "input_modalities": ["text"]
                }]})
            } else if source == MODELS_DEV_SOURCE {
                json!({
                    "vendor/other": {
                        "limit": {"context": 8192},
                        "modalities": {"input": ["text", "image"]}
                    }
                })
            } else {
                json!({})
            })
        });
        let mut registry = registry_with(Some(&cache), None, true, fetcher, Some(1000.0));
        assert!(registry.refresh_if_due(false, true));
        let mut reader = registry_with(Some(&cache), None, true, None, Some(1001.0));
        assert!(!reader.refresh_if_due(false, true));
        assert_eq!(reader.vision_for("vendor/eye"), Some(true));
        assert_eq!(reader.vision_for("vendor/other"), Some(true));
        assert_eq!(reader.vision_for("plain"), Some(false));
        assert_eq!(reader.vision_for("no-profile"), None);
        assert!(!reader.states_image_generation(&["vendor/eye"]));
    }

    #[test]
    fn public_video_directory_marks_unlisted_generators_after_reload() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("contexts.json");
        let fetcher = json_fetcher(|source| {
            Ok(if source == VIDEO_SOURCE {
                json!({"data": [
                    {"id": "vendor/new-cog", "output_modalities": [{"type": "video"}]},
                    {"id": "vendor/reader", "input_modalities": ["video"], "output_modalities": ["text"]}
                ]})
            } else {
                json!({})
            })
        });
        let mut registry = registry_with(Some(&cache), None, true, fetcher, Some(1000.0));
        assert!(registry.refresh_if_due(true, true));
        let mut reader = registry_with(Some(&cache), None, false, None, Some(1001.0));
        assert!(reader.states_video_generation(&["openai/new-cog"]));
        assert!(!reader.states_video_generation(&["openai/reader"]));

        let mut offline = Registry::default();
        for name in [
            "happywan",
            "openai/happywan-fixed",
            "alibaba/HappyWan-Prime",
        ] {
            assert!(offline.states_video_generation(&[name]), "{name}");
        }
        assert!(!offline.states_video_generation(&["happywander"]));
        // The original regex accepts any non-ASCII-alphanumeric left
        // boundary, so a hyphen before ``happywan`` is a match.
        assert!(offline.states_video_generation(&["chat-about-happywan"]));
    }

    #[test]
    fn image_and_video_contracts_survive_cache_round_trip() {
        let image = record_from_payload(
            &json!({
                "id": "vendor/image-cog",
                "type": "image",
                "limit": {"context": 0},
                "inputLimits": {"width": 4096, "height": 4096}
            }),
            "catalog",
            20,
        )
        .unwrap();
        let stored = image.to_value();
        assert_eq!(
            stored["image_model_metadata"]["input_limits"],
            json!({"width":4096,"height":4096})
        );
        let reloaded = record_from_payload(&stored, "cache", 1).unwrap();
        assert_eq!(
            reloaded.to_value()["image_model_metadata"]["input_limits"],
            json!({"width":4096,"height":4096})
        );

        let video = record_from_payload(
            &json!({
                "id": "vendor/video-cog",
                "type": "video",
                "modalities": {"input": ["text"], "output": ["video"]}
            }),
            "catalog",
            20,
        )
        .unwrap();
        assert_eq!((video.context, video.max), (0, 0));
        assert_eq!(video.data["generates_video"], true);
        let reloaded = record_from_payload(&video.to_value(), "cache", 1).unwrap();
        assert_eq!((reloaded.context, reloaded.max), (0, 0));
        assert_eq!(reloaded.data["generates_video"], true);
    }

    #[test]
    fn external_cache_replacement_is_adopted_and_disappearance_keeps_records() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("model-contexts.json");
        fs::write(
            &cache,
            json!({"fetched_at": 1_000_000.0, "records": {}}).to_string(),
        )
        .unwrap();
        let mut reader = registry_with(Some(&cache), None, false, None, Some(1_000_000.0));
        assert_eq!(reader.record_for("gemini-4-argon").context_window, 500_000);

        fs::write(
            &cache,
            json!({
                "fetched_at": 1_000_060.0,
                "records": {"opencode/gemini-4-argon": {
                    "context_window": 1_048_576,
                    "max_context_window": 1_048_576,
                    "effective_context_window_percent": 95,
                    "source": PI_SOURCE,
                    "priority": 40
                }}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            reader.record_for("gemini-4-argon").context_window,
            1_048_576
        );
        fs::remove_file(&cache).unwrap();
        assert_eq!(
            reader.record_for("gemini-4-argon").context_window,
            1_048_576
        );
    }

    #[test]
    fn cache_file_identity_boundaries_match_the_original_stat_contract() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("model-contexts.json");
        let payload = |window: u64| {
            json!({
                "records": {"opencode/boundary-model": {
                    "context_window": window,
                    "max_context_window": window,
                    "effective_context_window_percent": 95,
                    "source": PI_SOURCE,
                    "priority": 40
                }}
            })
            .to_string()
        };
        let first = payload(111_000);
        fs::write(&cache, &first).unwrap();
        let mut reader = registry_with(Some(&cache), None, false, None, Some(1_000_000.0));
        assert_eq!(reader.record_for("boundary-model").context_window, 111_000);

        // A same-size in-place rewrite moves the mtime; the identity tuple
        // notices and the new record is read.
        let second = payload(222_000);
        assert_eq!(first.len(), second.len());
        fs::write(&cache, &second).unwrap();
        let rewritten = std::time::SystemTime::now() + Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(&cache)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(rewritten))
            .unwrap();
        assert_eq!(reader.record_for("boundary-model").context_window, 222_000);

        // Same size, same inode, mtime put back where it was: the held
        // record stands, because the tuple the original compares did not move.
        let third = payload(333_000);
        fs::write(&cache, &third).unwrap();
        fs::File::options()
            .write(true)
            .open(&cache)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(rewritten))
            .unwrap();
        assert_eq!(reader.record_for("boundary-model").context_window, 222_000);

        // An atomic replacement arrives as a new inode even when the mtime
        // and size match the previous copy exactly.
        let temporary = directory.path().join("replacement.json");
        let config = directory.path().join("router.yaml");
        let generation = media_cache_generation(&config);
        fs::write(&temporary, &third).unwrap();
        fs::File::options()
            .write(true)
            .open(&temporary)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(rewritten))
            .unwrap();
        fs::rename(&temporary, &cache).unwrap();
        #[cfg(unix)]
        assert_ne!(generation, media_cache_generation(&config));
        assert_eq!(reader.record_for("boundary-model").context_window, 333_000);

        // The cache disappearing is not evidence the resolved record became
        // unknown: the copy in hand stays.
        fs::remove_file(&cache).unwrap();
        assert_eq!(media_cache_generation(&config), u64::MAX);
        assert_eq!(reader.record_for("boundary-model").context_window, 333_000);
    }

    #[test]
    fn refresh_preserves_existing_records_and_auxiliary_cache_sections() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("contexts.json");
        fs::write(
            &cache,
            json!({
                "fetched_at": 10.0,
                "records": {"vendor/kept-model": {
                    "context_window": 400_000,
                    "max_context_window": 400_000,
                    "effective_context_window_percent": 95,
                    "source": PI_SOURCE,
                    "priority": 20,
                    "supports_vision": false,
                    "reasoning": true,
                    "thinking_level_map": {"off": null, "high": "high"}
                }},
                "provider_lookups": {
                    "litellm_version": "test-version",
                    "records": {"openai/gpt-image-2.5": null}
                },
                "stated_windows": {"saved-model": 960_000},
                "stated_reasoning": {"saved-model": {"reasoning": true}},
                "image_generators": {"saved-image": false},
                "video_generators": {"saved-video": true}
            })
            .to_string(),
        )
        .unwrap();
        let fetcher = json_fetcher(|source| {
            Ok(if source == MODELS_DEV_SOURCE {
                json!({"vendor/fresh-model": {"limit": {"context": 100_000}}})
            } else {
                json!({})
            })
        });
        let mut registry = registry_with(Some(&cache), None, true, fetcher, Some(1_000_000.0));
        assert!(registry.refresh_if_due(true, true));
        assert_eq!(
            registry.stated_reasoning()["saved-model"]["reasoning"],
            true
        );
        assert_eq!(
            registry.record_for("vendor/kept-model").context_window,
            400_000
        );
        assert_eq!(
            registry.record_for("vendor/fresh-model").context_window,
            100_000
        );

        let stored: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
        assert_eq!(
            stored["provider_lookups"]["litellm_version"],
            "test-version"
        );
        assert_eq!(stored["stated_windows"]["saved-model"], 960_000);
        assert_eq!(stored["stated_reasoning"]["saved-model"]["reasoning"], true);
        assert_eq!(stored["image_generators"]["saved-image"], false);
        assert_eq!(stored["video_generators"]["saved-video"], true);
        assert_eq!(
            stored["records"]["vendor/kept-model"]["thinking_level_map"]["high"],
            "high"
        );
        assert_eq!(
            stored["records"]["vendor/fresh-model"]["context_window"],
            100_000
        );
    }

    #[test]
    fn remembered_evidence_writes_merges_and_survives_restart() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("contexts.json");
        let mut first = registry_with(Some(&cache), None, false, None, Some(1_000.0));
        first.remember_image_generator(&["vendor/new-generator"], true);
        first.remember_image_generator(&["vendor/new-chat"], false);
        first.remember_video_generator(&["vendor/new-video"], true);
        assert_eq!(
            first
                .default_record_for("vendor/new-generator")
                .context_window,
            0
        );
        first.remember_stated_windows(HashMap::from([("fresh-model".to_owned(), 960_000)]));
        assert_eq!(first.stated_windows()["fresh-model"], 960_000);

        let mut second = registry_with(Some(&cache), None, false, None, Some(1_001.0));
        assert_eq!(
            second
                .default_record_for("vendor/new-generator")
                .context_window,
            0
        );
        assert!(second.states_video_generation(&["vendor/new-video"]));
        assert_eq!(second.stated_windows()["fresh-model"], 960_000);
        let stored: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
        assert_eq!(stored["image_generators"]["vendor/new-generator"], true);
        assert_eq!(stored["image_generators"]["vendor/new-chat"], false);
        assert_eq!(stored["video_generators"]["vendor/new-video"], true);
    }

    #[test]
    fn configured_routes_use_stated_windows_and_declared_values_win() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let config = root.join("config.yaml");
        fs::write(
            &config,
            "model_list:\n  - model_name: mixed-group\n    litellm_params:\n      model: openai/vendor-a/small-model-zz\n  - model_name: mixed-group\n    litellm_params:\n      model: openai/vendor-b/fresh-model-zz\n",
        )
        .unwrap();
        let cache = root.join("contexts.json");
        fs::write(
            &cache,
            json!({
                "fetched_at": 1_000_000.0,
                "records": {
                    "openai/vendor-a/small-model-zz": {
                        "context_window": 128_000,
                        "max_context_window": 128_000,
                        "source": PI_SOURCE,
                        "priority": 40,
                        "supports_vision": false
                    }
                },
                "stated_windows": {"vendor-b/fresh-model-zz": 1_000_000}
            })
            .to_string(),
        )
        .unwrap();
        let mut registry = Registry::with_options(RegistryOptions {
            runtime_config_path: Some(config),
            runtime_settings_path: Some(root.join("runtime-settings.env")),
            cache_path: Some(cache),
            refresh_enabled: false,
            ..RegistryOptions::default()
        });
        assert_eq!(
            registry.default_record_for("mixed-group").context_window,
            128_000
        );
    }

    #[test]
    fn stated_windows_prefer_the_exact_case_of_the_route_id() {
        let mut registry = Registry::default();
        registry.remember_stated_windows([
            ("DeepSeek-V4.1-Flash".to_owned(), 128_000),
            ("deepseek-v4.1-flash".to_owned(), 1_000_000),
        ]);
        assert_eq!(
            registry.stated_for_route("openai/DeepSeek-V4.1-Flash"),
            Some(128_000)
        );
        assert_eq!(
            registry.stated_for_route("openai/deepseek-v4.1-flash"),
            Some(1_000_000)
        );
    }

    #[test]
    fn listing_metadata_names_image_generation_models_in_document_order() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.yaml");
        fs::write(
            &config,
            "model_list:\n  - model_name: vision-chat\n    litellm_params:\n      model: openai/gpt-4o\n  - model_name: gpt-image-1\n    litellm_params:\n      model: openai/gpt-image-1\n  - model_name: gemini-nano-banana-3\n    litellm_params:\n      model: gemini/gemini-nano-banana-3\n  - model_name: gpt-image-1\n    litellm_params:\n      model: openai/gpt-image-1\n",
        )
        .unwrap();
        let mut metadata = ListingMetadata::new(&json!({}), Some(&config));
        assert_eq!(
            metadata.public_names(),
            vec!["vision-chat", "gpt-image-1", "gemini-nano-banana-3"]
        );
        assert_eq!(
            metadata.image_generation_models(),
            vec!["gpt-image-1", "gemini-nano-banana-3"]
        );
    }

    #[test]
    fn one_media_lookup_matches_the_separate_route_and_upstream_queries() {
        let document = json!({"model_list":[
            {"model_name":"public-image-route","litellm_params":{"model":"vendor/catalog-image"}},
            {"model_name":"public-video-route","litellm_params":{"model":"vendor/catalog-video"}}
        ]});
        let mut registry = Registry::default();
        registry.remember_image_generator(&["vendor/catalog-image"], true);
        registry.remember_video_generator(&["vendor/catalog-video"], true);
        let registry = Arc::new(Mutex::new(registry));
        let mut separate = ListingMetadata {
            registry: Some(Arc::clone(&registry)),
            committed: document.clone(),
            route_models: HashMap::from([
                (
                    "public-image-route".into(),
                    vec!["vendor/catalog-image".into()],
                ),
                (
                    "public-video-route".into(),
                    vec!["vendor/catalog-video".into()],
                ),
            ]),
        };
        let batched = ListingMetadata {
            registry: Some(registry),
            committed: document,
            route_models: HashMap::from([
                (
                    "public-image-route".into(),
                    vec!["vendor/catalog-image".into()],
                ),
                (
                    "public-video-route".into(),
                    vec!["vendor/catalog-video".into()],
                ),
            ]),
        };
        for (public, upstream) in [
            ("public-image-route", "vendor/catalog-image"),
            ("public-video-route", "vendor/catalog-video"),
            ("plain-chat", "openai/gpt-audio"),
        ] {
            let expected = (
                separate.image_generation(public) || separate.image_generation(upstream),
                separate.video_generation(public) || separate.video_generation(upstream),
                separate.audio_generation(public) || separate.audio_generation(upstream),
            );
            assert_eq!(batched.media_generation(public, upstream), expected);
        }
    }

    #[test]
    fn refresh_network_work_does_not_hold_the_shared_registry() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fetcher = json_fetcher(move |_| {
            if first.swap(false, std::sync::atomic::Ordering::AcqRel) {
                started_tx.send(()).unwrap();
            }
            release_rx.recv().unwrap();
            Ok(json!({}))
        });
        let registry = Arc::new(Mutex::new(Registry::with_options(RegistryOptions {
            refresh_enabled: true,
            fetcher,
            ..RegistryOptions::default()
        })));
        let refresh_registry = Arc::clone(&registry);
        let refresh = std::thread::spawn(move || Registry::refresh_shared(refresh_registry));
        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("the metadata request should start");

        let read_result = registry
            .try_lock()
            .map(|current| current.records.len())
            .map_err(|_| "download held the shared registry lock");
        for _ in MODEL_CONTEXT_SOURCES {
            release_tx.send(()).unwrap();
        }
        assert_eq!(read_result.unwrap(), bundled_records().len());
        assert!(!refresh.join().unwrap().unwrap());
    }

    #[test]
    fn bundled_generation_families_respect_ascii_boundaries() {
        for (name, family, boundary) in [
            (
                "mf-seedaudio-1.5-video",
                "seedaudio",
                FamilyBoundary::Extended,
            ),
            (
                "mf-seed-audio-1.5-video",
                "seed-audio",
                FamilyBoundary::Extended,
            ),
            (
                "mf-seed_audio-1.5-video",
                "seed_audio",
                FamilyBoundary::Extended,
            ),
            ("minimax-h3(768p)", "minimax-h3", FamilyBoundary::Extended),
            ("seedance2.6flash-c", "seedance", FamilyBoundary::Compact),
        ] {
            assert!(
                bounded_family(name, family, boundary),
                "{name} should match {family}"
            );
        }
        for (name, family, boundary) in [
            ("notseedaudio-1.5", "seedaudio", FamilyBoundary::Extended),
            ("seedaudiobench-1", "seedaudio", FamilyBoundary::Extended),
            ("notminimax-h3", "minimax-h3", FamilyBoundary::Extended),
            ("notseedance", "seedance", FamilyBoundary::Compact),
            ("magi(", "magi", FamilyBoundary::Compact),
            ("omni-fast(", "omni-fast", FamilyBoundary::Punctuation),
            ("gemini-omni2", "gemini-omni", FamilyBoundary::Punctuation),
            ("omni-fast2", "omni-fast", FamilyBoundary::Punctuation),
            ("happywan2", "happywan", FamilyBoundary::Punctuation),
        ] {
            assert!(
                !bounded_family(name, family, boundary),
                "{name} must not match {family}"
            );
        }

        for name in ["vidu-q4", "vidu-q42-", "vidu-q7_", "vidu-q9.", "vidu-q12:"] {
            assert!(vidu_q_family(name), "{name} should match vidu-q<digits>");
        }
        for name in ["vidu-q", "vidu-q-", "vidu-qx", "vidu-q4x", "xvidu-q4"] {
            assert!(!vidu_q_family(name), "{name} must not match vidu-q<digits>");
        }

        for name in ["kk-muse-10s", "kk-muse-30s-", "kk-muse-60s_"] {
            assert!(
                kk_muse_family(name),
                "{name} should match kk-muse-<digits>s"
            );
        }
        for name in ["kk-muse-s", "kk-muse-10", "kk-muse-10sec", "xkk-muse-10s"] {
            assert!(
                !kk_muse_family(name),
                "{name} must not match kk-muse-<digits>s"
            );
        }

        for name in [
            "wan2-video",
            "wan2.1-video",
            "wan2.6-video-fast",
            "wan12.34-video2",
            "wan-3.0-video(1080p)",
        ] {
            assert!(wan_video_family(name), "{name} should match Wan video");
        }
        for name in [
            "wan-video",
            "wan2.1.3-video",
            "wan2.1-videofoo",
            "wan2.1-video(720p)",
            "wan-3.0-videofoo",
            "wan-video",
            "xwan2-video",
        ] {
            assert!(!wan_video_family(name), "{name} must not match Wan video");
        }

        for name in [
            "magi-2",
            "gemini-omni-1.2-flash",
            "muse-video-2",
            "muse-podcast",
            "musevideo2",
            "minimax-h3(768p)",
            "QD-B-MiniMaxH3",
            "minimax_h3_v2",
            "omni-fast",
            "omni-v2v_1",
            "seedance2.6flash",
            "kling-4.5",
            "grok-imagine-video-2",
            "wan2.6-video",
            "Wan2.6-video-fast",
            "happywan",
            "sora-2",
            "veo3.1",
            "hailuo02",
            "cogvideo-x",
        ] {
            assert!(
                name_states_generation(name, GenerationModality::Video),
                "{name} should be a bundled video family"
            );
        }

        assert!(name_states_generation(
            "MF-SeedAudio-1.5-Video",
            GenerationModality::Audio
        ));
        assert!(name_states_generation(
            "seed_audio-2",
            GenerationModality::Audio
        ));
        assert!(name_states_generation(
            "MF-MuseImage2",
            GenerationModality::Image
        ));
        assert!(!name_states_generation(
            "MF-MuseImage2",
            GenerationModality::Video
        ));
        assert!(name_states_generation(
            "MF-MuseVideo2",
            GenerationModality::Video
        ));
        assert!(name_states_generation(
            "ME-MiniMax-H3-2K",
            GenerationModality::Video
        ));
        for name in ["MiniMax-M3", "notminimaxh3", "MiniMaxH3Bench"] {
            assert!(
                !name_states_generation(name, GenerationModality::Video),
                "{name}"
            );
        }
        assert!(!name_states_generation(
            "notseedaudio-1.5",
            GenerationModality::Audio
        ));
        assert!(!name_states_generation(
            "seedaudiobench-1",
            GenerationModality::Audio
        ));
        assert!(name_states_generation(
            "muse_audio-2",
            GenerationModality::Audio
        ));
        assert!(name_states_generation(
            "seedream-5-5",
            GenerationModality::Image
        ));
    }

    #[test]
    fn unlisted_media_names_cover_qwen_flux_midjourney_and_pixverse() {
        for name in [
            "qwen-image",
            "openai/qwen-image",
            "flux-3",
            "flux-3-klein",
            "midjourney-v8.2",
            "image2.6-pro",
            "openai/image2.6-pro",
        ] {
            assert_eq!(
                generation_kind_by_name(name),
                (true, false, false),
                "{name}"
            );
        }
        for name in [
            "pixverse-v7(720p)(4-60s)",
            "openai/responses/pixverse-v7(1080p)",
            "wan-3.0-video(1080p)(3-15s)",
            "C10-videoUpscale-2K",
            "openai/C10-videoUpscale-2K",
            "MF-B-HappyWanPrime",
            "QH-D-HappyWanPrime",
            "QH-E-HappyWanPrime",
            "QH-F-HappyWanPrime",
            "QK-C-HappyWanPrime",
            "QJ-PixVerseV7",
            "openai/QJ-PixVerseV7",
            "wan-3.0-per-second",
        ] {
            assert_eq!(
                generation_kind_by_name(name),
                (false, true, false),
                "{name}"
            );
        }
        assert_eq!(generation_kind_by_name("qwen4-max"), (false, false, false));
        assert_eq!(
            generation_kind_by_name("mini-fluxion-chat"),
            (false, false, false)
        );
        for name in [
            "notHappyWanPrime",
            "HappyWanPrimer",
            "PixVerseVision",
            "wan-3.0-per-secondly",
        ] {
            assert_eq!(
                generation_kind_by_name(name),
                (false, false, false),
                "{name}"
            );
        }
    }

    #[test]
    fn generation_metadata_uses_outputs_and_ignores_free_text() {
        for (metadata, expected) in [
            (json!({"type":"image"}), (true, false, false)),
            (
                json!({"supported_endpoint_types":["openai", "image-generation"]}),
                (true, false, false),
            ),
            (json!({"output_modalities":["image"]}), (true, false, false)),
            (
                json!({"output_modalities":[{"type":"IMAGE"}]}),
                (true, false, false),
            ),
            (
                json!({"architecture":{"output_modalities":["video"]}}),
                (true, true, false),
            ),
            (
                json!({"supported_endpoint_types":["openai", "video-create", "task-query", "content"]}),
                (true, true, false),
            ),
            (
                json!({"supported_endpoint_types":["openai"]}),
                (false, false, false),
            ),
            (
                json!({"modalities":{"output":["audio"]}}),
                (false, false, true),
            ),
            (
                json!({"description":"支持: 视频 | 分辨率: 720p"}),
                (false, false, false),
            ),
            (
                json!({"description":"支持：图片 | 分辨率: 2K"}),
                (false, false, false),
            ),
            (
                json!({"description":"支持: 音频 | 模式: voice_video"}),
                (false, false, false),
            ),
            (
                json!({"input_modalities":["text", "image", "audio", "video"],"output_modalities":["text"]}),
                (false, false, false),
            ),
            (
                json!({"input_modalities":["text", "audio"],"output_modalities":["text", "audio"]}),
                (false, false, false),
            ),
            (
                json!({"supports_vision":true,"supports_audio":true}),
                (false, false, false),
            ),
            (
                json!({"description":"支持: 视频理解 | 图像输入"}),
                (false, false, false),
            ),
            (
                json!({"remark":"支持: 视频", "x-young-router-note":"支持: 图片", "description":"支持: 音频"}),
                (false, false, false),
            ),
        ] {
            assert_eq!(declared_generation_kind(&metadata), expected, "{metadata}");
        }
    }

    #[test]
    fn glm_flash_bundled_policy_resolves_for_prefixed_deployments() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.yaml");
        fs::write(
            &config,
            "model_list:\n  - model_name: glm-5.3-flash\n    litellm_params:\n      model: openai/glm-5.3-flash\n      custom_llm_provider: sisct2\n    model_info:\n      provider: sisct2\n",
        )
        .unwrap();
        let metadata = ListingMetadata::new(&json!({}), Some(&config));
        assert_eq!(
            metadata.catalog_reasoning("glm-5.3-flash"),
            Some((
                vec!["low".to_owned(), "high".to_owned(), "max".to_owned()],
                Some("low".to_owned()),
            ))
        );
        let capability = metadata
            .reasoning_for_route(
                "glm-5.3-flash",
                "openai/glm-5.3-flash",
                None,
                &["sisct2".to_owned()],
            )
            .expect("bundled relay policy");
        assert_eq!(capability.levels, vec!["low", "high", "max"]);
        let mapping = capability.thinking_level_map.unwrap();
        assert_eq!(mapping.get("high"), Some(&Some("max".to_owned())));
        assert_eq!(mapping.get("low"), Some(&Some("low".to_owned())));
        assert_eq!(mapping.get("none"), Some(&None));
    }

    #[tokio::test]
    async fn client_model_sync_hook_reports_a_poisoned_registry() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.yaml");
        fs::write(&config, "model_list: []\n").unwrap();
        let registry = shared_listing_registry(&config);
        let poisoned = registry.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison the registry lock");
        })
        .join();

        assert_eq!(
            refresh_model_contexts(config).await,
            Err("Model context refresh is unavailable".into())
        );
    }

    #[test]
    fn listing_registry_releases_previous_cache_generations() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.yaml");
        let cache = runtime_root(&config).join(CACHE_FILE);
        fs::write(&config, "model_list: []\n").unwrap();
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        fs::write(&cache, "{\"records\":{}}").unwrap();
        let first_mtime = fs::metadata(&cache).unwrap().modified().unwrap();
        let mut previous = shared_listing_registry(&config);
        for generation in 1..=16 {
            fs::File::options()
                .write(true)
                .open(&cache)
                .unwrap()
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(first_mtime + Duration::from_secs(generation)),
                )
                .unwrap();
            let current = shared_listing_registry(&config);
            assert!(!Arc::ptr_eq(&previous, &current));
            assert_eq!(Arc::strong_count(&previous), 1);
            let old = Arc::downgrade(&previous);
            previous = current;
            assert!(old.upgrade().is_none());
        }
        assert!(Arc::ptr_eq(&previous, &shared_listing_registry(&config)));
        assert_eq!(
            LISTING_REGISTRIES
                .lock()
                .unwrap()
                .keys()
                .filter(|key| key.0 == config)
                .count(),
            1
        );
    }

    #[test]
    fn a_reasoning_flag_copy_takes_the_declared_codex_ladder() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let config = root.join("config.yaml");
        fs::write(&config, "model_list: []\n").unwrap();
        fs::write(
            root.join(CACHE_FILE),
            json!({
                "records": {
                    "openai/gpt-6.3-astra": {
                        "context_window": 1_050_000,
                        "max_context_window": 1_050_000,
                        "source": MODELS_DEV_SOURCE,
                        "priority": 20,
                        "reasoning": true
                    },
                    "gpt-6.3-astra": {
                        "context_window": 500_000,
                        "max_context_window": 500_000,
                        "source": CODEX_SOURCE,
                        "priority": 30,
                        "supported_reasoning_levels": ["low", "medium", "high", "xhigh", "max", "ultra"],
                        "default_reasoning_level": "low"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let registry = Registry::load(&config);
        let capability = registry
            .reasoning_for_model_id("openai/gpt-6.3-astra")
            .expect("declared ladder");
        assert_eq!(
            capability.levels,
            vec!["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        assert_eq!(capability.default.as_deref(), Some("low"));
        assert_eq!(capability.reasoning, Some(true));
    }

    #[test]
    fn a_vendor_copy_keeps_its_own_default_ladder_over_the_relay_policy() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let config = root.join("config.yaml");
        fs::write(&config, "model_list: []\n").unwrap();
        fs::write(
            root.join(CACHE_FILE),
            json!({
                "records": {
                    "nvidia/z-ai/glm-5.3-flash": {
                        "context_window": 1_000_000,
                        "max_context_window": 1_000_000,
                        "source": PI_SOURCE,
                        "priority": 40,
                        "reasoning": true
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let registry = Registry::load(&config);
        let capability = registry
            .reasoning_for_model_id("nvidia/z-ai/glm-5.3-flash")
            .expect("vendor copy");
        assert_eq!(
            capability.levels,
            vec!["none", "minimal", "low", "medium", "high"]
        );
        assert!(capability.thinking_level_map.is_none());
    }
}
