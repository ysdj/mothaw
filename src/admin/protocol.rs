use serde_json::Value;
use std::sync::OnceLock;

pub(super) const METHODS: &[&str] = &[
    "snapshot",
    "staged",
    "disk_state",
    "logs",
    "editor",
    "files",
    "dispatch",
    "subscribe",
    "validate",
    "apply",
    "reload",
    "probe",
    "export",
    "import_preview",
    "import",
    "web_launch_url",
];

const DOMAINS: &[&str] = &[
    "providers_models",
    "codex",
    "claude",
    "antigravity",
    "clients",
    "runtime",
    "webdav",
    "logs",
    "language",
    "relay_accounts",
];
const EDITOR_DOMAINS: &[&str] = &["codex", "claude", "antigravity", "clients", "webdav"];
const DOCUMENTS: &[&str] = &[
    "config",
    "auth",
    "settings",
    "desktop",
    "developer",
    "custom_models",
    "pi_settings",
    "pi_models",
    "pi_auth",
    "dsh_settings",
    "dsh_desktop_settings",
    "opencode_config",
    "opencode_auth",
    "codex_agents",
    "disabled_models",
    "relay_accounts",
];
const LOG_TABS: &[&str] = &[
    "requests",
    "service",
    "actions",
    "route-trace",
    "recovery",
    "online-usage",
    "scheduled-tasks",
];
const PROBE_DOMAINS: &[&str] = &["providers_models", "webdav"];
const PROBE_KINDS: &[&str] = &[
    "reachability",
    "identity",
    "precision",
    "speed",
    "context",
    "full",
];
const TOPICS: &[&str] = &["snapshot", "patch", "resync", "job"];
const SCHEMA: &str = include_str!("ipc-v1.schema.json");

