//! Live Dubias fingerprint check for models without a modelprint reference.
//!
//! The scoring implementation and reference bank are the official lmfpd Rust
//! port and npm data release, refreshed by the upstream checker before a build.
//! Only the three official number-sequence challenges are sent. A ranking is
//! evidence from this route's replies; it is not a proof of model identity.
use super::super::*;
use crate::upstream::dubias::{self, Analysis, Decision, Detector, Output};
use std::sync::{Arc, OnceLock};
use tokio::time::timeout;

include!("../../generated/dubias.rs");

const REFERENCE_FILES: [&[u8]; 2] = [
    include_bytes!("../../generated/dubias/unified_bank.json"),
    include_bytes!("../../generated/dubias/shared_detector.bin"),
];

fn detector() -> Result<Arc<Detector>, String> {
    static DETECTOR: OnceLock<Result<Arc<Detector>, String>> = OnceLock::new();
    DETECTOR
        .get_or_init(|| {
            let directory = std::env::temp_dir().join(format!(
                "young-router-dubias-{}",
                DUBIAS_DATA_SHA256
            ));
            std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
            for (name, bytes) in [
                ("unified_bank.json", REFERENCE_FILES[0]),
                ("shared_detector.bin", REFERENCE_FILES[1]),
            ] {
                let destination = directory.join(name);
                let current = std::fs::read(&destination).ok();
                if current.as_deref() != Some(bytes) {
                    let staging = directory.join(format!("{name}.tmp-{}", uuid::Uuid::new_v4().simple()));
                    std::fs::write(&staging, bytes).map_err(|error| error.to_string())?;
                    std::fs::rename(&staging, &destination).map_err(|error| error.to_string())?;
                }
            }
            Detector::load_dir(&directory)
                .map(Arc::new)
                .map_err(|error| error.to_string())
        })
        .clone()
}

fn engine() -> Value {
    json!({
        "name":"dubias",
        "source":format!("https://github.com/Ikaleio/dubias/tree/{}", crate::upstream::version("lmfpd")),
        "data_source":"https://www.npmjs.com/package/lmfpd-data",
        "data_version":DUBIAS_DATA_VERSION,
        "snapshot":DUBIAS_DATA_BUILT_AT,
        "sha256":DUBIAS_DATA_SHA256,
        "mode":"three-number-challenges",
        "available":true,
    })
}

fn failure(route: &Route, sequence: u64, cause: &str, calls: usize) -> Value {
    json!({
        "status":"unavailable",
        "target":route.probe_model(),
        "protocol":"openai",
        "surface":"openai/chat",
        "label":null,
        "verdict":"",
        "score":null,
        "cause":cause,
        "detail":match cause {
            "timeout"=>"The Dubias identity probe exceeded its time budget",
            "invalid_config"=>"This route has no credential, upstream name or text response for the Dubias challenge",
            "auth_error"=>"The identity endpoint rejected this credential",
            "rate_limited"=>"The identity endpoint rate-limited this check",
            "upstream_error"=>"The identity endpoint returned an error for the Dubias challenge",
            "reference"=>"The bundled Dubias reference bank could not be loaded",
            _=>"No valid Dubias comparison could be scored",
        },
        "checked_at":checked_at(),
        "engine":engine(),
        "detectors":[],
        "brands":[],
        "candidates":[],
        "calls":calls,
        "sequence":sequence,
    })
}

async fn challenge(
    app: &App,
    route: &Route,
    sequence: u64,
    prompt: &str,
    wire: Wire,
) -> Result<String, &'static str> {
    if !app
        .core
        .lock()
        .is_ok_and(|core| core.probe_current(&route.id, sequence))
    {
        return Err("cancelled");
    }
    let mut body = match wire {
        Wire::Responses => json!({
            "model":route.probe_model(),
            "input":[{"role":"user","content":prompt}],
            "max_output_tokens":8192,
            "stream":false,
            "store":false,
        }),
        Wire::Messages => json!({
            "model":route.probe_model(),
            "messages":[{"role":"user","content":prompt}],
            "max_tokens":8192,
            "stream":false,
        }),
        _ => json!({
            "model":route.probe_model(),
            "messages":[{"role":"user","content":prompt}],
            "max_tokens":8192,
            "stream":false,
        }),
    };
    // Some relays inspect the model again after rewriting the body.
    body["model"] = route.probe_model().into();
    let response = timeout(
        Duration::from_secs(120),
        request(app, route, wire, &body).await.send(),
    )
    .await
    .map_err(|_| "timeout")?
    .map_err(|_| "upstream_error")?;
    let status = response.status().as_u16();
    match status {
        401 | 403 => return Err("auth_error"),
        429 => return Err("rate_limited"),
        500..=599 => return Err("upstream_error"),
        _ => {}
    }
    let bytes = timeout(Duration::from_secs(120), response.bytes())
        .await
        .map_err(|_| "timeout")?
        .map_err(|_| "upstream_error")?;
    if !(200..300).contains(&status) || bytes.len() > 1024 * 1024 {
        return Err("invalid_response");
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_response")?;
    let content = match wire {
        Wire::Responses => value["output_text"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| {
                value["output"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item["content"].as_array())
                    .flatten()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("")
            }),
        Wire::Messages => value["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => {
            let message = &value["choices"][0]["message"]["content"];
            match message {
                Value::String(text) => text.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part.as_str().or_else(|| part["text"].as_str()))
                    .collect::<Vec<_>>()
                    .join(""),
                _ => String::new(),
            }
        }
    };
    if value["error"].is_object() || content.trim().is_empty() {
        return Err("invalid_response");
    }
    Ok(content)
}

