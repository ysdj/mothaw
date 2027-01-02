use super::{
    BASE_CROSS, BASE_DIFFERENT, BASE_SELF, MATCH, MISMATCH, SAMPLES, SPLIT_MIN, SPLIT_WARN, Sample,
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
    pub fn complete(&self) -> bool {
        self.errors == 0
            && self.invalid == 0
            && self.refusal == 0
            && self.empty == 0
            && self.counts.values().sum::<u64>() == SAMPLES as u64
            && total(&self.halves[0]) == (SAMPLES / 2) as f64
            && total(&self.halves[1]) == (SAMPLES - SAMPLES / 2) as f64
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
        let split = self.split();
        let self_consistent = split.is_some_and(|value| value <= SPLIT_WARN);
        json!({"cellId":cell.id,"counts":self.counts,"validCount":valid,"invalidCount":self.invalid,"errorCount":self.errors,"emptyCount":self.empty,"refusalCount":self.refusal,"totalCount":self.errors+n,"entropyBits":entropy,"normalizedEntropy":(entropy/cell.domain_size().log2()).min(1.),"medianLatencyMs":median,"meanCompletionTokens":mean(&self.tokens),"meanReasoningTokens":mean(&self.reasoning),"splitHalfJsd":split,"selfConsistent":self_consistent,"complete":self.errors+n==SAMPLES&&self.invalid==0&&self.refusal==0&&self.empty==0})
    }
}

pub(super) fn consistency(splits: &[f64], cells: usize, complete: bool) -> Option<bool> {
    (complete && cells == super::CELLS.len() && splits.len() == cells)
        .then(|| mean(splits).is_some_and(|n| n <= SPLIT_WARN))
}
pub(super) fn stored_consistency(baseline: &Value) -> Option<bool> {
    let samples = baseline["samplesPerCell"].as_u64()?;
    if samples != SAMPLES as u64 || baseline["protocol"] != super::PROTOCOL {
        return None;
    }
    let cells = baseline["cells"].as_object()?;
    if cells.len() != super::CELLS.len() {
        return None;
    }
    let mut splits = Vec::with_capacity(cells.len());
    for cell in &super::CELLS {
        let entry = cells.get(cell.id)?;
        if entry["cellId"] != cell.id
            || entry["complete"] != true
            || entry["selfConsistent"] != true
            || entry["samplesPerCell"]
                .as_u64()
                .is_some_and(|value| value != samples)
        {
            return None;
        }
        let counts = entry["counts"].as_object()?;
        let valid: u64 = counts.values().map(Value::as_u64).sum::<Option<_>>()?;
        if valid != samples || entry["validCount"].as_u64() != Some(valid) {
            return None;
        }
        if entry["totalCount"].as_u64() != Some(samples) {
            return None;
        }
        let split = entry["splitHalfJsd"].as_f64()?;
        if !split.is_finite() || !(0. ..=1.).contains(&split) || split > SPLIT_WARN {
            return None;
        }
        splits.push(split);
    }
    consistency(&splits, cells.len(), true)
}
pub(super) fn compare(
    scores: &[f64],
    consistent: Option<bool>,
    baseline_consistent: Option<bool>,
    protocol_mismatch: bool,
) -> Value {
    let jsd = mean(scores);
    let measured = super::verdict(jsd, scores.len());
    let verdict = match measured {
        "insufficient" => measured,
        _ if consistent == Some(true)
            && (baseline_consistent == Some(true) || baseline_consistent.is_none())
            && !protocol_mismatch =>
        {
            measured
        }
        _ => "uncertain",
    };
    json!({"status":"measured","verdict":verdict,"mean_jsd":jsd,"comparable_cells":scores.len(),"self_consistent":consistent,"baseline_consistent":baseline_consistent,"protocol_mismatch":protocol_mismatch,"thresholds":{"match":MATCH,"mismatch":MISMATCH},"baselines":{"sameModelSelf":BASE_SELF,"sameModelCrossProvider":BASE_CROSS,"differentModel":BASE_DIFFERENT}})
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
        assert_eq!(
            compare(&[0.; 3], Some(true), Some(true), false)["verdict"],
            "insufficient"
        );
        assert_eq!(
            compare(&[0.25; 4], Some(true), Some(true), false)["verdict"],
            "match"
        );
        assert_eq!(
            compare(&[0.35; 4], Some(true), Some(true), false)["verdict"],
            "uncertain"
        );
        assert_eq!(
            compare(&[0.3501; 4], Some(true), Some(true), false)["verdict"],
            "mismatch"
        );
        assert_eq!(
            compare(&[0.3501; 8], Some(false), Some(true), false)["verdict"],
            "uncertain"
        );
        assert_eq!(
            compare(&[0.3501; 8], Some(true), None, false)["verdict"],
            "mismatch"
        );
        assert_eq!(
            compare(&[0.3501; 8], Some(true), Some(true), true)["verdict"],
            "uncertain"
        );
    }
    #[test]
    fn baseline_without_both_halves_is_not_comparable() {
        let mut entry = json!({
            "cellId":"random-number-1-100:en", "complete":true, "selfConsistent":true,
            "counts":{"42":10}, "validCount":10, "totalCount":10, "splitHalfJsd":0.0
        });
        let mut baseline = json!({"protocol":"one-token/v1","samplesPerCell":10,"cells":{}});
        for cell in &super::super::battery::CELLS {
            entry["cellId"] = json!(cell.id);
            baseline["cells"][cell.id] = entry.clone();
        }
        assert_eq!(stored_consistency(&baseline), Some(true));
        baseline["samplesPerCell"] = json!(4);
        assert_eq!(stored_consistency(&baseline), None);
    }
}
