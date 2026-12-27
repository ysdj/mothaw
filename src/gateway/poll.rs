use crate::runtime::Runtime;
use serde_json::Value;
use std::time::Duration;

const MAX: &str = "YOUNG_ROUTER_RECOVERY_MAX_SECONDS";
const INTERVAL: &str = "YOUNG_ROUTER_RECOVERY_INTERVAL_SECONDS";

fn positive(value: Option<String>, default: f64) -> f64 {
    value
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(default)
}

pub(super) fn limits(settings: &Runtime, body: &Value) -> (Duration, Duration) {
    let override_max = ["litellm_metadata", "metadata"]
        .into_iter()
        .find_map(|container| {
            let value = &body[container]["route_recovery_max_seconds"];
            value
                .as_f64()
                .or_else(|| value.as_str()?.trim().parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value >= 0.0)
        });
    let max = override_max.unwrap_or_else(|| positive(settings.get(MAX), 14400.0));
    let interval = positive(settings.get(INTERVAL), 5.0).max(0.001);
    (
        Duration::from_secs_f64(max),
        Duration::from_secs_f64(interval),
    )
}