type Failure = (&'static str, String);

fn invalid(method: &str) -> Failure {
    (
        "invalid_request",
        format!("{method} params do not match the Core IPC contract"),
    )
}

fn is_domain(value: &Value) -> bool {
    value.as_str().is_some_and(|v| DOMAINS.contains(&v))
}

fn is_revision(value: &Value) -> bool {
    value.as_u64().is_some()
}

fn is_string(value: &Value, min: usize, max: usize) -> bool {
    value.as_str().is_some_and(|value| {
        let length = value.chars().count();
        length >= min && length <= max
    })
}

fn object_only(params: &Value, allowed: &[&str], required: &[&str]) -> bool {
    let Some(object) = params.as_object() else {
        return false;
    };
    object.keys().all(|key| allowed.contains(&key.as_str()))
        && required.iter().all(|key| object.contains_key(*key))
}

fn unique_domains(value: &Value, nonempty: bool) -> bool {
    let Some(items) = value.as_array() else {
        return false;
    };
    if nonempty && items.is_empty() {
        return false;
    }
    let mut seen = std::collections::HashSet::new();
    items
        .iter()
        .all(|item| is_domain(item) && seen.insert(item.as_str()))
}

fn depth(value: &Value, current: usize) -> bool {
    if current > 32 {
        return false;
    }
    match value {
        Value::Array(items) => items.iter().all(|item| depth(item, current + 1)),
        Value::Object(items) => items.values().all(|item| depth(item, current + 1)),
        _ => true,
    }
}

pub(super) fn validate(method: &str, params: &Value) -> Result<(), Failure> {
    if !params.is_object() {
        return Err(("invalid_request", "params must be an object".into()));
    }
    if !depth(params, 0) {
        return Err(("invalid_request", "IPC payload is too deeply nested".into()));
    }
    let valid = match method {
        "snapshot" | "files" | "web_launch_url" => params.as_object().is_some_and(|o| o.is_empty()),
        "staged" | "disk_state" => {
            object_only(params, &["domains"], &["domains"])
                && unique_domains(&params["domains"], true)
        }
        "logs" => {
            object_only(params, &["tab", "revision", "time_zone"], &["tab"])
                && params["tab"]
                    .as_str()
                    .is_some_and(|tab| LOG_TABS.contains(&tab))
                && params.get("revision").is_none_or(is_revision)
                && params
                    .get("time_zone")
                    .is_none_or(|zone| is_string(zone, 1, 128))
        }
        "editor" => {
            if object_only(params, &["domain", "document"], &["domain", "document"]) {
                params["domain"]
                    .as_str()
                    .is_some_and(|domain| EDITOR_DOMAINS.contains(&domain))
                    && params["document"]
                        .as_str()
                        .is_some_and(|document| DOCUMENTS.contains(&document))
            } else if object_only(params, &["editor_token", "text"], &["editor_token", "text"]) {
                is_string(&params["editor_token"], 1, 256)
                    && params["text"]
                        .as_str()
                        .is_some_and(|text| text.chars().count() <= 6 * 1024 * 1024)
            } else {
                false
            }
        }
        "dispatch" => {
            let action = &params["action"];
            let save_relay_key = params["apply"] == true
                && params["revision"].is_u64()
                && action["domain"] == "relay_accounts"
                && matches!(
                    action["type"].as_str(),
                    Some("api_key.create" | "api_key.update")
                );
            if !object_only(params, &["action", "revision", "apply"], &["action"])
                || params
                    .get("revision")
                    .is_some_and(|revision| !is_revision(revision))
                || (!save_relay_key
                    && !crate::core::immediate_runtime_dispatch(params)
                    && crate::core::immediate_provider_dispatch(params).is_err())
            {
                false
            } else {
                object_only(action, &["type", "domain", "payload"], &["type"])
                    && is_string(&action["type"], 1, usize::MAX)
                    && action.get("domain").is_none_or(is_domain)
                    && action.get("payload").is_none_or(Value::is_object)
            }
        }
        "subscribe" => {
            if !object_only(params, &["topics"], &[]) {
                false
            } else if let Some(topics) = params.get("topics") {
                let Some(items) = topics.as_array() else {
                    return Err(invalid(method));
                };
                let mut seen = std::collections::HashSet::new();
                items.len() <= 32
                    && items.iter().all(|topic| {
                        topic
                            .as_str()
                            .is_some_and(|topic| TOPICS.contains(&topic) && seen.insert(topic))
                    })
            } else {
                true
            }
        }
        "validate" => {
            object_only(params, &["domain", "revision"], &["domain"])
                && is_domain(&params["domain"])
                && params.get("revision").is_none_or(is_revision)
        }
        "apply" => {
            if !object_only(
                params,
                &["domain", "domains", "revision", "confirmation"],
                &["revision"],
            ) || !is_revision(&params["revision"])
                || params.get("domain").is_some() == params.get("domains").is_some()
            {
                false
            } else if params.get("domain").is_some() && !is_domain(&params["domain"]) {
                false
            } else if params.get("domains").is_some() && !unique_domains(&params["domains"], true) {
                false
            } else {
                params.get("confirmation").is_none_or(|confirmation| {
                    confirmation.as_str().is_some()
                        || confirmation
                            .as_array()
                            .is_some_and(|items| items.iter().all(Value::is_string))
                })
            }
        }
        "reload" => {
            object_only(params, &["domain", "revision"], &[])
                && params.get("domain").is_none_or(is_domain)
                && params.get("revision").is_none_or(is_revision)
        }
        "probe" => {
            object_only(
                params,
                &["domain", "provider_id", "model_id", "values", "kind"],
                &[],
            ) && params.get("domain").is_none_or(|domain| {
                domain
                    .as_str()
                    .is_some_and(|domain| PROBE_DOMAINS.contains(&domain))
            }) && params
                .get("provider_id")
                .is_none_or(|value| is_string(value, 1, usize::MAX))
                && params
                    .get("model_id")
                    .is_none_or(|value| is_string(value, 1, usize::MAX))
                && params.get("values").is_none_or(Value::is_object)
                && params.get("kind").is_none_or(|kind| {
                    kind.as_str()
                        .is_some_and(|kind| PROBE_KINDS.contains(&kind))
                })
        }
        "export" => {
            object_only(
                params,
                &["sections", "destination_token"],
                &["sections", "destination_token"],
            ) && unique_domains(&params["sections"], true)
                && is_string(&params["destination_token"], 1, 256)
        }
        "import_preview" => {
            object_only(
                params,
                &["source_token", "revision"],
                &["source_token", "revision"],
            ) && is_string(&params["source_token"], 1, 256)
                && is_revision(&params["revision"])
        }
        "import" => {
            object_only(
                params,
                &["import_plan_token", "sections", "revision"],
                &["import_plan_token", "sections", "revision"],
            ) && is_string(&params["import_plan_token"], 1, 256)
                && unique_domains(&params["sections"], true)
                && is_revision(&params["revision"])
        }
        _ => return Err(("unsupported_method", "Unsupported Core operation".into())),
    };
    if valid { Ok(()) } else { Err(invalid(method)) }
}

fn schema() -> &'static Value {
    static SCHEMA_VALUE: OnceLock<Value> = OnceLock::new();
    SCHEMA_VALUE.get_or_init(|| {
        serde_json::from_str(SCHEMA).expect("checked-in Core IPC schema is valid JSON")
    })
}

