use super::*;
use tokio::time::{Instant, timeout_at};

const SPEED_MAX_OUTPUT_TOKENS: u64 = 4096;
const SPEED_INSTRUCTIONS: &str = "You are measuring throughput. Answer at length.";
const SPEED_MAX_STREAM_RATE: f64 = 2000.0;
const SPEED_MAX_ATTEMPTS: usize = 2;

#[derive(Default)]
struct Reading {
    first_event: Option<f64>,
    non_text: Option<f64>,
    first_text: Option<f64>,
    first_token: Option<f64>,
    sample: String,
    seconds: f64,
    arrived: u64,
    count: u64,
    estimated: bool,
    burst: bool,
    rounds: usize,
    ended_by_itself: bool,
    failure: Option<&'static str>,
}

impl Reading {
    fn record_round(&mut self, round: &Round) {
        if self.sample.chars().count() < 160 {
            let remaining = 160 - self.sample.chars().count();
            self.sample.extend(round.text.chars().take(remaining));
        }
        let arrived = round.text.chars().count().div_ceil(4) as u64;
        self.arrived += arrived;
        let count = if round.stated > 0 {
            round.stated
        } else {
            arrived
        };
        if count == 0 {
            return;
        }
        self.count += count;
        if round.stated == 0 {
            self.estimated = true;
        }
        let (Some(first), Some(last)) = (round.first, round.last) else {
            return;
        };
        let span = last.duration_since(first).as_secs_f64().max(0.0);
        self.seconds += span;
        if count > 1 && (span <= 0.0 || count as f64 / span > SPEED_MAX_STREAM_RATE) {
            self.burst = true;
        }
    }
}

#[derive(Default)]
struct Round {
    first: Option<Instant>,
    last: Option<Instant>,
    text: String,
    stated: u64,
}

fn reported_tokens(event: &Value) -> u64 {
    for container in [
        event,
        &event["response"],
        &event["message"],
        &event["delta"],
    ] {
        let usage = &container["usage"];
        for (field, details) in [
            ("output_tokens", "output_tokens_details"),
            ("completion_tokens", "completion_tokens_details"),
        ] {
            if let Some(value) = usage[field].as_u64().filter(|value| *value > 0) {
                let reasoning = usage[details]["reasoning_tokens"].as_u64().unwrap_or(0);
                return value.saturating_sub(reasoning);
            }
        }
    }
    0
}

