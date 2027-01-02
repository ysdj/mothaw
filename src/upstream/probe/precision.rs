//! Native one-token/v1 sampling (llm-fingerprint-detector, see THIRD_PARTY_NOTICES.md).
//! The original detector always speaks Chat Completions, even if the preferred
//! wire for normal traffic is Responses. Do not mix different prompt protocols.
#[path = "precision/battery.rs"]
mod battery;
#[path = "precision/stats.rs"]
mod stats;
use super::*;
use battery::{CELLS, Cell};
use futures_util::{StreamExt, stream};
use stats::Distribution;
use tokio::time::{Instant, sleep, timeout};

const CONCURRENCY: usize = 8;
include!("../generated/precision.rs");
const PROTOCOL: &str = "one-token/v1";
const BUDGET: f64 = 20.;

struct Sample {
    text: String,
    ms: f64,
    tokens: Option<f64>,
    reasoning: Option<f64>,
}
#[derive(Clone, Copy)]
enum Strategy {
    Reasoning,
    Thinking,
    Effort,
    Bare,
    PostReasoning,
}
impl Strategy {
    fn body(self, route: &Route, cell: &Cell, prompt: &str) -> Value {
        let cap = if matches!(self, Self::PostReasoning) {
            POST_CAP
        } else {
            CAP
        };
        let mut body = json!({"model":route.probe_model(),"stream":false,"temperature":1,"max_tokens":cap,"messages":[{"role":"system","content":cell.system()},{"role":"user","content":prompt}]});
        match self {
            Self::Reasoning => body["reasoning"] = json!({"enabled":false}),
            Self::Thinking => body["thinking"] = json!({"type":"disabled"}),
            Self::Effort => body["reasoning_effort"] = "none".into(),
            Self::Bare | Self::PostReasoning => {}
        }
        body
    }
}
fn draw(range: usize) -> usize {
    (uuid::Uuid::new_v4().as_u128() as usize) % range
}
fn prompt(cell: &Cell) -> &'static str {
    cell.prompts[draw(cell.prompts.len())]
}

#[cfg(test)]
mod changes_test {
    use super::*;
    #[test]
    fn split_half_uses_the_stable_job_index_not_completion_order() {
        // Eight cells, ten jobs per cell. Completion order is deliberately
        // unrelated to the sample index; the record index is what splits the
        // two halves. Deliver in reverse order to verify the recorded sample
        // number (not arrival order) assigns the halves.
        let mut records: Vec<_> = (0..10).map(|sample| (sample % 5, sample)).collect();
        records.reverse();
        let mut d = Distribution::default();
        for (_index, sample_number) in records {
            let cell = &CELLS[0];
            let sample = Sample {
                text: "42".into(),
                ms: 1.,
                tokens: None,
                reasoning: None,
            };
            d.record(cell, sample, sample_number);
        }
        let json = d.json(&CELLS[0]);
        assert_eq!(json["counts"]["42"], 10);
        assert_eq!(json["complete"], true);
        assert_eq!(json["selfConsistent"], true);
        assert_eq!(d.split(), Some(0.));
    }
}

