use super::{
    BASE_CROSS, BASE_DIFFERENT, BASE_SELF, FLOOR, MATCH, MISMATCH, SAMPLES, SPLIT_MIN, SPLIT_WARN,
    Sample,
    battery::{Answer, Cell, normalize},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

type Counts = BTreeMap<String, u64>;
fn total(c: &Counts) -> f64 {
    c.values().map(|n| *n as f64).sum()
}
fn distance(a: &Counts, b: &Counts, min: usize) -> Option<f64> {
    let (ta, tb) = (total(a), total(b));
    if ta < min as f64 || tb < min as f64 {
        return None;
    }
    let kl = |x: f64, m: f64| if x > 0. { x * (x / m).log2() } else { 0. };
    let score = a
        .keys()
        .chain(b.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|key| {
            let p = a.get(key).copied().unwrap_or_default() as f64 / ta;
            let q = b.get(key).copied().unwrap_or_default() as f64 / tb;
            let m = (p + q) * 0.5;
            (kl(p, m) + kl(q, m)) * 0.5
        })
        .sum::<f64>();
    Some(score.clamp(0., 1.))
}
pub(super) fn mean(v: &[f64]) -> Option<f64> {
    (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
}
#[derive(Default)]
pub(super) struct Distribution {
    counts: Counts,
    halves: [Counts; 2],
    pub errors: usize,
    invalid: usize,
    refusal: usize,
    empty: usize,
    latency: Vec<f64>,
    tokens: Vec<f64>,
    reasoning: Vec<f64>,
}
impl Distribution {
    pub fn record(&mut self, cell: &Cell, sample: Sample, index: usize) {
        self.latency.push(sample.ms);
        self.tokens.extend(sample.tokens);
        self.reasoning.extend(sample.reasoning);
        match normalize(&sample.text, cell.domain) {
            Answer::Valid(value) => {
                *self.counts.entry(value.clone()).or_default() += 1;
                *self.halves[index % 2].entry(value).or_default() += 1;
            }
            Answer::Invalid => self.invalid += 1,
            Answer::Refusal => self.refusal += 1,
            Answer::Empty => self.empty += 1,
        }
    }
    pub fn split(&self) -> Option<f64> {
        distance(&self.halves[0], &self.halves[1], SPLIT_MIN)
    }
    pub fn compare(&self, baseline: &Value) -> Option<f64> {
        if baseline["validCount"].as_u64()? < SAMPLES as u64 {
            return None;
        }
        let counts: Counts = serde_json::from_value(baseline["counts"].clone()).ok()?;
        distance(&counts, &self.counts, SAMPLES)
    }
    pub fn usable(&self) -> bool {
        total(&self.counts) >= SAMPLES as f64
    }
    pub fn json(&mut self, cell: &Cell) -> Value {
        self.latency.sort_by(f64::total_cmp);
        let n = self.latency.len();
        let median = (n > 0).then(|| (self.latency[n / 2] + self.latency[(n - 1) / 2]) / 2.);
        let valid = self.counts.values().sum::<u64>();
        let entropy = self
            .counts
            .values()
            .map(|v| {
                let p = *v as f64 / valid as f64;
                -p * p.log2()
            })
            .sum::<f64>();
        json!({"cellId":cell.id,"counts":self.counts,"validCount":valid,"invalidCount":self.invalid,"errorCount":self.errors,"emptyCount":self.empty,"refusalCount":self.refusal,"totalCount":self.errors+n,"entropyBits":entropy,"normalizedEntropy":(entropy/cell.domain_size().log2()).min(1.),"medianLatencyMs":median,"meanCompletionTokens":mean(&self.tokens),"meanReasoningTokens":mean(&self.reasoning)})
    }
}

pub(super) fn consistency(split: Option<f64>) -> Option<bool> {
    split.map(|n| n <= SPLIT_WARN)
}
pub(super) fn compare(scores: &[f64]) -> Value {
    let jsd = mean(scores);
    let verdict = match jsd {
        Some(x) if scores.len() >= FLOOR => {
            if x <= MATCH {
                "match"
            } else if x <= MISMATCH {
                "uncertain"
            } else {
                "mismatch"
            }
        }
        _ => "insufficient",
    };
    json!({"status":"measured","verdict":verdict,"mean_jsd":jsd,"comparable_cells":scores.len(),"thresholds":{"match":MATCH,"mismatch":MISMATCH},"baselines":{"sameModelSelf":BASE_SELF,"sameModelCrossProvider":BASE_CROSS,"differentModel":BASE_DIFFERENT}})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bit_distance_and_inclusive_boundaries() {
        let a = Counts::from([("42".into(), 10)]);
        let b = Counts::from([("7".into(), 10)]);
        let mixed = Counts::from([("7".into(), 5), ("42".into(), 5)]);
        assert_eq!(distance(&a, &b, 10), Some(1.));
        assert_eq!(distance(&a, &mixed, 11), None);
        assert!((distance(&a, &mixed, 10).unwrap() - 0.31127812445913283).abs() < 1e-10);
        assert_eq!(compare(&[0.; 3])["verdict"], "insufficient");
        assert_eq!(compare(&[0.25; 4])["verdict"], "match");
        assert_eq!(compare(&[0.35; 4])["verdict"], "uncertain");
        assert_eq!(compare(&[0.3501; 4])["verdict"], "mismatch");
    }
}