impl Round {
    fn event(
        &mut self,
        frame: &str,
        now: Instant,
        start: Instant,
        reading: &mut Reading,
    ) -> Result<bool, &'static str> {
        let mut event = "";
        let mut data = Vec::new();
        for line in frame.lines() {
            if let Some(s) = line.strip_prefix("event:") {
                event = s.trim()
            }
            if let Some(s) = line.strip_prefix("data:") {
                data.push(s.trim_start())
            }
        }
        if data.is_empty() {
            return Ok(false);
        }
        let data = data.join("\n");
        if data.trim() == "[DONE]" {
            return Ok(true);
        }
        let v: Value = serde_json::from_str(&data).map_err(|_| "invalid_response")?;
        let kind = v["type"].as_str().unwrap_or(event);
        let time = (now - start).as_secs_f64();
        reading.first_event.get_or_insert(time);
        if !v["error"].is_null() || matches!(kind, "response.failed" | "error") {
            return Err("invalid_response");
        }
        self.stated = self.stated.max(reported_tokens(&v));
        let delta = &v["choices"][0]["delta"];
        let reasoning = kind.contains("reasoning")
            || matches!(
                v["item"]["type"].as_str(),
                Some("reasoning" | "function_call")
            )
            || matches!(
                v["content_block"]["type"].as_str(),
                Some("thinking" | "tool_use")
            )
            || v["delta"]["thinking"].is_string()
            || delta["reasoning_content"].is_string()
            || delta["reasoning"].is_string()
            || delta["tool_calls"].is_array();
        if reasoning {
            reading.non_text.get_or_insert(time);
        }
        let text = match kind {
            "response.output_text.delta" => v["delta"].as_str(),
            "content_block_delta" => v["delta"]["text"].as_str(),
            _ => delta["content"].as_str(),
        };
        let reasoning_text = match kind {
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                v["delta"].as_str()
            }
            "content_block_delta" => v["delta"]["thinking"].as_str(),
            _ => delta["reasoning_content"]
                .as_str()
                .or_else(|| delta["reasoning"].as_str()),
        };
        if reading.first_token.is_none()
            && (reasoning_text.is_some_and(|text| !text.trim().is_empty())
                || text.is_some_and(|text| !text.trim().is_empty()))
        {
            reading.first_token = Some(time);
        }
        if let Some(s) =
            text.filter(|s| !s.is_empty() && (self.first.is_some() || !s.trim().is_empty()))
        {
            reading.first_text.get_or_insert(time);
            self.first.get_or_insert(now);
            self.last = Some(now);
            self.text.push_str(s);
        }
        Ok(matches!(
            kind,
            "response.completed" | "message_stop" | "response.incomplete"
        ))
    }

    async fn collect(
        &mut self,
        request: reqwest::RequestBuilder,
        start: Instant,
        deadline: &mut Instant,
        window: Duration,
        reading: &mut Reading,
    ) -> Result<bool, &'static str> {
        let mut response = timeout_at(*deadline, request.send())
            .await
            .map_err(|_| "timeout")?
            .map_err(|_| "network_error")?;
        match response.status().as_u16() {
            200..=299 => {}
            429 => return Err("rate_limited"),
            401 | 403 => return Err("auth_error"),
            _ => return Err("http_error"),
        }
        let mut buf = Vec::new();
        let mut frame = String::new();
        let mut window_open = false;
        loop {
            let chunk = timeout_at(*deadline, response.chunk())
                .await
                .map_err(|_| "timeout")?
                .map_err(|_| "network_error")?;
            let Some(chunk) = chunk else {
                if !buf.is_empty() || !frame.is_empty() {
                    frame.push_str(std::str::from_utf8(&buf).map_err(|_| "invalid_response")?);
                    if self.event(&frame, Instant::now(), start, reading)? {
                        return Ok(true);
                    }
                }
                return Err("invalid_response");
            };
            let now = Instant::now();
            buf.extend_from_slice(&chunk);
            let mut pos = 0;
            while let Some(i) = buf[pos..].iter().position(|b| *b == b'\n') {
                let line = std::str::from_utf8(&buf[pos..pos + i])
                    .map_err(|_| "invalid_response")?
                    .trim_end_matches('\r');
                pos += i + 1;
                if !line.is_empty() {
                    frame.push_str(line);
                    frame.push('\n');
                    continue;
                }
                let waiting = reading.first_text.is_none();
                let done = self.event(&frame, now, start, reading)?;
                if waiting && reading.first_text.is_some() {
                    window_open = true;
                    *deadline = now + window;
                }
                if done || (window_open && now >= *deadline) {
                    return Ok(done);
                }
                frame.clear();
            }
            buf.drain(..pos);
            if buf.len() + frame.len() + self.text.len() > 4 * 1024 * 1024 {
                return Err("invalid_response");
            }
        }
    }
}

fn payload(wire: Wire, model: &str, account_backed: bool) -> Value {
    match wire {
        Wire::Messages => json!({
            "model": model,
            "max_tokens": SPEED_MAX_OUTPUT_TOKENS,
            "stream": true,
            "messages": [{"role":"user","content":SPEED_PROMPT}]
        }),
        Wire::Chat => json!({
            "model": model,
            "max_tokens": SPEED_MAX_OUTPUT_TOKENS,
            "stream": true,
            "stream_options": {"include_usage": true},
            "messages": [{"role":"user","content":SPEED_PROMPT}]
        }),
        Wire::Responses if account_backed => json!({
            "model": model,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type":"input_text","text":SPEED_PROMPT}]
            }],
            "max_output_tokens": SPEED_MAX_OUTPUT_TOKENS.max(16),
            "store": false,
            "stream": true,
            "instructions": SPEED_INSTRUCTIONS
        }),
        Wire::Responses => json!({
            "model": model,
            "max_output_tokens": SPEED_MAX_OUTPUT_TOKENS,
            "stream": true,
            "instructions": SPEED_INSTRUCTIONS,
            "input": SPEED_PROMPT
        }),
        Wire::Images => Value::Null,
    }
}

