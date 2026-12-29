const CAP: usize = 16;
const POST_CAP: usize = 1024;
const MATCH: f64 = 0.25;
const MISMATCH: f64 = 0.35;
const FLOOR: usize = 4;
const SPLIT_MIN: usize = 5;
const SPLIT_WARN: f64 = 0.25;
const SAMPLES: usize = 10;
const BASE_SELF: f64 = 0.14;
const BASE_CROSS: f64 = 0.227;
const BASE_DIFFERENT: f64 = 0.463;
fn verdict(jsd:Option<f64>,cells:usize)->&'static str {
    if jsd.is_none() || cells < FLOOR {return "insufficient";}
    if jsd.is_some_and(|x|x <= MATCH) {return "match";}
    if jsd.is_some_and(|x|x <= MISMATCH) {return "uncertain";}
    "mismatch"
}
