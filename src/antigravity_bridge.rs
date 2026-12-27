//! Safe projection of Young Router routes into Antigravity's native model file.
//!
//! The desktop-service worker used by the Python application is not shipped
//! in this Rust tree. These helpers preserve user-owned model entries and
//! maintain the native catalog document for a separately installed bridge.
use serde_json::{Value, json};
use std::path::Path;

const OWNER: &str = "youngRouter";
const MODEL_ID: &str = "youngRouterModelId";
const FILE: &str = "custom_models.json";

fn owned(row: &Value) -> bool {
    row[OWNER] == true
        || row[MODEL_ID]
            .as_str()
            .is_some_and(|value| !value.is_empty())
}

pub fn parse(raw: &str) -> Result<(Value, Vec<Value>), &'static str> {
    let value: Value =
        serde_json::from_str(raw).map_err(|_| "custom_models.json is not valid JSON")?;
    let rows = value
        .as_object()
        .ok_or("custom_models.json must be a JSON object")?
        .get("models")
        .and_then(Value::as_array)
        .filter(|rows| rows.iter().all(Value::is_object))
        .ok_or("custom_models.json must have a models array of objects")?
        .clone();
    Ok((value, rows))
}

pub fn project(listing: &Value, base_url: &str, api_key: &str) -> Vec<Value> {
    let endpoint = format!(
        "{}/v1/chat/completions",
        base_url.trim_end_matches('/').trim_end_matches("/v1")
    );
    let mut result = Vec::new();
    let mut used = std::collections::HashSet::new();
    for entry in listing["list"].as_array().into_iter().flatten() {
        let Some(id) = entry["modelId"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        let slug = id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>();
        let base = format!(
            "models/young-router-{}",
            slug.split('-')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("-")
        );
        let mut name = base.clone();
        let mut suffix = 2;
        while !used.insert(name.clone()) {
            name = format!("{base}-{suffix}");
            suffix += 1;
        }
        let (external_model, effort) = id
            .rsplit_once(':')
            .filter(|(_, effort)| matches!(*effort, "low" | "medium" | "high" | "xhigh" | "max"))
            .map_or((id, None), |(model, effort)| (model, Some(effort)));
        let mut row = json!({
            "name": name,
            "displayName": entry["displayName"].as_str().unwrap_or(id),
            "description": "Young Router route served through the Antigravity native catalog bridge.",
            "provider": "custom",
            "apiFormat": "openai",
            "apiUrl": endpoint,
            "apiKey": api_key,
            "externalModelName": external_model,
            "enabled": true,
            "youngRouter": true,
            "youngRouterModelId": id,
            "compactionThresholdPercent": 80
        });
        if let Some(effort) = effort {
            row["reasoningEffort"] = effort.into();
            row["effortGroup"] = external_model.into();
        }
        for (source, target) in [
            ("maxTokens", "contextWindow"),
            ("maxOutputTokens", "maxOutputTokens"),
        ] {
            if let Some(value) = entry[source].as_u64().filter(|value| *value > 0) {
                row[target] = value.into();
            }
        }
        if entry["supportsImages"] == true {
            row["supportsVision"] = true.into();
        }
        if entry["supportsThinking"] == true {
            row["supportsThinking"] = true.into();
        }
        result.push(row);
    }
    result
}

pub fn write(path: &Path, entries: &[Value]) -> Result<usize, String> {
    let (document, current) = match std::fs::read_to_string(path) {
        Ok(raw) => parse(&raw).map_err(str::to_owned)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (json!({}), Vec::new()),
        Err(_) => return Err("custom_models.json could not be read".into()),
    };
    let kept = current
        .iter()
        .filter(|row| !owned(row))
        .cloned()
        .collect::<Vec<_>>();
    let previous = current
        .iter()
        .filter(|row| owned(row))
        .map(|row| (row["name"].as_str().unwrap_or("").to_owned(), row))
        .collect::<std::collections::HashMap<_, _>>();
    let mut projected = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut row = entry.clone();
        if let Some(old) = previous.get(row["name"].as_str().unwrap_or(""))
            && old["apiUrl"] == row["apiUrl"]
            && old["externalModelName"] == row["externalModelName"]
        {
            for key in ["apiKey", "encrypted", "customHeaders", "encryptedHeaders"] {
                if !old[key].is_null() {
                    row[key] = old[key].clone();
                }
            }
        }
        projected.push(row);
    }
    let mut result = document.clone();
    result["models"] = Value::Array(kept.into_iter().chain(projected).collect());
    if result == document {
        return Ok(entries.len());
    }
    let serialized = serde_json::to_string_pretty(&result)
        .map_err(|_| "custom_models.json could not be serialized")?;
    crate::config::save(path, &serialized)
        .map_err(|_| "custom_models.json could not be written".to_owned())?;
    Ok(entries.len())
}

pub fn remove(path: &Path) -> Result<usize, String> {
    let (mut document, current) = match std::fs::read_to_string(path) {
        Ok(raw) => parse(&raw).map_err(str::to_owned)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(_) => return Err("custom_models.json could not be read".into()),
    };
    let kept = current
        .iter()
        .filter(|row| !owned(row))
        .cloned()
        .collect::<Vec<_>>();
    let removed = current.len() - kept.len();
    if removed == 0 {
        return Ok(0);
    }
    let marker = path
        .parent()
        .unwrap_or(Path::new("."))
        .join("native_catalog.on");
    let _ = std::fs::remove_file(marker);
    document["models"] = Value::Array(kept);
    if document.as_object().is_some_and(|object| {
        object.len() == 1
            && object.contains_key("models")
            && document["models"].as_array().is_some_and(Vec::is_empty)
    }) {
        let _ = std::fs::remove_file(path);
    } else {
        let serialized = serde_json::to_string_pretty(&document)
            .map_err(|_| "custom_models.json could not be serialized")?;
        crate::config::save(path, &serialized)
            .map_err(|_| "custom_models.json could not be written".to_owned())?;
    }
    Ok(removed)
}

pub fn data_path(home: &Path) -> std::path::PathBuf {
    home.join(".gemini/antigravity").join(FILE)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn projects_models_and_preserves_unowned_rows_and_encrypted_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = data_path(dir.path());
        let listing = json!({"list":[{"modelId":"gpt-test:high","displayName":"GPT test","maxTokens":64000,"maxOutputTokens":8000,"supportsImages":true,"supportsThinking":true}]});
        let rows = project(&listing, "http://127.0.0.1:12390/v1", "sk-test");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["apiUrl"],
            "http://127.0.0.1:12390/v1/chat/completions"
        );
        assert_eq!(rows[0]["externalModelName"], "gpt-test");
        assert_eq!(rows[0]["reasoningEffort"], "high");
        assert_eq!(rows[0]["compactionThresholdPercent"], 80);
        crate::config::save(
            &path,
            &json!({"other":7,"models":[{"name":"models/user","apiKey":"user-key"}]}).to_string(),
        )
        .unwrap();
        write(&path, &rows).unwrap();
        let mut old = rows[0].clone();
        old["apiKey"] = "encrypted-value".into();
        old["encrypted"] = true.into();
        crate::config::save(
            &path,
            &json!({"other":7,"models":[{"name":"models/user","apiKey":"user-key"},old]})
                .to_string(),
        )
        .unwrap();
        write(&path, &rows).unwrap();
        let (doc, models) = parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["other"], 7);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["name"], "models/user");
        assert_eq!(models[1]["apiKey"], "encrypted-value");
        assert_eq!(remove(&path).unwrap(), 1);
        let (_, models) = parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["name"], "models/user");
    }
}