struct Run<'a> {
    app: &'a App,
    route: &'a Route,
    sequence: u64,
}
impl Run<'_> {
    fn current(&self) -> bool {
        self.app
            .core
            .lock()
            .is_ok_and(|core| core.probe_current(&self.route.id, self.sequence))
    }
    async fn detect(&self) -> Result<Strategy, &'static str> {
        use Strategy::{Bare, Effort, PostReasoning, Reasoning, Thinking};
        let base = self.route.base.to_lowercase();
        let hints = if base.contains("openrouter.ai") {
            [Reasoning, Effort, Thinking]
        } else if base.contains("api.openai.com") {
            [Effort, Reasoning, Thinking]
        } else if base.contains("api.deepseek.com") {
            [Effort, Thinking, Reasoning]
        } else if base.contains("bigmodel.cn") {
            [Thinking, Effort, Reasoning]
        } else {
            [Reasoning, Thinking, Effort]
        };
        for strategy in hints.into_iter().chain([Bare]) {
            let cell = &CELLS[0];
            match self
                .ask(&strategy.body(self.route, cell, prompt(cell)), 0)
                .await
            {
                Ok(sample) if !sample.text.trim().is_empty() => return Ok(strategy),
                Err(err @ ("auth_error" | "network_error" | "cancelled")) => return Err(err),
                _ => {}
            }
        }
        Ok(PostReasoning)
    }
    async fn ask(&self, body: &Value, retries: u32) -> Result<Sample, &'static str> {
        for attempt in 0..=retries {
            if !self.current() {
                return Err("cancelled");
            }
            let start = Instant::now();
            let answer = request(self.app, self.route, Wire::Chat, body)
                .await
                .version(reqwest::Version::HTTP_11)
                .timeout(Duration::from_secs(30))
                .send()
                .await;
            let response = match answer {
                Ok(response) => response,
                Err(e) if e.is_timeout() && attempt < retries => continue,
                Err(e) if e.is_timeout() => return Err("timeout"),
                Err(_) => return Err("network_error"),
            };
            let ms = start.elapsed().as_secs_f64() * 1000.;
            match response.status().as_u16() {
                401 | 403 => return Err("auth_error"),
                429 | 500..=599 if attempt < retries => {
                    let delay = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|n| n.is_finite() && *n >= 0.)
                        .map(|n| Duration::from_secs_f64(n.min(86400.)))
                        .unwrap_or_else(|| {
                            Duration::from_millis((800 << attempt) + draw(400) as u64)
                        });
                    drop(response);
                    sleep(delay).await;
                    continue;
                }
                429 => return Err("rate_limited"),
                200..=299 => {}
                _ => return Err("http_error"),
            }
            let json = response
                .json::<Value>()
                .await
                .map_err(|_| "invalid_response")?;
            if !json["error"].is_null() {
                return Err("invalid_response");
            }
            let content = &json["choices"][0]["message"]["content"];
            let text = match content {
                Value::String(s) => s.clone(),
                Value::Array(v) => v
                    .iter()
                    .filter_map(|p| p.as_str().or_else(|| p["text"].as_str()))
                    .collect(),
                _ => String::new(),
            };
            let usage = &json["usage"];
            return Ok(Sample {
                text,
                ms,
                tokens: usage["completion_tokens"].as_f64(),
                reasoning: usage["completion_tokens_details"]["reasoning_tokens"]
                    .as_f64()
                    .or_else(|| usage["reasoning_tokens"].as_f64()),
            });
        }
        unreachable!()
    }
    async fn sample(&self, n: usize) -> Result<(Strategy, Vec<Distribution>), &'static str> {
        let adapter = self.detect().await?;
        // Keep the sample number with the cell. Completion order depends on
        // network scheduling and retries, so using it to split the halves can
        // change the consistency verdict for the very same answers.
        let mut jobs = (0..n * SAMPLES).map(|i| (i % n, i / n)).collect::<Vec<_>>();
        for i in (1..jobs.len()).rev() {
            jobs.swap(i, draw(i + 1));
        }
        let mut results = stream::iter(jobs)
            .map(|(index, sample)| async move {
                let cell = &CELLS[index];
                let body = adapter.body(self.route, cell, prompt(cell));
                (index, sample, self.ask(&body, 2).await)
            })
            .buffer_unordered(CONCURRENCY);
        let mut dist = (0..n).map(|_| Distribution::default()).collect::<Vec<_>>();
        let mut network = 0;
        while let Some((cell, sample, result)) = results.next().await {
            if !self.current() {
                return Err("cancelled");
            }
            network = if matches!(result, Err("network_error")) {
                network + 1
            } else {
                0
            };
            if network >= 8 {
                return Err("network_error");
            }
            match result {
                Ok(answer) => dist[cell].record(&CELLS[cell], answer, sample),
                Err(err @ ("auth_error" | "cancelled")) => return Err(err),
                Err(_) => dist[cell].errors += 1,
            }
        }
        Ok((adapter, dist))
    }
}

fn error(reason: &str) -> Value {
    let detail = match reason {
        "over_budget" => "The endpoint could not finish the precision check within the time budget",
        "auth_error" => "The precision endpoint rejected this credential",
        "network_error" => "The precision endpoint could not be reached",
        "invalid_config" => {
            "This route has no chat wire, credential or upstream name for a precision check"
        }
        "insufficient" => "Not enough valid answers to record a usable baseline",
        _ => "No precision measurement was produced",
    };
    json!({"status":if reason=="over_budget" {"over_budget"} else {"unavailable"},"detail":detail,"cause":reason})
}

