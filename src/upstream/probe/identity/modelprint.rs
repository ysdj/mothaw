//! Native modelprint adapter. Reference data and upstream license are bundled.
use super::super::*;
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::time::timeout;
include!("../../generated/modelprint.rs");
#[derive(Clone)]
struct Reply {
    status: u16,
    body: Value,
}
impl Reply {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status) && !self.body["error"].is_object()
    }
    fn usage(&self) -> Option<i64> {
        self.body["usage"]["prompt_tokens"].as_i64()
    }
    fn reason(&self) -> &str {
        self.body["choices"][0]["native_finish_reason"]
            .as_str()
            .or_else(|| self.body["choices"][0]["finish_reason"].as_str())
            .unwrap_or("")
    }
    fn tops(&self) -> Option<Vec<f64>> {
        let lp = &self.body["choices"][0]["logprobs"];
        ["content", "reasoning_content", "refusal"]
            .into_iter()
            .find_map(|k| lp[k][0]["top_logprobs"].as_array())
            .map(|a| a.iter().filter_map(|x| x["logprob"].as_f64()).collect())
    }
}
struct Client<'a> {
    app: &'a App,
    route: &'a Route,
    sequence: u64,
    calls: AtomicUsize,
}
impl Client<'_> {
    async fn ask(&self, mut body: Value) -> Result<Reply, &'static str> {
        if !self
            .app
            .core
            .lock()
            .is_ok_and(|c| c.probe_current(&self.route.id, self.sequence))
        {
            return Err("cancelled");
        }
        body["model"] = self.route.probe_model().into();
        self.calls.fetch_add(1, Ordering::Relaxed);
        let response = request(self.app, self.route, Wire::Chat, &body)
            .await
            .send()
            .await
            .map_err(|_| "network error")?;
        let status = response.status().as_u16();
        match status {
            401 | 403 => return Err("auth_error"),
            429 => return Err("rate_limited"),
            500..=599 => return Err("upstream_error"),
            _ => {}
        }
        let mut bytes = Vec::new();
        let mut response = response;
        while let Some(chunk) = response.chunk().await.map_err(|_| "network error")? {
            if bytes.len() + chunk.len() > 256 * 1024 {
                return Err("invalid response");
            };
            bytes.extend_from_slice(&chunk);
        }
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok(Reply { status, body })
    }
    async fn text(&self, content: &str, max: u64) -> Result<Reply, &'static str> {
        self.ask(json!({"messages":[{"role":"user","content":content}],"max_tokens":max}))
            .await
    }
}
fn failure(reply: &Reply) -> String {
    match reply.status {
        429 => "model busy (rate limited)".into(),
        502..=504 => "model overloaded".into(),
        408 => "model timed out".into(),
        401 | 403 => format!("key rejected ({})", reply.status),
        _ => format!("probe-failed: {}", reply.status),
    }
}
fn usable(value: &str) -> bool {
    let s = value.trim().to_ascii_lowercase();
    !s.is_empty()
        && !(s.contains("key limit")
            || s.contains("insufficient credits")
            || s.contains("no endpoints")
            || s.contains("://"))
        && ![
            "probe-failed",
            "model busy",
            "model overloaded",
            "model timed out",
            "model too slow",
            "network error",
            "unstable",
            "usage not reported",
            "router-spread-unstable",
            "cancelled",
        ]
        .iter()
        .any(|p| s.starts_with(p))
        && ![
            "logprobs-unsupported",
            "degenerate-distribution",
            "missing-probe-text",
            "no-router-metadata",
        ]
        .contains(&s.as_str())
}
fn normalize(s: &str) -> String {
    let lower = s.trim().to_lowercase();
    let s = lower.rsplit('/').next().unwrap_or("");
    let s = if s.starts_with('[') {
        s.split_once(']').map(|(_, suffix)| suffix).unwrap_or(s)
    } else {
        s
    };
    s.replace(['_', '.', ' '], "-")
}
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (normalize(a), normalize(b));
    !a.is_empty()
        && !b.is_empty()
        && (a == b || a.starts_with(&format!("{b}-")) || b.starts_with(&format!("{a}-")))
}
fn family(s: &str) -> String {
    normalize(s).split('-').next().unwrap_or("").to_owned()
}

