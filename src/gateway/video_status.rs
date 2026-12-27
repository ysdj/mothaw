//! Normalize OpenAI-compatible video status payloads.

use serde_json::Value;

/// Coerce a numeric `seconds` in a video status payload to its string form.
///
/// Relays commonly return `seconds` as a JSON number while the OpenAI video
/// object declares the field as a string. Only a JSON number (never a
/// boolean, string or null) is coerced; every other payload is unchanged.
/// Returns whether the payload was modified.
pub(super) fn normalize(payload: &mut Value) -> bool {
    let Some(object) = payload.as_object() else {
        return false;
    };
    let Some(seconds) = object.get("seconds") else {
        return false;
    };
    if matches!(seconds, Value::Bool(_)) || !seconds.is_number() {
        return false;
    }
    let text = seconds.to_string();
    payload
        .as_object_mut()
        .unwrap()
        .insert("seconds".into(), Value::String(text));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn normalized(value: Value) -> Value {
        let mut value = value;
        normalize(&mut value);
        value
    }

    #[test]
    fn numeric_seconds_are_stringified_and_others_are_unchanged() {
        assert_eq!(normalized(json!({"seconds": 4}))["seconds"], "4");
        assert_eq!(normalized(json!({"seconds": 4.5}))["seconds"], "4.5");
        assert_eq!(normalized(json!({"seconds": 4.0}))["seconds"], "4.0");
        assert_eq!(normalized(json!({"seconds": "5"}))["seconds"], "5");
        assert_eq!(normalized(json!({"seconds": null}))["seconds"], Value::Null);
        assert_eq!(normalized(json!({"seconds": true}))["seconds"], true);
        assert_eq!(normalized(json!({"seconds": false}))["seconds"], false);
        assert_eq!(normalized(json!({"seconds": [4]})), json!({"seconds": [4]}));
    }

    #[test]
    fn non_dict_or_missing_seconds_is_untouched() {
        for value in [json!(null), json!(4), json!("text"), json!([4]), json!({})] {
            let mut value = value;
            assert!(!normalize(&mut value));
        }
        let mut payload = json!({"id": "task_1", "seconds": 4, "status": "in_progress"});
        assert!(normalize(&mut payload));
        assert_eq!(
            payload,
            json!({"id": "task_1", "seconds": "4", "status": "in_progress"})
        );
    }
}