pub(super) async fn run(app: &App, route: &Route) -> Value {
    let window = app
        .settings
        .seconds("YOUNG_ROUTER_SPEED_TEST_WINDOW_SECONDS");
    let surface = match route.wire {
        _ if route.image() || route.video() || route.audio => "",
        Wire::Chat => "openai/chat",
        Wire::Messages => "anthropic",
        Wire::Responses => "openai/responses",
        Wire::Images => "",
    };
    let mut speed = json!({"checked_at":checked_at(),"surface":surface,"protocol":surface,"target":route.probe_model(),"window_seconds":window,"output_token_count_per_second":null,"output_token_count":0,"first_token_seconds":null,"seconds":0.0,"counted_by":"","rounds":0,"sample":"","status":"invalid_config","detail":"This route has no chat wire or credential a speed reading can measure"});
    if surface.is_empty() {
        return speed;
    }

    let mut credential = route.key.clone();
    let mut account_id = None;
    if let Some(account) = route.key.strip_prefix(crate::provider_auth::MARKER) {
        if !crate::provider_auth::trusted_endpoint(&route.base) {
            return speed;
        }
        let Ok((token, account)) = app.provider_auth.core_credential(account).await else {
            return speed;
        };
        credential = token;
        account_id = account.filter(|value| !value.is_empty());
    }
    if credential.is_empty() {
        return speed;
    }
    let account_backed = account_id.is_some() && route.wire == Wire::Responses;
    let endpoint = if account_backed {
        let root = crate::providers::service_root(&json!(route.base.trim_end_matches('/')));
        let Some(root) = root else { return speed };
        format!("{root}/responses")
    } else {
        route.wire.endpoint(&route.base)
    };
    let body = payload(route.wire, route.probe_model(), account_backed);
    let mut headers = json!({"Accept":"text/event-stream","Content-Type":"application/json"});
    if route.wire == Wire::Messages {
        headers["anthropic-version"] = "2023-06-01".into();
    }
    speed["original_request"] =
        json!({"url":endpoint,"method":"POST","body":body,"headers":headers});

    let start = Instant::now();
    let wait_budget = Duration::from_secs_f64(
        app.settings
            .seconds("YOUNG_ROUTER_MODEL_PROBE_TIMEOUT_SECONDS"),
    );
    let mut reading = Reading::default();
    while reading.rounds < SPEED_MAX_ATTEMPTS {
        reading.rounds += 1;
        let start = Instant::now();
        let mut deadline = Instant::now() + wait_budget;
        let mut round = Round::default();
        let mut request = app
            .client
            .post(&endpoint)
            .header("accept", "text/event-stream")
            .header("accept-language", "zh-CN,zh;q=0.9,en;q=0.8")
            .header("user-agent", crate::gateway::browser_user_agent())
            .json(&body);
        request = if route.wire == Wire::Messages {
            request
                .header("x-api-key", &credential)
                .header("anthropic-version", "2023-06-01")
        } else {
            request.bearer_auth(&credential)
        };
        if let Some(account_id) = account_id.as_deref().filter(|_| account_backed) {
            request = request.header("chatgpt-account-id", account_id);
        }
        let result = round
            .collect(
                request,
                start,
                &mut deadline,
                Duration::from_secs_f64(window),
                &mut reading,
            )
            .await;
        if round.first.is_none()
            && reading.rounds < SPEED_MAX_ATTEMPTS
            && !matches!(result, Err("auth_error" | "rate_limited"))
        {
            reading = Reading {
                rounds: reading.rounds,
                ..Reading::default()
            };
            continue;
        }
        reading.record_round(&round);
        match result {
            Ok(ended) => reading.ended_by_itself = ended,
            Err("timeout") if round.first.is_some() => {}
            Err(error) => reading.failure = Some(error),
        }
        break;
    }
    let finished = Instant::now();
    speed["rounds"] = reading.rounds.into();
    speed["sample"] = reading.sample.clone().into();
    speed["first_event_seconds"] = reading.first_event.into();
    speed["first_non_text_seconds"] = reading.non_text.into();
    speed["first_token_seconds"] = reading
        .first_token
        .map(|value| (value * 1000.).round() / 1000.)
        .into();
    if reading.arrived == 0 {
        let status = reading.failure.unwrap_or(if reading.ended_by_itself {
            "invalid_response"
        } else {
            "timeout"
        });
        speed["status"] = status.into();
        speed["detail"] = if reading.ended_by_itself {
            "The answer ended without any output to measure"
        } else {
            "No output arrived before the first-token budget closed"
        }
        .into();
        speed["seconds"] = (((finished - start).as_secs_f64() * 1000.).round() / 1000.).into();
        return speed;
    }

    speed["status"] = "ok".into();
    speed["output_token_count"] = reading.count.into();
    speed["counted_by"] = if reading.estimated {
        "estimate"
    } else {
        "upstream"
    }
    .into();
    speed["seconds"] = ((reading.seconds * 1000.).round() / 1000.).into();
    let mut detail = if reading.count <= 1 {
        format!(
            "Measured {} output token; there is not enough output to assess streaming cadence",
            reading.count
        )
    } else if reading.burst || reading.seconds <= 0.0 {
        format!(
            "Measured {} output tokens; they arrived together during sampling, so no generation rate could be estimated",
            reading.count
        )
    } else {
        speed["output_token_count_per_second"] =
            ((reading.count as f64 / reading.seconds * 10.).round() / 10.).into();
        format!(
            "Measured {} output tokens in {:.1}s on {surface}",
            reading.count, reading.seconds
        )
    };
    if let Some(failure) = reading.failure {
        detail.push_str(&format!("; the stream ended early ({failure})"));
    }
    speed["detail"] = detail.into();
    speed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reported_tokens_exclude_reasoning_details() {
        assert_eq!(
            reported_tokens(&json!({
                "type":"response.completed",
                "response":{"usage":{"output_tokens":500,"output_tokens_details":{"reasoning_tokens":200}}}
            })),
            300
        );
        assert_eq!(
            reported_tokens(&json!({
                "usage":{"completion_tokens":90,"completion_tokens_details":{"reasoning_tokens":30}}
            })),
            60
        );
        assert_eq!(
            reported_tokens(&json!({"type":"message_delta","usage":{"output_tokens":44}})),
            44
        );
    }

    #[test]
    fn responses_speed_payload_carries_instructions_in_both_shapes() {
        let regular = payload(Wire::Responses, "gpt-6", false);
        assert_eq!(regular["instructions"], SPEED_INSTRUCTIONS);
        assert_eq!(regular["input"], SPEED_PROMPT);
        assert_eq!(regular["stream"], true);
        assert!(regular.get("store").is_none());

        let account = payload(Wire::Responses, "gpt-6", true);
        assert_eq!(account["instructions"], SPEED_INSTRUCTIONS);
        assert_eq!(account["store"], false);
        assert_eq!(account["input"][0]["type"], "message");
        assert_eq!(account["input"][0]["content"][0]["type"], "input_text");
    }

    #[test]
    fn buffered_round_sets_no_rate() {
        let now = Instant::now();
        let mut reading = Reading::default();
        reading.record_round(&Round {
            first: Some(now),
            last: Some(now),
            text: "answer".repeat(100),
            stated: 1000,
        });
        assert!(reading.burst);
        assert_eq!(reading.count, 1000);
        assert_eq!(reading.arrived, 150);
        assert_eq!(reading.seconds, 0.0);
    }

    #[test]
    fn one_token_round_is_insufficient_to_classify_streaming() {
        let now = Instant::now();
        let mut reading = Reading::default();
        reading.record_round(&Round {
            first: Some(now),
            last: Some(now),
            text: "x".into(),
            stated: 1,
        });

        assert!(!reading.burst);
        assert_eq!(reading.count, 1);
        assert_eq!(reading.seconds, 0.0);
    }
}