enum SchemaError {
    Mismatch,
    Unavailable,
}

fn schema_type_matches(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value
            .as_number()
            .is_some_and(|number| number.is_i64() || number.is_u64()),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => false,
    }
}

fn validate_schema_value(value: &Value, raw: &Value) -> Result<(), SchemaError> {
    let schema = if let Some(reference) = raw.get("$ref") {
        let reference = reference.as_str().ok_or(SchemaError::Unavailable)?;
        let name = reference
            .strip_prefix("#/$defs/")
            .ok_or(SchemaError::Unavailable)?;
        schema()
            .get("$defs")
            .and_then(|defs| defs.get(name))
            .ok_or(SchemaError::Unavailable)?
    } else {
        raw
    };
    if let Some(expected) = schema.get("type") {
        let allowed = match expected {
            Value::String(expected) => vec![expected.as_str()],
            Value::Array(items) => items
                .iter()
                .map(|item| item.as_str().ok_or(SchemaError::Unavailable))
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err(SchemaError::Unavailable),
        };
        if allowed.is_empty() || !allowed.iter().any(|kind| schema_type_matches(value, kind)) {
            return Err(SchemaError::Mismatch);
        }
    }
    if let Some(constant) = schema.get("const")
        && value != constant
    {
        return Err(SchemaError::Mismatch);
    }
    if let Some(values) = schema.get("enum") {
        let values = values.as_array().ok_or(SchemaError::Unavailable)?;
        if !values.iter().any(|candidate| candidate == value) {
            return Err(SchemaError::Mismatch);
        }
    }
    if let Some(condition) = schema.get("if") {
        let branch = if validate_schema_value(value, condition).is_ok() {
            "then"
        } else {
            "else"
        };
        if let Some(branch) = schema.get(branch) {
            validate_schema_value(value, branch)?;
        }
    }
    if let Some(pattern) = schema.get("pattern") {
        let pattern = pattern.as_str().ok_or(SchemaError::Unavailable)?;
        let pattern = regex::Regex::new(pattern).map_err(|_| SchemaError::Unavailable)?;
        if value.as_str().is_some_and(|value| !pattern.is_match(value)) {
            return Err(SchemaError::Mismatch);
        }
    }
    if let Some(variants) = schema.get("oneOf") {
        let variants = variants.as_array().ok_or(SchemaError::Unavailable)?;
        if variants.is_empty() {
            return Err(SchemaError::Unavailable);
        }
        let mut matches = 0;
        for variant in variants {
            if !variant.is_object() {
                return Err(SchemaError::Unavailable);
            }
            if validate_schema_value(value, variant).is_ok() {
                matches += 1;
            }
        }
        if matches != 1 {
            return Err(SchemaError::Mismatch);
        }
    }
    if let Some(object) = value.as_object() {
        let properties = schema.get("properties").and_then(Value::as_object);
        if let Some(required) = schema.get("required") {
            let required = required.as_array().ok_or(SchemaError::Unavailable)?;
            for name in required {
                let name = name.as_str().ok_or(SchemaError::Unavailable)?;
                if !object.contains_key(name) {
                    return Err(SchemaError::Mismatch);
                }
            }
        }
        if let Some(maximum) = schema.get("maxProperties") {
            let maximum = maximum.as_u64().ok_or(SchemaError::Unavailable)? as usize;
            if object.len() > maximum {
                return Err(SchemaError::Mismatch);
            }
        }
        match schema.get("additionalProperties") {
            Some(Value::Bool(false))
                if object.keys().any(|name| {
                    !properties.is_some_and(|properties| properties.contains_key(name))
                }) =>
            {
                return Err(SchemaError::Mismatch);
            }
            Some(additional @ Value::Object(_)) => {
                for (name, item) in object {
                    if !properties.is_some_and(|properties| properties.contains_key(name)) {
                        validate_schema_value(item, additional)?;
                    }
                }
            }
            _ => {}
        }
        for (name, item) in object {
            if let Some(child) = properties.and_then(|properties| properties.get(name)) {
                validate_schema_value(item, child)?;
            }
        }
    }
    if let Some(items) = value.as_array() {
        if let Some(minimum) = schema.get("minItems") {
            let minimum = minimum.as_u64().ok_or(SchemaError::Unavailable)? as usize;
            if items.len() < minimum {
                return Err(SchemaError::Mismatch);
            }
        }
        if let Some(maximum) = schema.get("maxItems") {
            let maximum = maximum.as_u64().ok_or(SchemaError::Unavailable)? as usize;
            if items.len() > maximum {
                return Err(SchemaError::Mismatch);
            }
        }
        if schema.get("uniqueItems") == Some(&Value::Bool(true)) {
            for (index, item) in items.iter().enumerate() {
                if items[..index].iter().any(|previous| previous == item) {
                    return Err(SchemaError::Mismatch);
                }
            }
        }
        if let Some(item_schema) = schema.get("items") {
            if !item_schema.is_object() {
                return Err(SchemaError::Unavailable);
            }
            for item in items {
                validate_schema_value(item, item_schema)?;
            }
        }
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count();
        if let Some(minimum) = schema.get("minLength") {
            let minimum = minimum.as_u64().ok_or(SchemaError::Unavailable)? as usize;
            if length < minimum {
                return Err(SchemaError::Mismatch);
            }
        }
        if let Some(maximum) = schema.get("maxLength") {
            let maximum = maximum.as_u64().ok_or(SchemaError::Unavailable)? as usize;
            if length > maximum {
                return Err(SchemaError::Mismatch);
            }
        }
    }
    if let Some(minimum) = schema.get("minimum")
        && let Some(number) = value.as_f64()
        && number < minimum.as_f64().ok_or(SchemaError::Unavailable)?
    {
        return Err(SchemaError::Mismatch);
    }
    Ok(())
}