fn result(route: &Route, analysis: &Analysis, calls: usize) -> Value {
    let ranked = matches!(analysis.decision, Decision::Scored | Decision::Partial);
    let expected = route.probe_model();
    let predicted = &analysis.prediction;
    // Dubias is a closed-set ranker. Its leading candidate is evidence, and
    // only a scored, reference-calibrated result can resemble the expected id.
    let verdict = match analysis.decision {
        Decision::Scored | Decision::Partial if predicted == expected => "passed",
        Decision::Scored | Decision::Partial => "inconclusive",
        _ => "inconclusive",
    };
    let (status, label) = if ranked && predicted == expected && analysis.probability_status == dubias::ProbabilityStatus::ReferenceCalibrated {
        ("matched", Some(predicted.clone()))
    } else {
        ("unknown", None)
    };
    let detail = match status {
        "matched" => format!(
            "The answer sequence is closest to {}. This is evidence about the recorded responses, not proof of identity",
            analysis.prediction_name
        ),
        _ => format!(
            "No confident match for the expected model. The closest recorded candidate is {}. This is not evidence of substitution or reduced quality",
            analysis.prediction_name
        ),
    };
    let candidates: Vec<Value> = analysis
        .results
        .iter()
        .take(5)
        .map(|item| json!({
            "model":item.model,
            "display":item.display_name,
            "family":item.family,
            "share":item.probability,
            "hits":Value::Null,
            "total":Value::Null,
        }))
        .collect();
    json!({
        "status":status,
        "target":expected,
        "protocol":"openai",
        "surface":"openai/chat",
        "label":label,
        "label_source":"reference",
        "verdict":verdict,
        "score":analysis.probability.map(|p| (p * 1000.).round() / 10.),
        "cause":"",
        "detail":detail,
        "checked_at":checked_at(),
        "engine":engine(),
        "analysis":analysis,
        "evidence":analysis.evidence,
        "detectors":[],
        "brands":[],
        "candidates":candidates,
        "calls":calls,
    })
}

pub(super) async fn run(app: &App, route: &Route, sequence: u64) -> Value {
    if route.key.is_empty()
        || route.image()
        || route.video()
        || route.audio
        || route.native_gemini
        || route.wire == Wire::Images
    {
        return failure(route, sequence, "invalid_config", 0);
    }
    let Ok(detector) = detector() else {
        return failure(route, sequence, "reference", 0);
    };
    let challenges = match dubias::generate_challenges(3) {
        Ok(challenges) => challenges,
        Err(_) => return failure(route, sequence, "invalid_config", 0),
    };
    let seconds = app
        .settings
        .seconds("YOUNG_ROUTER_DEGRADATION_PROBE_TIMEOUT_SECONDS")
        .max(120.);
    let future = async {
        let mut outputs = Vec::with_capacity(challenges.len());
        let mut calls = 0;
        for item in &challenges {
            calls += 1;
            match challenge(app, route, sequence, &item.prompt, route.wire).await {
                Ok(text) => outputs.push(Output {
                    text,
                    expected_count: item.expected_count,
                }),
                Err(reason) => {
                    return failure(route, sequence, reason, calls);
                }
            }
            if !app
                .core
                .lock()
                .is_ok_and(|core| core.probe_current(&route.id, sequence))
            {
                return failure(route, sequence, "cancelled", calls);
            }
        }
        match detector.analyze(&outputs, true) {
            Ok(analysis) => result(route, &analysis, calls),
            Err(_) => failure(route, sequence, "unscorable", calls),
        }
    };
    match timeout(Duration::from_secs_f64(seconds), future).await {
        Ok(value) => value,
        Err(_) => failure(route, sequence, "timeout", 0),
    }
}
