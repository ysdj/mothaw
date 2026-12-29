use crate::{
    Shared,
    config::{Config, Route},
    runtime::Runtime,
};
use serde_json::Value;
use std::time::{Duration, Instant};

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

// Only wait for peers that passed the request filters but were cooling. The
// dispatcher will run the full selection again before sending any bytes.
pub(super) async fn wait_for_peer<'a>(
    app: &Shared,
    cfg: &Config,
    body: &Value,
    claims: &super::hedge::Claims,
    peers: &mut Vec<&'a Route>,
    started: Instant,
) -> Option<&'a str> {
    let (limit, interval) = limits(&app.settings, body);
    let mut logged = false;
    loop {
        let remaining = limit.checked_sub(started.elapsed())?;
        let gate = crate::relay::balance::Gate::load(app);
        peers.retain(|route| !claims.contains(&route.id) && !gate.blocks(cfg, route));
        let now = Instant::now();
        let (route, until) = peers
            .iter()
            .map(|route| {
                (
                    *route,
                    super::recovery::route_cooldown_until(route, now).unwrap_or(now),
                )
            })
            .min_by_key(|(_, until)| *until)?;
        let delay = until.saturating_duration_since(now);
        if delay.is_zero() {
            return Some(&route.name);
        }
        if !logged {
            app.activity.record(
                "route-trace",
                super::codex_contract::route_trace(
                    body,
                    "route_recovery_poll_waiting_for_cooldown",
                    serde_json::json!({"model_group":route.name, "deployment_id":route.id,
                    "cooldown_remaining_seconds":delay.as_secs_f64()}),
                ),
            );
            logged = true;
        }
        tokio::time::sleep(delay.min(interval).min(remaining)).await;
    }
}
