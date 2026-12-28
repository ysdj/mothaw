use crate::wire::Wire;
use regex::Regex;
use serde_json::{Value, json};
use std::{collections::HashSet, sync::LazyLock};

pub(super) fn wire(id: &str, kilo: bool) -> Wire {
    static MUSE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^muse[-_]?spark(?:$|[-_:.\s])").unwrap());
    if kilo {
        Wire::Chat
    } else if MUSE.is_match(id.rsplit('/').next().unwrap_or(id)) {
        Wire::Responses
    } else if id == "union-alpha" {
        Wire::Messages
    } else {
        Wire::Chat
    }
}

fn free(id: &str) -> bool {
    static FREE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:^|[-_])free(?:$|[-_.])").unwrap());
    ALWAYS_FREE.contains(&id) || FREE.is_match(id)
}

include!("../generated/free_models.rs");

fn capabilities(id: &str) -> Option<(u64, u64, bool, &'static [&'static str])> {
    static PATTERNS: LazyLock<regex::RegexSet> = LazyLock::new(|| {
        regex::RegexSet::new(FAMILIES.iter().map(|row| row.0)).expect("free model family patterns")
    });
    if let Some(caps) = exact_capabilities(id) {
        return Some(caps);
    }
    let index = PATTERNS.matches(id).into_iter().next()?;
    let (_, context, output, images) = FAMILIES[index];
    Some((context, output, images, &[]))
}
fn positive(fields: &[&Value]) -> Option<u64> {
    fields.iter().find_map(|v| v.as_u64().filter(|n| *n > 0))
}
fn has(values: &Value, key: &str) -> bool {
    values
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == key))
}

pub(super) fn rows(payload: &Value, kilo: bool) -> anyhow::Result<Vec<Value>> {
    static SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\([^()]+\)\s*$").unwrap());
    let list = [payload, &payload["data"], &payload["models"]]
        .into_iter()
        .find_map(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("Missing model list"))?;
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for row in list {
        let raw = if kilo {
            row["id"].as_str()
        } else {
            row["id"]
                .as_str()
                .or_else(|| row["slug"].as_str())
                .or_else(|| row.as_str())
        };
        let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let id = if kilo {
            raw
        } else {
            SUFFIX.find(raw).map_or(raw, |m| raw[..m.start()].trim())
        };
        if (if kilo {
            row["isFree"] != true
        } else {
            !free(id)
        }) || !seen.insert(id)
        {
            continue;
        }
        let caps = if kilo { None } else { capabilities(id) };
        let (mut context, mut output) = if kilo {
            (
                positive(&[
                    &row["context_length"],
                    &row["top_provider"]["context_length"],
                ]),
                positive(&[&row["top_provider"]["max_completion_tokens"]]),
            )
        } else {
            (
                positive(&[
                    &row["limit"]["context"],
                    &row["context_length"],
                    &row["context_window"],
                ]),
                positive(&[
                    &row["limit"]["output"],
                    &row["max_output_tokens"],
                    &row["max_output"],
                    &row["max_completion_tokens"],
                ]),
            )
        };
        if let Some((c, o, _, _)) = caps {
            let adjust = if matches!(id, "deepseek-v4.1-flash-free" | "glm-5.3-flash-free") {
                u64::min
            } else {
                u64::max
            };
            context = Some(adjust(c, context.unwrap_or(c)));
            output = Some(adjust(o, output.unwrap_or(o)));
        }
        let input = [
            &row["modalities"]["input"],
            &row["input_modalities"],
            &row["metadata"]["input_modalities"],
            &row["architecture"]["input_modalities"],
        ]
        .into_iter()
        .find(|v| v.is_array());
        let vision = if MEASURED_VISION.contains(&id) && !kilo {
            caps.is_some_and(|c| c.2)
        } else {
            input.map_or(caps.is_some_and(|c| c.2), |v| {
                static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
                    Regex::new(r"(?i)^image(?:/[a-z0-9][a-z0-9._+-]*)?$").unwrap()
                });
                v.as_array().is_some_and(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|value| IMAGE.is_match(value.trim()))
                })
            })
        };
        let mut model = json!({"id":id,"object":"model","owned_by":"our-free-model","context_window":context.unwrap_or(131072),"max_output_tokens":output.unwrap_or(32768),"supportsImages":vision,"reasoning":row["reasoning"].as_bool().unwrap_or(!id.starts_with("union")&&!id.starts_with("jev"))});
        if let Some(n) = positive(&[&row["max_context_window"]]) {
            model["max_context_window"] = json!(n);
        }
        let mut efforts = Vec::new();
        if kilo {
            if has(&row["supported_parameters"], "reasoning") {
                if !matches!(id, "kilo-auto/free" | "openrouter/free")
                    && !["stepfun/", "liquid/", "thinkingmachines/"]
                        .iter()
                        .any(|prefix| id.starts_with(prefix))
                {
                    efforts.push("disabled");
                }
                efforts.extend(["low", "medium", "high"]);
            }
        } else if let Some((_, _, _, levels)) = caps.filter(|c| !c.3.is_empty()) {
            efforts.extend_from_slice(levels);
        } else if let Some(levels) = [
            &row["supported_reasoning_levels"],
            &row["capabilities"]["reasoning"]["effort"],
            &row["reasoning_efforts"],
        ]
        .into_iter()
        .filter_map(Value::as_array)
        .find(|a| !a.is_empty())
        {
            for value in levels {
                if let Some(v) = value.as_str().or_else(|| value["effort"].as_str())
                    && !efforts.contains(&v)
                    && (crate::model_contexts::REASONING_LEVELS.contains(&v) || v == "disabled")
                {
                    efforts.push(v);
                }
            }
        }
        if !efforts.is_empty() {
            let default = [
                &row["default_reasoning_level"],
                &row["default_reasoning_effort"],
            ]
            .into_iter()
            .filter_map(Value::as_str)
            .find(|v| efforts.contains(v))
            .unwrap_or_else(|| {
                if efforts.contains(&"high") {
                    "high"
                } else {
                    efforts
                        .iter()
                        .copied()
                        .find(|v| *v != "disabled")
                        .unwrap_or(efforts[0])
                }
            });
            model["x_ofm_efforts"] = json!(efforts);
            model["x_ofm_effort_default"] = json!(default);
        }
        if id == "big-pickle" && !kilo {
            model["publicName"] = json!("Big Pickle");
        }
        models.push(model);
    }
    Ok(models)
}

#[test]
fn channels_protocols_and_upstream_limits() {
    let models=rows(&json!({"data":["big-pickle","big-pickle(high)","paid","freeform",{"slug":"glm-5.3-flash-free","context_length":400000},"union-alpha"]}),false).unwrap();
    assert_eq!(models.len(), 3);
    assert_eq!(models[0]["context_window"], 262144);
    assert_eq!(models[1]["context_window"], 200000);
    assert_eq!(wire("union-alpha", false), Wire::Messages);
    assert_eq!(
        wire("muse-spark-1.2-contributor-free", false),
        Wire::Responses
    );
    assert_eq!(
        wire("muse-spark-1.3-contributor-free", false),
        Wire::Responses
    );
    let rows=rows(&json!([{"id":"kilo-auto/free","isFree":true,"supported_parameters":["reasoning"]},{"id":"fake-free","isFree":false}]),true).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["x_ofm_efforts"], json!(["low", "medium", "high"]));
}
