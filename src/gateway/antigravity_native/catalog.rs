//! The native picker and generation resolve the same projection of owned models.
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
const LEVELS: [(&str, &str); 5] = [
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
];

pub(super) struct Catalog {
    pub value: Value,
    pub models: Vec<Value>,
    pub routes: HashMap<String, String>,
}
fn slug(name: &str) -> String {
    let slug = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    if slug.is_empty() {
        "model".into()
    } else {
        slug
    }
}
fn entry(row: &Value, index: u64) -> Value {
    let context = row["contextWindow"].as_u64().unwrap_or(128000);
    let output = row["maxOutputTokens"].as_u64().unwrap_or(8192);
    let mime: serde_json::Map<_, _> = [
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "text/plain",
        "text/markdown",
        "text/html",
        "text/css",
        "text/xml",
        "text/csv",
        "application/json",
        "application/pdf",
        "application/x-javascript",
        "application/x-typescript",
        "application/x-python-code",
        "application/x-ipynb+json",
    ]
    .into_iter()
    .map(|k| (k.into(), Value::Bool(true)))
    .collect();
    let mut result = json!({"displayName":row["displayName"],"supportsImages":row["supportsVision"]!=false,"supportsThinking":row["supportsThinking"]!=false,"supportsVideo":false,"supportedMimeTypes":mime,"recommended":true,"quotaInfo":{"remainingFraction":1},"maxTokens":context,"maxOutputTokens":output,"tokenizerType":"LLAMA_WITH_SPECIAL","model":format!("MODEL_PLACEHOLDER_M{index}"),"apiProvider":"API_PROVIDER_GOOGLE_GEMINI","modelProvider":"MODEL_PROVIDER_GOOGLE"});
    let limit = context.saturating_sub(output);
    let percent = row["compactionThresholdPercent"]
        .as_u64()
        .filter(|v| (1..100).contains(v));
    let threshold = percent
        .map(|v| limit.saturating_mul(v) / 100)
        .unwrap_or(50000);
    if limit > threshold {
        let mut checkpoint = json!({"tokenThreshold":threshold});
        if percent.is_some() {
            checkpoint["maxTokenLimit"] = limit.into();
        }
        result["modelExperiments"] = json!({"experiments":{"CASCADE_USE_EXPERIMENT_CHECKPOINTER":{"stringValue":checkpoint.to_string()}}});
    }
    result
}

pub(super) fn build(rows: &[Value], identity: &Value) -> Catalog {
    let mut names = rows
        .iter()
        .filter(|row| row["youngRouter"] == true && row["enabled"] != false)
        .filter_map(|row| {
            Some((
                row["name"].as_str()?,
                row["youngRouterModelId"].as_str()?,
                row,
            ))
        })
        .collect::<Vec<_>>();
    names.sort_by_key(|row| row.0);
    let mut used = HashSet::new();
    let mut saved = HashMap::new();
    if identity["version"] == 1 {
        used.extend(
            identity["reserved"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_u64),
        );
        for (name, _, _) in &names {
            if let Some(n) = identity["assignments"][*name]
                .as_u64()
                .filter(|n| *n < 651 && used.insert(*n))
            {
                saved.insert(*name, n);
            }
        }
    }
    let mut free = (100..651).chain(0..100).filter(|n| !used.contains(n));
    let mut routes = HashMap::new();
    let mut models = Vec::new();
    let mut entries = json!({});
    let mut groups = json!({});
    let mut ids = Vec::new();
    let mut families = HashMap::new();
    for (name, public, row) in names {
        let Some(index) = saved.get(name).copied().or_else(|| free.next()) else {
            continue;
        };
        let family = row["effortGroup"]
            .as_str()
            .or_else(|| row["externalModelName"].as_str())
            .unwrap_or(public);
        let level = row["reasoningEffort"].as_str();
        let base = format!("custom-{}", slug(family));
        let mut group = base.clone();
        let mut rank = 1;
        while families.get(&group).is_some_and(|old| *old != family) {
            rank += 1;
            group = format!("{base}-{rank}");
        }
        families.insert(group.clone(), family);
        let id = level.map_or_else(|| group.clone(), |l| format!("{group}-{l}"));
        let item = entry(row, index);
        for alias in [&id, name, item["model"].as_str().unwrap()] {
            routes.insert(alias.to_owned(), public.to_owned());
        }
        models.push(json!({"name":name,"displayName":item["displayName"],"inputTokenLimit":item["maxTokens"],"outputTokenLimit":item["maxOutputTokens"]}));
        entries[&id] = item;
        ids.push(id);
        groups[&group] = json!({"displayName":family});
    }
    for (key, group) in groups.as_object_mut().unwrap() {
        let levels: Vec<_> = LEVELS
            .iter()
            .filter(|(l, _)| !entries[format!("{key}-{l}")].is_null())
            .map(|(l, label)| json!({"thinkingSuffix":l,"thinkingDisplayName":label}))
            .collect();
        if let Some(last) = levels.last() {
            group["defaultThinkingSuffix"] = if levels.iter().any(|v| v["thinkingSuffix"] == "high")
            {
                "high".into()
            } else {
                last["thinkingSuffix"].clone()
            };
        }
        group["supportedThinkingLevels"] = levels.into();
    }
    Catalog {
        value: json!({"models":entries,"groupedModels":groups,"agentModelSorts":[{"displayName":"Custom models","groups":[{"displayName":"Custom models","modelIds":ids}]}]}),
        models,
        routes,
    }
}

pub(super) fn merge(local: &mut Value, remote: &Value) {
    for key in ["models", "groupedModels"] {
        if let Some(entries) = remote[key].as_object() {
            for (name, item) in entries {
                local[key]
                    .as_object_mut()
                    .unwrap()
                    .entry(name)
                    .or_insert_with(|| item.clone());
            }
        }
    }
    if let Some(sorts) = remote["agentModelSorts"]
        .as_array()
        .filter(|v| !v.is_empty())
    {
        let mut combined = sorts.clone();
        if let Some(ids) = combined[0]["groups"][0]["modelIds"].as_array_mut() {
            for id in local["agentModelSorts"][0]["groups"][0]["modelIds"]
                .as_array()
                .unwrap()
            {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
        } else {
            combined.extend(local["agentModelSorts"].as_array().unwrap().iter().cloned());
        }
        local["agentModelSorts"] = combined.into();
    }
}

#[test]
fn stable_identities_and_native_models_share_the_picker() {
    let rows = crate::antigravity_bridge::project(
        &json!({"list":[{"modelId":"Case.A:high"},{"modelId":"case-a:high"}]}),
        "",
        "",
    );
    let mut local = build(
        &rows,
        &json!({"version":1,"reserved":[100],"assignments":{"models/young-router-case-a-high":52}}),
    );
    assert_eq!(local.routes["MODEL_PLACEHOLDER_M52"], "Case.A:high");
    assert_eq!(local.routes["MODEL_PLACEHOLDER_M101"], "case-a:high");
    merge(
        &mut local.value,
        &json!({"models":{"remote":{},"custom-case-a-high":{}},"agentModelSorts":[{"groups":[{"modelIds":["remote","custom-case-a-high"]}]}]}),
    );
    assert_eq!(
        local.value["agentModelSorts"][0]["groups"][0]["modelIds"],
        json!(["remote", "custom-case-a-high", "custom-case-a-2-high"])
    );
    assert_eq!(
        local.value["models"]["custom-case-a-high"]["model"],
        "MODEL_PLACEHOLDER_M52"
    );
}
