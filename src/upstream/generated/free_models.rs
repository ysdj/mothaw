const ALWAYS_FREE: &[&str] = &["big-pickle", "union-alpha", "space-bunny-free"];
const MESSAGES_MODELS: &[&str] = &["union-alpha"];
const RESPONSES_MODELS: &[&str] = &["muse-spark-1.2-contributor-free", "muse-spark-1.3-contributor-free"];
static FREE: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?:^|[-_])free(?:$|[-_.])").unwrap());
static VL: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)(?:^|[-_])vl(?:$|[-_.])").unwrap());
static MUSE: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)^muse[-_]?spark(?:$|[-_:.\\s])").unwrap());
static IMAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)^image(?:/[a-z0-9][a-z0-9._+-]*)?$").unwrap());
static SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new("\\([^()]+\\)\\s*$").unwrap());
pub(super) fn wire(id:&str,kilo:bool)->Wire {
    if kilo { return Wire::Chat; }
    if RESPONSES_MODELS.contains(&id) || MUSE.is_match(id.rsplit('/').next().unwrap_or(id)) { return Wire::Responses; }
    if MESSAGES_MODELS.contains(&id) { return Wire::Messages; }
    Wire::Chat
}
fn exact_capabilities(id: &str) -> Option<(u64, u64, bool, &'static [&'static str])> {
    Some(match id {
        "deepseek-v4.1-flash-free" => (200000, 32000, true, &["disabled", "low", "high", "max"]),
        "glm-5.3-flash-free" => (200000, 32000, true, &["low", "high", "max"]),
        "nemotron-3.5-super-vl-free" => (1048576, 131072, true, &["disabled", "minimal", "low", "medium", "high", "xhigh"]),
        "beam-free" => (1048576, 131072, false, &["low", "medium", "high", "xhigh", "max"]),
        "flint-40b-free" => (262144, 65536, false, &["low", "medium", "high", "xhigh", "max"]),
        "pulse-alpha-free" => (1048576, 131072, true, &["low", "high", "max"]),
        "crouton-alpha-free" => (1048576, 262144, true, &["minimal", "low", "medium", "high", "xhigh", "max"]),
        "nemotron-3.5-lightning-free" => (262144, 262144, false, &[]),
        "longcat-2.5-preview-free" => (1048576, 131072, false, &[]),
        "longcat-2.5-free" => (1048576, 262144, false, &[]),
        "big-pickle" => (262144, 131072, true, &[]),
        "hy4-flash-free" => (1048576, 65536, true, &[]),
        "iceman-free" => (262144, 131072, false, &[]),
        "tidepool-alpha-free" => (1048576, 131072, false, &[]),
        _ => return None,
    })
}
const MEASURED_VISION: &[&str] = &["longcat-2.5-preview-free", "longcat-2.5-free", "big-pickle"];
const FAMILIES: &[(&str, u64, u64, bool)] = &[
    ("^mimo.*v2\\.6", 1048576, 131072, true),
    ("^mimo.*v2\\.5", 1048576, 131072, true),
    ("^mimo", 262144, 131072, true),
    ("^muse.?spark", 1048576, 131072, true),
    ("^nemotron", 128000, 32768, false),
    ("^ling", 128000, 32768, false),
    ("^space.?bunny", 262144, 65536, true),
    ("^union", 262144, 131072, true),
    ("^deepseek", 128000, 64000, false),
    ("^jev", 32768, 4096, false),
];
const CEILINGS:&[&str]=&["deepseek-v4.1-flash-free", "glm-5.3-flash-free"];
