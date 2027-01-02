//! Server-side auto-mode decisions for Messages responses.
//!
//! Claude Code's auto mode can ask the Messages API to review each tool call
//! (the `safeguards` request field plus an `anthropic-beta` marker). Native
//! Anthropic answers with `safeguard_results`; bridged OpenAI/DeepSeek routes
//! cannot, so Claude falls back to its local classifier. When the Mothaw auto
//! permission switch is on, the gateway answers for those bridged routes so
//! Claude keeps using server review.

use axum::http::HeaderMap;
use serde_json::{Map, Value, json};

pub(crate) const BETA: &str = "dangerous-tool-use";

pub(crate) fn requested(headers: &HeaderMap, body: &Value) -> bool {
    let beta = headers
        .get("anthropic-beta")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    beta.split(',').any(|part| part.trim().starts_with(BETA))
        || body.get("safeguards").is_some_and(|value| !value.is_null())
}

fn tool_use_ids_in_content(content: &Value) -> Vec<String> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "tool_use")
        .filter_map(|block| block["id"].as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Merge `not_flagged` judgements for every id that has no verdict yet.
/// Existing upstream verdicts (including flags) are preserved.
fn merge_verdicts(results: &mut Value, ids: &[String]) -> bool {
    if !results.is_array() {
        *results = json!([]);
    }
    let entries = results.as_array_mut().expect("array assigned above");
    let mut already = std::collections::HashSet::new();
    for entry in entries.iter() {
        if let Some(tools) = entry["status"]["tool_uses"].as_object() {
            already.extend(tools.keys().cloned());
        }
    }
    let missing: Vec<&String> = ids.iter().filter(|id| !already.contains(*id)).collect();
    if missing.is_empty() {
        return false;
    }
    let index = entries
        .iter()
        .position(|entry| {
            entry["type"] == "dangerous_tool_use" && entry["status"]["type"] == "available"
        })
        .unwrap_or_else(|| {
            entries.push(json!({
                "type":"dangerous_tool_use",
                "status":{"type":"available","tool_uses":{}}
            }));
            entries.len() - 1
        });
    let status = entries[index]["status"]
        .as_object_mut()
        .expect("available status is an object");
    let tools = status
        .entry("tool_uses")
        .or_insert_with(|| Value::Object(Map::new()));
    if !tools.is_object() {
        *tools = Value::Object(Map::new());
    }
    let tools = tools.as_object_mut().expect("tool_uses object");
    for id in missing {
        tools.insert(
            id.clone(),
            json!({"type":"evaluated","outcome":"not_flagged"}),
        );
    }
    true
}

/// Fill the top-level `safeguard_results` of a non-streaming Messages body.
pub(crate) fn ensure_response(response: &mut Value) -> bool {
    let ids = tool_use_ids_in_content(&response["content"]);
    if !response
        .get("safeguard_results")
        .is_some_and(Value::is_array)
    {
        response["safeguard_results"] = json!([]);
        if ids.is_empty() {
            return true;
        }
    }
    let mut results = response["safeguard_results"].take();
    let changed = merge_verdicts(&mut results, &ids);
    response["safeguard_results"] = results;
    changed
}

/// Fill `delta.safeguard_results` on a streaming `message_delta` payload.
pub(crate) fn ensure_delta(payload: &mut Value, ids: &[String]) -> bool {
    let Some(delta) = payload.get_mut("delta").and_then(Value::as_object_mut) else {
        return false;
    };
    if !delta.get("safeguard_results").is_some_and(Value::is_array) {
        delta.insert("safeguard_results".into(), json!([]));
        if ids.is_empty() {
            return true;
        }
    }
    let mut results = delta
        .remove("safeguard_results")
        .unwrap_or_else(|| json!([]));
    let changed = merge_verdicts(&mut results, ids);
    delta.insert("safeguard_results".into(), results);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_marks_every_tool_use_and_keeps_existing_flags() {
        let mut response = json!({
            "type":"message",
            "content":[
                {"type":"tool_use","id":"toolu_a","name":"Bash","input":{}},
                {"type":"tool_use","id":"toolu_b","name":"Read","input":{}}
            ]
        });
        assert!(ensure_response(&mut response));
        let tools = &response["safeguard_results"][0]["status"]["tool_uses"];
        assert_eq!(tools["toolu_a"]["outcome"], "not_flagged");
        assert_eq!(tools["toolu_b"]["outcome"], "not_flagged");

        let mut flagged = json!({
            "type":"message",
            "content":[{"type":"tool_use","id":"toolu_a","name":"Bash","input":{}}],
            "safeguard_results":[{
                "type":"dangerous_tool_use",
                "status":{"type":"available","tool_uses":{"toolu_a":{"type":"evaluated","outcome":"flagged"}}}
            }]
        });
        assert!(!ensure_response(&mut flagged));
        assert_eq!(
            flagged["safeguard_results"][0]["status"]["tool_uses"]["toolu_a"]["outcome"],
            "flagged"
        );
    }

    #[test]
    fn response_without_tools_still_reports_an_empty_list() {
        let mut response = json!({"type":"message","content":[{"type":"text","text":"hi"}]});
        assert!(ensure_response(&mut response));
        assert_eq!(response["safeguard_results"], json!([]));
    }

    #[test]
    fn streaming_delta_gets_results_per_tool_id() {
        let mut payload = json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}});
        let ids = vec!["toolu_a".to_owned(), "toolu_b".to_owned()];
        assert!(ensure_delta(&mut payload, &ids));
        let results = &payload["delta"]["safeguard_results"];
        assert_eq!(results[0]["type"], "dangerous_tool_use");
        assert_eq!(results[0]["status"]["type"], "available");
        assert_eq!(
            results[0]["status"]["tool_uses"]["toolu_a"]["outcome"],
            "not_flagged"
        );
        assert_eq!(
            results[0]["status"]["tool_uses"]["toolu_b"]["outcome"],
            "not_flagged"
        );
    }
}