#[derive(Clone)]
struct Candidate {
    stem: String,
    model: String,
    values: BTreeMap<String, String>,
    hits: usize,
    total: usize,
    tokenizer_hits: usize,
}
impl Candidate {
    fn share(&self) -> f64 {
        if self.total == 0 {
            0.
        } else {
            self.hits as f64 / self.total as f64
        }
    }
    fn strong(&self) -> bool {
        self.total >= 4 && self.tokenizer_hits >= 2
    }
    fn rank(&self) -> (bool, u64, usize) {
        (
            self.strong(),
            (self.share() * 1_000_000.) as u64,
            self.total,
        )
    }
    fn json(&self) -> Value {
        json!({"model":self.model,"baseline":self.stem,"share":(self.share()*1000.).round()/1000.,"hits":self.hits,"total":self.total,"tokenizer_hits":self.tokenizer_hits})
    }
}
fn attribute(
    observed: &BTreeMap<String, String>,
    route: &Route,
) -> (Option<String>, f64, String, Vec<Value>) {
    let data: Value = serde_json::from_str(BASELINES).expect("bundled model data");
    let mut rows = data.as_array().cloned().unwrap_or_default();
    rows.retain(|x| {
        !normalize(x["model"].as_str().unwrap_or("")).starts_with("claude")
            && !normalize(x["model"].as_str().unwrap_or("")).starts_with("gemini")
    });
    rows.sort_by_key(|x| {
        let model = x["model"].as_str().unwrap_or("");
        (
            if same(model, route.probe_model()) {
                0
            } else if family(model) == family(route.probe_model()) {
                1
            } else {
                2
            },
            x["official"] != true,
            x["stem"].as_str().unwrap_or("").to_owned(),
        )
    });
    if let Some(reference) = route
        .info
        .get("reference_fingerprint")
        .filter(|v| v["model"].as_str().is_some_and(|m| !m.is_empty()) && v["values"].is_object())
    {
        rows.push(
            json!({"stem":"reference","model":reference["model"],"values":reference["values"]}),
        );
    }
    let mut candidates = Vec::new();
    for row in rows {
        let values: BTreeMap<String, String> =
            serde_json::from_value(row["values"].clone()).unwrap_or_default();
        let mut candidate = Candidate {
            stem: row["stem"].as_str().unwrap_or("").into(),
            model: row["model"].as_str().unwrap_or("").into(),
            values,
            hits: 0,
            total: 0,
            tokenizer_hits: 0,
        };
        for (name, value) in &candidate.values {
            let Some(current) = observed.get(name) else {
                continue;
            };
            if !usable(current) || !usable(value) {
                continue;
            }
            candidate.total += 1;
            if current.trim() == value.trim() {
                candidate.hits += 1;
                if name.starts_with("tok-") {
                    candidate.tokenizer_hits += 1
                }
            }
        }
        candidates.push(candidate);
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.rank()));
    let reported = candidates.iter().take(4).map(Candidate::json).collect();
    let Some(best) = candidates.first() else {
        return (None, 0., String::new(), reported);
    };
    let same_family = family(&best.model) == family(route.probe_model());
    let decisive = !same_family
        || observed
            .get("template-offset")
            .zip(best.values.get("template-offset"))
            .is_some_and(|(a, b)| usable(a) && usable(b) && a == b);
    let ambiguous = candidates
        .iter()
        .skip(1)
        .any(|c| !same(&best.model, &c.model) && c.rank() == best.rank());
    if best.strong() && best.share() >= 0.75 && decisive && !ambiguous {
        return (
            Some(best.model.clone()),
            best.share(),
            if best.stem == "reference" {
                "reference"
            } else {
                "baseline"
            }
            .into(),
            reported,
        );
    }
    let hits = candidates
        .iter()
        .filter(|c| c.strong() && c.share() >= 0.5)
        .collect::<Vec<_>>();
    let families = hits
        .iter()
        .map(|c| family(&c.model))
        .collect::<std::collections::BTreeSet<_>>();
    if families.len() == 1 && !families.contains(&family(route.probe_model())) {
        return (
            Some(family(&hits[0].model)),
            hits[0].share(),
            "vendor".into(),
            reported,
        );
    }
    (None, 0., String::new(), reported)
}