pub(super) fn validate_result(method: &str, result: &Value) -> Result<(), ()> {
    let contract = schema()
        .get("x-method-contracts")
        .and_then(|contracts| contracts.get(method))
        .and_then(|contract| contract.get("result"))
        .ok_or(())?;
    validate_schema_value(result, contract).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_the_version_one_method_shapes() {
        assert!(validate("snapshot", &json!({})).is_ok());
        assert!(validate("logs", &json!({"tab":"requests"})).is_ok());
        assert!(
            validate(
                "dispatch",
                &json!({"revision":0,"action":{"type":"model.patch","domain":"providers_models","payload":{}}})
            )
            .is_ok()
        );
        assert!(
            validate(
                "dispatch",
                &json!({"revision":0,"action":{"type":"model.patch","domain":"providers_models","payload":{}},"apply":true})
            )
            .is_ok()
        );
        assert!(validate("dispatch", &json!({"action":{"type":"x"},"apply":false})).is_err());
        assert!(
            validate(
                "probe",
                &json!({"domain":"providers_models","provider_id":"demo","kind":"identity"})
            )
            .is_ok()
        );
        assert!(validate("dispatch", &json!({"action":{"type":"x"},"apply":"true"})).is_err());
        assert!(validate("dispatch", &json!({"revision":0,"action":{"type":"model.patch","domain":"providers_models","payload":{}},"apply":null})).is_err());
        assert!(validate("apply", &json!({"domains":["codex","claude"],"revision":2})).is_ok());
    }

    #[test]
    fn rejects_non_contract_method_and_parameter_fields() {
        assert_eq!(
            validate("provider_auth_status", &json!({})).unwrap_err().0,
            "unsupported_method"
        );
        assert!(
            validate(
                "probe",
                &json!({"domain":"providers_models","provider_id":"demo","api_key_name":"Two"})
            )
            .is_err()
        );
        assert!(validate("snapshot", &json!({"revision":0})).is_err());
        assert!(validate("staged", &json!({"domains":[]})).is_err());
        assert!(
            validate(
                "dispatch",
                &json!({"action":{"type":"x","domain":"not-a-domain"}})
            )
            .is_err()
        );
        assert!(validate("subscribe", &json!({"topics":["snapshot","snapshot"]})).is_err());
    }

    #[test]
    fn immediate_dispatch_schema_and_validator_agree() {
        let contract = &schema()["$defs"]["dispatchParams"];
        let names = crate::core::IMMEDIATE_PROVIDER_ACTIONS;
        for &name in names {
            for action in [
                name.to_owned(),
                format!("  {}  ", name.to_ascii_uppercase().replace('_', "/")),
                format!("\u{2003}{}\u{00a0}", name.replace('_', "-")),
            ] {
                let params = json!({"revision":0,"apply":true,"action":{"domain":"providers_models","type":action}});
                assert!(validate("dispatch", &params).is_ok(), "{params}");
                assert!(validate_schema_value(&params, contract).is_ok(), "{params}");
            }
        }
        for kind in ["api_key.create", "api_key.update"] {
            let params =
                json!({"revision":0,"apply":true,"action":{"domain":"relay_accounts","type":kind}});
            assert!(validate("dispatch", &params).is_ok());
            assert!(validate_schema_value(&params, contract).is_ok());
        }
        let runtime =
            json!({"revision":0,"apply":true,"action":{"domain":"runtime","type":"set_setting"}});
        assert!(validate("dispatch", &runtime).is_ok());
        assert!(validate_schema_value(&runtime, contract).is_ok());
        for params in [
            json!({"revision":0,"apply":true,"action":{"domain":"relay_accounts","type":"api_key.delete"}}),
            json!({"apply":true,"action":{"domain":"providers_models","type":"model.patch"}}),
            json!({"revision":0,"apply":true,"action":{"type":"model.patch"}}),
            json!({"revision":0,"apply":true,"action":{"domain":"runtime","type":"model.patch"}}),
            json!({"revision":0,"apply":false,"action":{"domain":"providers_models","type":"model.patch"}}),
            json!({"revision":0,"apply":true,"action":{"domain":"providers_models","type":"probe"}}),
        ] {
            assert!(validate("dispatch", &params).is_err(), "{params}");
            assert!(
                validate_schema_value(&params, contract).is_err(),
                "{params}"
            );
        }
        let staged = json!({"action":{"domain":"providers_models","type":"model.add_many"}});
        assert!(validate("dispatch", &staged).is_ok());
        assert!(validate_schema_value(&staged, contract).is_ok());
    }

    #[test]
    fn validates_disk_state_result_shape() {
        let result = json!({
            "revision": 2,
            "disk": {
                "codex": {"changed": false, "generation": 2},
                "claude": {"changed": true, "generation": 2}
            }
        });
        assert!(validate_result("disk_state", &result).is_ok());
    }

    #[test]
    fn result_validation_rejects_contract_mismatches() {
        assert!(validate_result("dispatch", &json!({"revision":"invalid"})).is_err());
    }
}