async fn measure(run: &Run<'_>, reference: Option<&Value>) -> Value {
    let route = run.route;
    if route.key.is_empty() || route.image() || route.video() || route.audio {
        return error("invalid_config");
    }
    let n = CELLS.len();
    let seconds = if reference.is_some() {
        run.app
            .settings
            .seconds("YOUNG_ROUTER_DEGRADATION_PROBE_TIMEOUT_SECONDS")
    } else {
        run.app.settings.seconds("YOUNG_ROUTER_LFD_TIMEOUT_SECONDS")
    };
    let start = Instant::now();
    let (strategy, mut dist) = match timeout(Duration::from_secs_f64(seconds), run.sample(n)).await
    {
        Ok(Ok(result)) => result,
        Ok(Err(reason)) => return error(reason),
        Err(_) => return error("over_budget"),
    };
    let elapsed = start.elapsed().as_secs_f64();
    if !dist.iter().all(Distribution::usable) {
        return error("insufficient");
    }
    let mut errors = 0;
    let mut cells = serde_json::Map::new();
    let mut splits = Vec::new();
    let mut scores = Vec::new();
    for (d, cell) in dist.iter_mut().zip(&CELLS) {
        errors += d.errors;
        splits.extend(d.split());
        if let Some(baseline) = reference {
            scores.extend(d.compare(&baseline["cells"][cell.id]));
        }
        cells.insert(cell.id.into(), d.json(cell));
    }
    let split = stats::mean(&splits);
    let complete = dist.iter().all(Distribution::complete);
    let consistent = stats::consistency(&splits, n, complete);
    let baseline_consistent = reference.and_then(stats::stored_consistency);
    let post = matches!(strategy, Strategy::PostReasoning);
    let captured = checked_at();
    let fp = json!({"formatVersion":1,"protocol":PROTOCOL,"model":route.probe_model(),"collectedAt":captured,"samplesPerCell":SAMPLES,"postReasoning":post,"cells":cells,"meta":{"tool":"llm-fingerprint-detector"}});
    let Some(baseline) = reference else {
        return json!({"status":"captured","model":route.probe_model(),"captured_at":captured,"fingerprint":fp,"split_half_jsd":split,"self_consistent":consistent,"cells":n});
    };
    let mut warnings = Vec::new();
    if post {
        warnings.push("Reasoning could not be disabled; samples were collected after reasoning with a higher token limit.".to_owned());
    }
    if consistent == Some(false) {
        warnings
            .push("The two halves of this run have noticeably different distributions.".to_owned());
    }
    if errors > 0 {
        warnings.push(format!(
            "{errors} of {} requests failed and were excluded.",
            n * SAMPLES
        ));
    }
    let protocol_mismatch = baseline["protocol"] != PROTOCOL;
    let mut result = stats::compare(
        &scores,
        consistent.filter(|_| !protocol_mismatch),
        baseline_consistent.filter(|_| !protocol_mismatch),
        protocol_mismatch,
    );
    let extra = json!({"elapsed_seconds":(elapsed*10.).round()/10.,"budget_seconds":BUDGET,"over_budget":elapsed>BUDGET,"transport":"http/1.1","protocol_mismatch":protocol_mismatch,"split_half_jsd":split,"self_consistent":consistent,"baseline_consistent":baseline_consistent,"post_reasoning":post,"cells":n,"samples_per_cell":SAMPLES,"warnings":warnings,"fingerprint":fp,"engine":{"name":"llm-fingerprint-detector","mode":"single-token distributions","available":true,"cells":n,"samples_per_cell":SAMPLES,"concurrency":CONCURRENCY,"budget_seconds":BUDGET,"thresholds":{"JSD_MATCH_THRESHOLD":MATCH,"JSD_MISMATCH_THRESHOLD":MISMATCH}}});
    result
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    result
}

pub(super) async fn apply(app: &App, route: &Route, sequence: u64, reply: &mut Value) {
    let reference = route
        .info
        .pointer("/precision_reference/fingerprint")
        .filter(|v| v["cells"].as_object().is_some_and(|c| !c.is_empty()))
        // Older captures held only four cells and lacked the per-cell
        // stability evidence. Recapture those instead of turning an
        // incomparable baseline into a permanent "uncertain" result.
        .filter(|v| stats::stored_consistency(v).is_some());
    let mut degradation = reply["degradation"].take();
    if degradation.is_null() {
        degradation = json!({"status":"skipped","target":route.probe_model(),"protocol":"openai","surface":"openai/chat","label":null,"verdict":"","score":null,"cause":"","detail":"This press asked for the precision check only","checked_at":checked_at(),"detectors":[],"brands":[],"candidates":[]});
    }
    if route.video() || route.image() || route.audio {
        degradation["detail"] = "This route serves media rather than conversation".into();
        reply["degradation"] = degradation;
        return;
    }
    let required = if route
        .probe_model()
        .to_ascii_lowercase()
        .starts_with("claude")
    {
        "anthropic"
    } else {
        "openai/chat"
    };
    let status = reply["summary"]["statuses"][required]
        .as_str()
        .unwrap_or("unavailable");
    if status != "ok" {
        degradation["status"] = if matches!(status, "timeout" | "network_error" | "refused") {
            "unreachable"
        } else {
            "error"
        }
        .into();
        degradation["cause"] = status.into();
        degradation["detail"] =
            format!("The {required} surface did not answer the availability probe ({status})")
                .into();
        reply["degradation"] = degradation;
        return;
    }
    let result = measure(
        &Run {
            app,
            route,
            sequence,
        },
        reference,
    )
    .await;
    let mut reading = if reference.is_none() {
        let mut brief = if result["status"] == "captured" {
            json!({
                "status":"captured",
                "cause":"baseline_recorded",
                "detail":"Saved this route's own answer distribution as its baseline. This is not a comparison or a quantisation verdict."
            })
        } else {
            result.clone()
        };
        brief["captured_at"] = result["captured_at"].clone();
        degradation["precision_capture"] = result;
        brief
    } else {
        result
    };
    if reading["captured_at"].is_null()
        && let Some(reading) = reading.as_object_mut()
    {
        reading.remove("captured_at");
    }
    degradation["precision"] = reading.clone();
    reply["degradation"] = degradation;
    reply["precise"] = reading;
}