async fn collect(client: &Client<'_>) -> Result<BTreeMap<String, String>, &'static str> {
    let mut rows = BTreeMap::new();
    let mut baseline = None;
    for (name, text) in TEXTS {
        let a = client.text(text, 1).await?;
        let b = client.text(text, 1).await?;
        if baseline.is_none() {
            baseline = Some((client.text("a", 1).await?, client.text("a", 1).await?));
        }
        let (base, repeat) = baseline.as_ref().unwrap();
        let value = if let Some(r) = [&a, &b, base, repeat].iter().find(|r| !r.ok()) {
            failure(r)
        } else if let (Some(x), Some(y), Some(z), Some(w)) =
            (a.usage(), b.usage(), base.usage(), repeat.usage())
        {
            if x != y || z != w {
                "unstable (multi-host routing)".into()
            } else {
                (x - z).to_string()
            }
        } else {
            "usage not reported".into()
        };
        rows.insert(name.to_owned(), value);
    }
    let longer = client.text("a b c d e f g h", 1).await?;
    let (base, repeat) = baseline.unwrap();
    let offset = if let Some(r) = [&base, &repeat, &longer].iter().find(|r| !r.ok()) {
        failure(r)
    } else if let (Some(a), Some(b), Some(c)) = (base.usage(), repeat.usage(), longer.usage()) {
        if a != b {
            "unstable (multi-host routing)".into()
        } else {
            format!("+{a} (delta {})", c - a)
        }
    } else {
        "usage not reported".into()
    };
    rows.insert("template-offset".into(), offset);
    let temperature = client
        .ask(json!({"messages":[{"role":"user","content":"hi"}],"max_tokens":8,"temperature":2.0}))
        .await?;
    rows.insert(
        "err-temperature".into(),
        if temperature.ok() {
            "accepts 2.0 (ceiling >= 2)".into()
        } else {
            "probe-failed: temperature rejected".into()
        },
    );
    let cap = client.text("hi", 1_000_000_000).await?;
    rows.insert(
        "err-maxtokens".into(),
        if cap.ok() {
            "accepted 10^9 (silently capped)".into()
        } else if cap.body["error"]["metadata"].is_object()
            && !cap.body["error"]["metadata"]["raw"].is_string()
        {
            "router-validated (no upstream signal)".into()
        } else {
            "probe-failed: output limit rejected".into()
        },
    );
    let family = client
        .ask(json!({"messages":[{"role":"user","content":"hi"}],"max_tokens":8,"temperature":2.0}))
        .await?;
    let family = if family.ok() {
        "no upstream error (accepts 2.0)".into()
    } else {
        let e = &family.body["error"];
        let upstream = if let Some(raw) = e["metadata"]["raw"].as_str() {
            serde_json::from_str::<Value>(raw).unwrap_or(Value::Null)
        } else if e["metadata"].is_object() {
            Value::Null
        } else {
            e.clone()
        };
        let e = upstream
            .get("error")
            .filter(|e| e.is_object())
            .unwrap_or(&upstream);
        if upstream.is_null() && family.body["error"]["metadata"].is_object() {
            "router-validated (no upstream signal)".into()
        } else if e.is_object() {
            let mut parts = Vec::new();
            if e["code"].is_number()
                || e["code"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            {
                parts.push("numeric-code".into())
            } else if e["code"].as_str().is_some_and(|s| !s.is_empty()) {
                parts.push("string-code".into())
            }
            if let Some(kind) = e["type"].as_str().filter(|s| {
                s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            }) {
                parts.push(format!("type:{kind}"))
            }
            if !e["param"].is_null() {
                parts.push("param-field".into())
            }
            if parts.is_empty() {
                "message-only".into()
            } else {
                parts.join(" · ")
            }
        } else {
            "opaque-text".into()
        }
    };
    rows.insert("err-code-family".into(), family);
    let stop = client.text("Say only: ok", 400).await?;
    let cut = client.text("Count from 1 to 200.", 6).await?;
    let value = if !stop.ok() && !cut.ok() {
        failure(&stop)
    } else {
        [stop.reason(), cut.reason()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    };
    rows.insert("finish-vocab".into(), value);
    let mut deltas = Vec::new();
    let mut min = usize::MAX;
    let mut state = "logprobs-unsupported";
    for prompt in [
        "The capital city of France is",
        "Water boils at one hundred degrees",
        "One two three four five",
    ] {
        let r=client.ask(json!({"messages":[{"role":"user","content":prompt}],"max_tokens":1,"temperature":0,"logprobs":true,"top_logprobs":10})).await?;
        if !r.ok() {
            state = "probe-failed: logprobs";
            break;
        }
        let Some(values) = r.tops().filter(|v| v.len() >= 5) else {
            break;
        };
        min = min.min(values.len());
        let gaps = values
            .windows(2)
            .take(4)
            .map(|w| w[0] - w[1])
            .collect::<Vec<_>>();
        let denominator = gaps[1] + gaps[2] + gaps[3];
        if denominator > 1e-9 {
            deltas.push(gaps[2] / denominator);
        }
        state = "degenerate-distribution";
    }
    let geometry = if deltas.len() == 3 {
        let mean = deltas.iter().sum::<f64>() / deltas.len() as f64;
        let min_delta = deltas.iter().copied().fold(f64::INFINITY, f64::min);
        let max_delta = deltas.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        format!("δ={mean:.2} · span={:.2} · k={min}", max_delta - min_delta)
    } else {
        state.into()
    };
    rows.insert("lp-geometry".into(), geometry);
    Ok(rows)
}

fn engine() -> Value {
    json!({"name":"modelprint","source":format!("https://github.com/unclecode/modelprint/tree/{MODELPRINT_COMMIT}/fingerprints"),"snapshot":MODELPRINT_GENERATED,"mode":"quick","available":true})
}
fn error(client: &Client<'_>, reason: &str) -> Value {
    json!({"status":"unavailable","target":client.route.probe_model(),"protocol":"openai","surface":"openai/chat","label":null,"verdict":"","score":null,"cause":reason,"detail":match reason {"timeout"=>"The identity probe exceeded its time budget", "invalid_config"=>"This route has no credential or upstream name", "auth_error"=>"The identity endpoint rejected this credential", "rate_limited"=>"The identity endpoint rate-limited this check", "upstream_error"=>"The identity endpoint returned a server error", _=>"The identity probe could not read the route"},"checked_at":checked_at(),"engine":engine(),"detectors":[],"brands":[],"candidates":[],"calls":client.calls.load(Ordering::Relaxed)})
}
async fn measure(client: &Client<'_>) -> Value {
    if client.route.key.is_empty()
        || client.route.image()
        || client.route.video()
        || client.route.audio
    {
        return error(client, "invalid_config");
    }
    if !has_reference(client.route) {
        return super::dubias::run(client.app, client.route, client.sequence).await;
    }
    let observed = match collect(client).await {
        Ok(v) => v,
        Err(reason) => return error(client, reason),
    };
    let (label, confidence, source, candidates) = attribute(&observed, client.route);
    let verdict = match label.as_deref() {
        Some(name) if same(name, client.route.probe_model()) => "passed",
        Some(_) => "failed",
        None => "inconclusive",
    };
    let measured = observed.iter().filter(|(_, v)| usable(v)).count();
    let detectors=observed.iter().map(|(name,value)|json!({"name":name,"status":if usable(value){"pass"}else{"fail"},"score":null,"value":value})).collect::<Vec<_>>();
    let detail = match (&label, verdict) {
        (Some(name), "passed") => format!("The answer features match the reference for {name}. This is evidence about shared serving, not proof of identity"),
        (Some(name), _) => format!("The answer features resemble {name}, rather than the expected model. This is a difference from the recorded reference, not proof of substitution or quality"),
        (None, _) => if measured == 0 {
            "The endpoint returned no usable tokenizer or shape rows; no identity conclusion follows"
        } else {
            "No recorded reference matched closely enough to name the model. No match does not establish substitution or quality"
        }.into(),
    };
    let brands = candidates
        .iter()
        .filter(|c| c["tokenizer_hits"].as_u64().unwrap_or_default() > 0)
        .filter_map(|c| c["model"].as_str())
        .map(family)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .take(8)
        .collect::<Vec<_>>();
    json!({"status":match verdict{"passed"=>"matched","failed"=>"mismatch",_=>"unknown"},"target":client.route.probe_model(),"protocol":"openai","surface":"openai/chat","label":label,"label_confidence":(confidence*1000.).round()/1000.,"label_source":source,"verdict":verdict,"score":if label.is_some() {(confidence*1000.).round()/10.}else{0.},"cause":"","detail":detail,"checked_at":checked_at(),"engine":engine(),"numbers":measured,"detectors":detectors,"brands":brands,"candidates":candidates,"calls":client.calls.load(Ordering::Relaxed)})
}

pub(super) fn has_reference(route: &Route) -> bool {
    let data: Value = serde_json::from_str(BASELINES).expect("bundled model data");
    let direct = route.info.get("reference_fingerprint").is_some();
    direct
        || data.as_array().is_some_and(|rows| {
            rows.iter().any(|r| {
                r["model"]
                    .as_str()
                    .is_some_and(|m| same(m, route.probe_model()))
            })
        })
}

pub(super) async fn run(app: &App, route: &Route, sequence: u64) -> Value {
    let client = Client {
        app,
        route,
        sequence,
        calls: AtomicUsize::new(0),
    };
    let seconds = app
        .settings
        .seconds("YOUNG_ROUTER_DEGRADATION_PROBE_TIMEOUT_SECONDS");
    match timeout(Duration::from_secs_f64(seconds), measure(&client)).await {
        Ok(value) => value,
        Err(_) => error(&client, "timeout"),
    }
}
