//! Rust scoring implementation from Dubias (MIT), pinned and refreshed by the release sync.
//! Upstream: https://github.com/Ikaleio/dubias/tree/main/sdk/rust
//! Reference data: https://www.npmjs.com/package/lmfpd-data
mod analysis;
mod challenge;
mod codec;
mod data;
mod error;
mod features;
mod numeric;
mod ranker;
mod replay;
mod rerank;

use serde::{Deserialize, Serialize};

pub use challenge::generate_challenges;
pub use error::Error;
pub use replay::Replay;

/// One model reply and the number count its challenge asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    pub text: String,
    pub expected_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenge {
    pub id: String,
    pub expected_count: u64,
    pub prompt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Scored,
    Partial,
    Unscorable,
    NotModel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbabilityStatus {
    Unavailable,
    ReferenceCalibrated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalysisResult {
    pub model: String,
    pub display_name: String,
    pub family: String,
    pub family_name: String,
    pub score: f64,
    pub probability: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Calibration {
    pub method: String,
    pub run: String,
    pub tau: f64,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub index: usize,
    pub parsed_numbers: usize,
    pub minimum_numbers: u64,
    pub accepted: bool,
    pub raw_out_of_range_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sequence {
    pub autocorrelation: f64,
    pub small_step_share: f64,
    pub model_like: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelVersion {
    pub base_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub insufficient: bool,
    pub label: String,
    pub reason: String,
    pub threshold: Option<f64>,
    pub method: String,
}

/// Closed-set evidence from the three generated number-sequence answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    pub decision: Decision,
    pub prediction: String,
    pub prediction_name: String,
    pub family_prediction: String,
    pub family_prediction_name: String,
    pub results: Vec<AnalysisResult>,
    pub ranking_score: Option<f64>,
    /// Probability among the reference models; never an absolute identity probability.
    pub probability: Option<f64>,
    pub probability_status: ProbabilityStatus,
    pub probability_scope: Option<String>,
    pub calibration: Option<Calibration>,
    pub replay: Option<Replay>,
    pub used_outputs: usize,
    pub diagnostics: Vec<Diagnostic>,
    pub sequence: Option<Sequence>,
    pub method: String,
    pub model_version: ModelVersion,
    pub evidence: Evidence,
}

pub struct Detector {
    data: data::ReferenceData,
}

impl Detector {
    pub fn load_bytes(bank: &[u8], detector: &[u8]) -> Result<Self, Error> {
        Ok(Self {
            data: data::decode(bank, detector)?,
        })
    }

    pub fn analyze(&self, outputs: &[Output], strict: bool) -> Result<Analysis, Error> {
        analysis::analyze_outputs(outputs, &self.data, strict)
    }
}

#[cfg(test)]
mod conformance {
    use super::*;

    /// The official Rust SDK's conformance cases, generated from the same
    /// npm data snapshot embedded above. Compare every analysis field.
    #[test]
    fn official_analyze_cases_match_reference_results() {
        let fixture: serde_json::Value =
            serde_json::from_slice(include_bytes!("dubias/analyze-conformance.json")).unwrap();
        assert_eq!(fixture["data"]["built_at"], "2026-12-30T05:56:00.421Z");
        let detector = Detector::load_bytes(
            include_bytes!("generated/dubias/unified_bank.json"),
            include_bytes!("generated/dubias/shared_detector.bin"),
        )
        .unwrap();
        let cases = fixture["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 21);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let outputs: Vec<Output> = serde_json::from_value(case["outputs"].clone()).unwrap();
            let actual = detector
                .analyze(&outputs, case["strict"].as_bool().unwrap())
                .unwrap();
            let actual = serde_json::to_value(actual).unwrap();
            compare(name, ".", &actual, &case["expected"]);
        }
    }

    fn compare(case: &str, path: &str, actual: &serde_json::Value, expected: &serde_json::Value) {
        use serde_json::Value;
        match (actual, expected) {
            (Value::Number(a), Value::Number(e)) => {
                let (Some(a), Some(e)) = (a.as_f64(), e.as_f64()) else {
                    panic!("{case} {path}: non-float number {a} != {e}");
                };
                assert!(
                    (a - e).abs() <= 1e-9 * (1.0 + a.abs().max(e.abs())),
                    "{case} {path}: {a} != {e}"
                );
            }
            (Value::Array(a), Value::Array(e)) => {
                assert_eq!(a.len(), e.len(), "{case} {path}: array length");
                for (i, (a, e)) in a.iter().zip(e).enumerate() {
                    compare(case, &format!("{path}[{i}]"), a, e);
                }
            }
            (Value::Object(a), Value::Object(e)) => {
                assert_eq!(
                    a.len(),
                    e.len(),
                    "{case} {path}: object keys {:?} != {:?}",
                    a.keys().collect::<Vec<_>>(),
                    e.keys().collect::<Vec<_>>()
                );
                for (key, e) in e {
                    compare(case, &format!("{path}.{key}"), a.get(key).unwrap(), e);
                }
            }
            _ => assert_eq!(actual, expected, "{case} {path}"),
        }
    }
}
