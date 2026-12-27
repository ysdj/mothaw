pub(crate) const DEPLOYMENT_COOLDOWN_FILE_ENV: &str = "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FILE";
pub(crate) const REPLAY_SHORTENING_FILE_ENV: &str = "YOUNG_ROUTER_REPLAY_SHORTENING_FILE";
pub(crate) const RECENT_REQUESTS_LOG_ENV: &str = "LITELLM_RECENT_REQUESTS_LOG";
pub(crate) const ROUTE_RECOVERY_STATE_FILE_ENV: &str = "YOUNG_ROUTER_ROUTE_RECOVERY_STATE_FILE";
pub(crate) const SESSION_DEPLOYMENT_AFFINITY_FILE_ENV: &str =
    "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY_FILE";
pub(crate) const DEPLOYMENT_CONCURRENCY_FILE_ENV: &str = "YOUNG_ROUTER_DEPLOYMENT_CONCURRENCY_FILE";
pub(crate) const WEBSOCKET_MAX_FRAME_BYTES_ENV: &str = "YOUNG_ROUTER_WEBSOCKET_MAX_FRAME_BYTES";
pub(crate) const WEBSOCKET_MAX_FRAME_DEFAULT_BYTES: usize = 64 * 1024 * 1024;

fn parse_websocket_max_frame_bytes(raw: Option<&str>) -> usize {
    raw.map(str::trim)
        .and_then(|value| value.parse::<i128>().ok())
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
        .unwrap_or(WEBSOCKET_MAX_FRAME_DEFAULT_BYTES)
}

pub(crate) fn websocket_max_frame_bytes() -> usize {
    let raw = std::env::var(WEBSOCKET_MAX_FRAME_BYTES_ENV).ok();
    parse_websocket_max_frame_bytes(raw.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_frame_limit_reads_a_positive_integer_or_uses_64_mib() {
        assert_eq!(parse_websocket_max_frame_bytes(None), 67_108_864);
        assert_eq!(parse_websocket_max_frame_bytes(Some("")), 67_108_864);
        assert_eq!(
            parse_websocket_max_frame_bytes(Some(" 1048576 ")),
            1_048_576
        );
        assert_eq!(parse_websocket_max_frame_bytes(Some("+2097152")), 2_097_152);
        for invalid in ["0", "-5", "bad", "1.5"] {
            assert_eq!(parse_websocket_max_frame_bytes(Some(invalid)), 67_108_864);
        }
    }
}
