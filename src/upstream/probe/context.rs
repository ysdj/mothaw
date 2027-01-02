use super::*;

const LADDER: [u64; 8] = [
    8_000, 32_000, 64_000, 128_000, 200_000, 256_000, 512_000, 1_000_000,
];
const MARKERS: [&str; 12] = [
    "context length",
    "context_length",
    "maximum context",
    "max context",
    "too many tokens",
    "token limit",
    "prompt is too long",
    "input is too long",
    "input length",
    "reduce the length",
    "exceeds the maximum",
    "too large for the model",
];

fn label(size: u64) -> String {
    if size >= 1_000_000 {
        format!("{}M", size / 1_000_000)
    } else {
        format!("{}k", size / 1000)
    }
}

async fn step(
    app: &App,
    route: &Route,
    wire: Wire,
    size: u64,
    timeout: Duration,
) -> Result<bool, &'static str> {
    // The source modelprint ladder uses a four-byte filler per nominal token.
    let bytes = usize::try_from(size)
        .ok()
        .and_then(|n| n.checked_mul(4))
        .filter(|n| *n <= 64 * 1024 * 1024)
        .ok_or("invalid_config")?;
    let phrase = "the quick brown fox jumps over the lazy dog. ";
    let mut filler = phrase.repeat(bytes.div_ceil(phrase.len()));
    filler.truncate(bytes);
    let body = json!({"model":route.probe_model(),"messages":[{"role":"user","content":filler}],"max_tokens":1});
    let mut response = request(app, route, wire, &body)
        .await
        .timeout(timeout)
        .send()
        .await
        .map_err(|_| "network_error")?;
    let status = response.status().as_u16();
    match status {
        429 => return Err("rate_limited"),
        500..=599 => return Err("http_error"),
        413 => return Ok(false),
        _ => {}
    }
    let mut raw = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "network_error")? {
        if raw.len() + chunk.len() > 1024 * 1024 {
            return Err("http_error");
        }
        raw.extend_from_slice(&chunk);
    }
    if response.status().is_success()
        && serde_json::from_slice::<Value>(&raw)
            .is_ok_and(|v| v.is_object() && v["error"].is_null())
    {
        return Ok(true);
    }
    let error = String::from_utf8_lossy(&raw).to_ascii_lowercase();
    if MARKERS.iter().any(|m| error.contains(m)) {
        return Ok(false);
    }
    Err(match status {
        401 | 403 => "auth_error",
        404 => "model_unavailable",
        _ => "http_error",
    })
}

pub(super) async fn run(app: &App, route: &Route, declared: Option<u64>) -> Value {
    let name = route.probe_model().to_ascii_lowercase();
    let (wire, protocol, surface) = if name.starts_with("claude") || name.contains("/claude") {
        (Wire::Messages, "anthropic", "anthropic")
    } else {
        (Wire::Chat, "openai", "openai/chat")
    };
    let mut reading = json!({"protocol":protocol,"surface":surface,"checked_at":checked_at(),"target":route.probe_model(),"accepted":null,"rejected":null,"ladder_top":null,"calls":0,"top":false,"cause":"","value":""});
    if route.image() || route.video() || route.audio {
        reading["status"] = "skipped".into();
        reading["detail"] = "A generation route holds no conversation to size".into();
    } else if route.key.is_empty() {
        reading["status"] = "invalid_config".into();
        reading["detail"] = "The route has no credential or upstream name to ask".into();
    } else {
        let started = std::time::Instant::now();
        let timeout = Duration::from_secs_f64(
            app.settings
                .seconds("YOUNG_ROUTER_CONTEXT_PROBE_TIMEOUT_SECONDS"),
        );
        let mut accepted = 0;
        let mut rejected = None;
        let mut cause = "";
        let mut calls = 0;
        for size in declared.into_iter().chain(
            LADDER
                .into_iter()
                .filter(|s| declared.is_none_or(|n| *s < n)),
        ) {
            let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
                cause = "network_error";
                break;
            };
            calls += 1;
            match step(app, route, wire, size, remaining).await {
                Ok(true) => {
                    accepted = size;
                    if Some(size) == declared {
                        break;
                    }
                }
                Ok(false) => {
                    rejected = Some(size);
                    if Some(size) != declared {
                        break;
                    }
                }
                Err(reason) => {
                    cause = reason;
                    rejected = None;
                    break;
                }
            }
        }
        let top = accepted >= 1_000_000 && rejected.is_none();
        let status = if accepted > 0 {
            "measured"
        } else if matches!(
            cause,
            "rate_limited" | "network_error" | "http_error" | "invalid_config"
        ) {
            cause
        } else {
            "unavailable"
        };
        let value = match (accepted, rejected) {
            (0, None) => String::new(),
            (0, Some(n)) => format!("≤{} (refused)", label(n)),
            (n, Some(m)) => format!(">{} ≤{}", label(n), label(m)),
            (n, None) => format!("≥{}{}", label(n), if top { " (ladder-top)" } else { "" }),
        };
        let detail = if !cause.is_empty() {
            format!("Context probe stopped on {cause} after accepting {accepted} tokens")
        } else if accepted == 0 {
            "The route refused the smallest size it was asked".to_string()
        } else {
            format!("The route accepted {accepted} tokens of input")
        };
        reading.as_object_mut().unwrap().extend(json!({"accepted":accepted,"rejected":rejected,"top":top,"ladder_top":1_000_000u64.max(accepted).max(rejected.unwrap_or(0)),"status":status,"value":value,"cause":cause,"detail":detail,"calls":calls}).as_object().unwrap().clone());
    }
    let ok = reading["status"] == "measured";
    json!({"ok":ok,"available":ok,"unreachable":false,"kind":"context","model_id":route.id,"provider_id":route.info["provider"],"protocols":[],"surfaces":[],"recommended_surface":null,"summary":{"available_surfaces":[],"unavailable_surfaces":[],"unreachable_surfaces":[],"transport":"","statuses":{}},"context":reading,"detail":if ok{"Context probe completed"}else{"The context probe did not produce a reading"}})
}
