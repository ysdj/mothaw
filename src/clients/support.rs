//! Validation and public projections shared by the external client documents.
//!
//! These rules mirror the Python Core domain adapters: raw editors accept
//! future fields, but canonical fields keep their client-required types and
//! snapshots never expose credentials, command text, or private paths.

use reqwest::Url;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

const REDACTED: &str = "configured";
const SENSITIVE_QUERY_MARKERS: [&str; 7] = [
    "key",
    "token",
    "secret",
    "password",
    "passwd",
    "credential",
    "auth",
];

const TOP_LEVEL_STRING_FIELDS: [&str; 19] = [
    "model",
    "advisorModel",
    "agent",
    "effortLevel",
    "editorMode",
    "theme",
    "viewMode",
    "tui",
    "teammateMode",
    "preferredNotifChannel",
    "askUserQuestionTimeout",
    "language",
    "outputStyle",
    "defaultShell",
    "diffTool",
    "teammateDefaultModel",
    "workflowSizeGuideline",
    "autoUpdatesChannel",
    "minimumVersion",
];
const TOP_LEVEL_BOOLEAN_FIELDS: [&str; 39] = [
    "agentPushNotifEnabled",
    "alwaysThinkingEnabled",
    "showThinkingSummaries",
    "fastMode",
    "fastModePerSessionOptIn",
    "autoCompactEnabled",
    "autoMemoryEnabled",
    "fileCheckpointingEnabled",
    "verbose",
    "respectGitignore",
    "includeGitInstructions",
    "enableAllProjectMcpServers",
    "spinnerTipsEnabled",
    "terminalProgressBarEnabled",
    "prefersReducedMotion",
    "axScreenReader",
    "syntaxHighlightingDisabled",
    "autoScrollEnabled",
    "wheelScrollAccelerationEnabled",
    "showTurnDuration",
    "enableArtifact",
    "disableWorkflows",
    "workflowKeywordTriggerEnabled",
    "emojiCompletionEnabled",
    "respondToBashCommands",
    "showClearContextOnPlanAccept",
    "switchModelsOnFlag",
    "useAutoModeDuringPlan",
    "inputNeededNotifEnabled",
    "remoteControlAtStartup",
    "awaySummaryEnabled",
    "autoConnectIde",
    "autoInstallIdeExtension",
    "externalEditorContext",
    "permissionExplainerEnabled",
    "disableAgentView",
    "disableArtifact",
    "skipWebFetchPreflight",
    "disableBundledSkills",
];
// The remaining top-level controls are kept in a separate list to make the
// projection table easy to compare with the Python adapter.
const EXTRA_TOP_LEVEL_BOOLEAN_FIELDS: [&str; 4] = [
    "disableClaudeAiConnectors",
    "disableRemoteControl",
    "disableSkillShellExecution",
    "disableAllHooks",
];
const TOP_LEVEL_LIST_FIELDS: [&str; 4] = [
    "availableModels",
    "enabledMcpjsonServers",
    "disabledMcpjsonServers",
    "companyAnnouncements",
];
const PERMISSION_LIST_FIELDS: [&str; 4] = ["allow", "ask", "deny", "additionalDirectories"];
const SANDBOX_BOOLEAN_FIELDS: [&str; 7] = [
    "enabled",
    "failIfUnavailable",
    "autoAllowBashIfSandboxed",
    "allowUnsandboxedCommands",
    "enableWeakerNestedSandbox",
    "enableWeakerNetworkIsolation",
    "allowAppleEvents",
];
const FILESYSTEM_LIST_FIELDS: [&str; 4] = ["allowWrite", "denyWrite", "allowRead", "denyRead"];
const NETWORK_BOOLEAN_FIELDS: [&str; 3] = [
    "allowAllUnixSockets",
    "allowLocalBinding",
    "strictAllowlist",
];
const NETWORK_LIST_FIELDS: [&str; 4] = [
    "allowedDomains",
    "deniedDomains",
    "allowUnixSockets",
    "allowMachLookup",
];
const NETWORK_PORT_FIELDS: [&str; 2] = ["httpProxyPort", "socksProxyPort"];
const RESERVED_PROVIDER_IDS: [&str; 4] = ["openai", "amazon-bedrock", "ollama", "lmstudio"];

fn single_line(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty() && !text.contains(['\r', '\n'])).then(|| text.to_owned())
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    if value.is_null() {
        return Some(Vec::new());
    }
    let rows = value.as_array()?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        result.push(single_line(row)?);
    }
    Some(result)
}

fn positive_integer(value: &Value) -> bool {
    value.is_null() || value.as_u64().is_some_and(|number| number > 0)
}

fn interval(value: &Value, allow_zero: bool) -> bool {
    if value.is_null() {
        return true;
    }
    let number = value.as_f64();
    number.is_some_and(|number| {
        number.is_finite()
            && number <= 1.0
            && if allow_zero {
                number >= 0.0
            } else {
                number > 0.0
            }
    })
}

fn object(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

fn validate_permissions(settings: &Value) -> bool {
    let Some(value) = settings.get("permissions") else {
        return true;
    };
    if value.is_null() {
        return true;
    }
    let Some(permissions) = object(value) else {
        return false;
    };
    if let Some(mode) = permissions.get("defaultMode")
        && !mode.is_null()
        && single_line(mode).is_none()
    {
        return false;
    }
    if let Some(mode) = permissions.get("disableBypassPermissionsMode")
        && !mode.is_null()
        && mode.as_str() != Some("disable")
    {
        return false;
    }
    PERMISSION_LIST_FIELDS.iter().all(|key| {
        permissions
            .get(*key)
            .is_none_or(|value| string_list(value).is_some())
    })
}

fn validate_sandbox(settings: &Value) -> bool {
    let Some(value) = settings.get("sandbox") else {
        return true;
    };
    if value.is_null() {
        return true;
    }
    let Some(sandbox) = object(value) else {
        return false;
    };
    if !SANDBOX_BOOLEAN_FIELDS
        .iter()
        .all(|key| sandbox.get(*key).is_none_or(Value::is_boolean))
    {
        return false;
    }
    if let Some(commands) = sandbox.get("excludedCommands")
        && string_list(commands).is_none()
    {
        return false;
    }
    for name in ["filesystem", "network"] {
        let Some(nested) = sandbox.get(name) else {
            continue;
        };
        if nested.is_null() {
            continue;
        }
        let Some(nested) = object(nested) else {
            return false;
        };
        if name == "filesystem" {
            if !nested.get("disabled").is_none_or(Value::is_boolean)
                || !FILESYSTEM_LIST_FIELDS.iter().all(|key| {
                    nested
                        .get(*key)
                        .is_none_or(|value| string_list(value).is_some())
                })
            {
                return false;
            }
        } else {
            if !NETWORK_BOOLEAN_FIELDS
                .iter()
                .all(|key| nested.get(*key).is_none_or(Value::is_boolean))
                || !NETWORK_LIST_FIELDS.iter().all(|key| {
                    nested
                        .get(*key)
                        .is_none_or(|value| string_list(value).is_some())
                })
                || !NETWORK_PORT_FIELDS
                    .iter()
                    .all(|key| nested.get(*key).is_none_or(positive_integer))
            {
                return false;
            }
        }
    }
    true
}

fn validate_nested(settings: &Value) -> bool {
    if let Some(value) = settings.get("attribution") {
        if !value.is_null() {
            let Some(row) = object(value) else {
                return false;
            };
            for key in ["commit", "pr"] {
                if row.get(key).is_some_and(|item| !item.is_string()) {
                    return false;
                }
            }
            if row.get("sessionUrl").is_some_and(|item| !item.is_boolean()) {
                return false;
            }
        }
    }
    if let Some(value) = settings.get("autoMode") {
        if !value.is_null() {
            let Some(row) = object(value) else {
                return false;
            };
            if row
                .get("classifyAllShell")
                .is_some_and(|item| !item.is_boolean())
                || !["environment", "allow", "soft_deny", "hard_deny"]
                    .iter()
                    .all(|key| row.get(*key).is_none_or(|item| string_list(item).is_some()))
            {
                return false;
            }
        }
    }
    if let Some(value) = settings.get("voice") {
        if !value.is_null() {
            let Some(row) = object(value) else {
                return false;
            };
            if row.get("enabled").is_some_and(|item| !item.is_boolean())
                || row.get("autoSubmit").is_some_and(|item| !item.is_boolean())
                || row
                    .get("mode")
                    .is_some_and(|item| !matches!(item.as_str(), Some("hold" | "tap")))
            {
                return false;
            }
        }
    }
    if let Some(value) = settings.get("vimInsertModeRemaps") {
        if !value.is_null() {
            let Some(row) = object(value) else {
                return false;
            };
            if !row.iter().all(|(sequence, target)| {
                sequence.chars().count() == 2
                    && sequence.chars().all(|character| !character.is_control())
                    && target.as_str() == Some("<Esc>")
            }) {
                return false;
            }
        }
    }
    if let Some(value) = settings.get("skillOverrides") {
        if !value.is_null() {
            let Some(row) = object(value) else {
                return false;
            };
            if !row.iter().all(|(name, mode)| {
                !name.trim().is_empty()
                    && !name.contains(['\r', '\n'])
                    && matches!(
                        mode.as_str(),
                        Some("on" | "name-only" | "user-invocable-only" | "off")
                    )
            }) {
                return false;
            }
        }
    }
    for (key, _fields, required) in [
        (
            "spinnerTipsOverride",
            &["tips", "excludeDefault"][..],
            "tips",
        ),
        ("spinnerVerbs", &["verbs", "mode"][..], "verbs"),
    ] {
        if let Some(value) = settings.get(key) {
            if value.is_null() {
                continue;
            }
            let Some(row) = object(value) else {
                return false;
            };
            if !row.contains_key(required) {
                return false;
            }
            let valid = if key == "spinnerTipsOverride" {
                row.get("tips")
                    .is_none_or(|item| item.is_null() || string_list(item).is_some())
                    && row.get("excludeDefault").is_none_or(Value::is_boolean)
            } else {
                row.get("verbs")
                    .is_none_or(|item| item.is_null() || string_list(item).is_some())
                    && row
                        .get("mode")
                        .is_none_or(|item| matches!(item.as_str(), Some("append" | "replace")))
            };
            if !valid {
                return false;
            }
        }
    }
    if let Some(value) = settings.get("worktree") {
        if !value.is_null() {
            let Some(row) = object(value) else {
                return false;
            };
            if row
                .get("baseRef")
                .is_some_and(|item| !matches!(item.as_str(), Some("fresh" | "head")))
                || row
                    .get("bgIsolation")
                    .is_some_and(|item| !matches!(item.as_str(), Some("worktree" | "none")))
            {
                return false;
            }
        }
    }
    true
}

pub(super) fn claude_settings_valid(settings: &Value) -> bool {
    let Some(settings) = object(settings) else {
        return false;
    };
    for key in TOP_LEVEL_STRING_FIELDS {
        if let Some(value) = settings.get(key) {
            if !value.is_null() {
                let Some(text) = single_line(value) else {
                    return false;
                };
                if key == "autoUpdatesChannel" && !matches!(text.as_str(), "latest" | "stable") {
                    return false;
                }
            }
        }
    }
    for key in ["disableAutoMode", "disableDeepLinkRegistration"] {
        if let Some(value) = settings.get(key)
            && !value.is_null()
            && single_line(value).as_deref() != Some("disable")
        {
            return false;
        }
    }
    if settings
        .get("feedbackSurveyRate")
        .is_some_and(|value| !interval(value, true))
        || settings
            .get("skillListingBudgetFraction")
            .is_some_and(|value| !interval(value, false))
        || settings
            .get("skillListingMaxDescChars")
            .is_some_and(|value| !positive_integer(value))
        || settings
            .get("cleanupPeriodDays")
            .is_some_and(|value| !positive_integer(value))
    {
        return false;
    }
    if let Some(fallback) = settings.get("fallbackModel") {
        let valid = fallback.is_null()
            || (fallback.is_string() && single_line(fallback).is_some())
            || string_list(fallback).is_some_and(|rows| rows.len() <= 3);
        if !valid {
            return false;
        }
    }
    if !TOP_LEVEL_BOOLEAN_FIELDS
        .iter()
        .chain(EXTRA_TOP_LEVEL_BOOLEAN_FIELDS.iter())
        .all(|key| {
            settings
                .get(*key)
                .is_none_or(|value| value.is_null() || value.is_boolean())
        })
        || !TOP_LEVEL_LIST_FIELDS.iter().all(|key| {
            settings
                .get(*key)
                .is_none_or(|value| string_list(value).is_some())
        })
    {
        return false;
    }
    if let Some(directory) = settings.get("autoMemoryDirectory")
        && !directory.is_null()
    {
        let Some(directory) = single_line(directory) else {
            return false;
        };
        let absolute_windows = directory.as_bytes().get(1) == Some(&b':')
            && matches!(directory.as_bytes().get(2), Some(b'/' | b'\\'));
        if !(directory.starts_with('/') || directory.starts_with("~/") || absolute_windows) {
            return false;
        }
    }
    if let Some(env) = settings.get("env") {
        let Some(env) = object(env) else {
            return false;
        };
        for (key, value) in env {
            if !matches!(
                key.as_str(),
                "ANTHROPIC_BASE_URL"
                    | "ANTHROPIC_AUTH_TOKEN"
                    | "ANTHROPIC_API_KEY"
                    | "ANTHROPIC_MODEL"
            ) || value.is_null()
                || value.as_str() == Some("")
            {
                continue;
            }
            let Some(text) = value.as_str() else {
                return false;
            };
            if text.contains(['\r', '\n']) {
                return false;
            }
            if key == "ANTHROPIC_BASE_URL" && !http_url(text, true) {
                return false;
            }
        }
    }
    let settings = Value::Object(settings.clone());
    validate_permissions(&settings) && validate_sandbox(&settings) && validate_nested(&settings)
}

fn patch_string(value: &Value) -> Result<Value, ()> {
    if value.is_null() {
        Ok(Value::Null)
    } else {
        single_line(value).map(Value::String).ok_or(())
    }
}

fn patch_disable_literal(value: &Value) -> Result<Value, ()> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let text = single_line(value).ok_or(())?;
    (text == "disable").then_some(Value::String(text)).ok_or(())
}

fn patch_bool(value: &Value) -> Result<Value, ()> {
    if value.is_null() || value.is_boolean() {
        Ok(value.clone())
    } else {
        Err(())
    }
}

fn patch_string_list(value: &Value) -> Result<Value, ()> {
    if value.is_null() {
        Ok(Value::Null)
    } else {
        string_list(value)
            .map(|rows| Value::Array(rows.into_iter().map(Value::String).collect()))
            .ok_or(())
    }
}

fn patch_interval(value: &Value, allow_zero: bool) -> Result<Value, ()> {
    if interval(value, allow_zero) {
        Ok(value.clone())
    } else {
        Err(())
    }
}

fn patch_positive_integer(value: &Value) -> Result<Value, ()> {
    if positive_integer(value) {
        Ok(value.clone())
    } else {
        Err(())
    }
}

fn patch_strict_object<'a>(
    value: &'a Value,
    allowed: &[&str],
) -> Result<Option<&'a Map<String, Value>>, ()> {
    if value.is_null() {
        return Ok(None);
    }
    let row = object(value).ok_or(())?;
    if row.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(());
    }
    Ok(Some(row))
}

fn patch_mapping(
    value: &Value,
    allowed: &[&str],
    normalize: impl Fn(&str, &Value) -> Result<Value, ()>,
) -> Result<Value, ()> {
    let Some(row) = patch_strict_object(value, allowed)? else {
        return Ok(Value::Null);
    };
    let mut result = Map::new();
    for (key, item) in row {
        result.insert(key.clone(), normalize(key, item)?);
    }
    Ok(Value::Object(result))
}

fn patch_attribution(value: &Value) -> Result<Value, ()> {
    patch_mapping(value, &["commit", "pr", "sessionUrl"], |key, item| {
        if key == "sessionUrl" {
            patch_bool(item)
        } else if item.is_null() || item.is_string() {
            Ok(item.clone())
        } else {
            Err(())
        }
    })
}

fn patch_auto_mode(value: &Value) -> Result<Value, ()> {
    patch_mapping(
        value,
        &[
            "classifyAllShell",
            "environment",
            "allow",
            "soft_deny",
            "hard_deny",
        ],
        |key, item| {
            if key == "classifyAllShell" {
                patch_bool(item)
            } else {
                patch_string_list(item)
            }
        },
    )
}

fn patch_vim_remaps(value: &Value) -> Result<Value, ()> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let row = object(value).ok_or(())?;
    let mut result = Map::new();
    for (sequence, target) in row {
        if sequence.chars().count() != 2
            || sequence.chars().any(char::is_control)
            || !(target.is_null() || target.as_str() == Some("<Esc>"))
        {
            return Err(());
        }
        result.insert(sequence.clone(), target.clone());
    }
    Ok(Value::Object(result))
}

fn patch_voice(value: &Value) -> Result<Value, ()> {
    patch_mapping(value, &["enabled", "autoSubmit", "mode"], |key, item| {
        if key == "mode" {
            if item.is_null() || matches!(item.as_str(), Some("hold" | "tap")) {
                Ok(item.clone())
            } else {
                Err(())
            }
        } else {
            patch_bool(item)
        }
    })
}

fn patch_skill_overrides(value: &Value) -> Result<Value, ()> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let row = object(value).ok_or(())?;
    let mut result = Map::new();
    for (name, mode) in row {
        let name = single_line(&Value::String(name.clone())).ok_or(())?;
        if !(mode.is_null()
            || matches!(
                mode.as_str(),
                Some("on" | "name-only" | "user-invocable-only" | "off")
            ))
        {
            return Err(());
        }
        result.insert(name, mode.clone());
    }
    Ok(Value::Object(result))
}

fn patch_spinner_tips(value: &Value) -> Result<Value, ()> {
    patch_mapping(value, &["tips", "excludeDefault"], |key, item| {
        if key == "tips" {
            patch_string_list(item)
        } else {
            patch_bool(item)
        }
    })
}

fn patch_spinner_verbs(value: &Value) -> Result<Value, ()> {
    patch_mapping(value, &["verbs", "mode"], |key, item| {
        if key == "mode" {
            if item.is_null() || matches!(item.as_str(), Some("append" | "replace")) {
                Ok(item.clone())
            } else {
                Err(())
            }
        } else {
            patch_string_list(item)
        }
    })
}

fn patch_worktree(value: &Value) -> Result<Value, ()> {
    patch_mapping(value, &["baseRef", "bgIsolation"], |key, item| {
        let valid = if key == "baseRef" {
            matches!(item.as_str(), Some("fresh" | "head"))
        } else {
            matches!(item.as_str(), Some("worktree" | "none"))
        };
        if item.is_null() || valid {
            Ok(item.clone())
        } else {
            Err(())
        }
    })
}

fn patch_permissions(value: &Value) -> Result<Value, ()> {
    patch_mapping(
        value,
        &[
            "defaultMode",
            "disableBypassPermissionsMode",
            "allow",
            "ask",
            "deny",
            "additionalDirectories",
        ],
        |key, item| match key {
            "defaultMode" => patch_string(item),
            "disableBypassPermissionsMode" => patch_disable_literal(item),
            _ => patch_string_list(item),
        },
    )
}

fn patch_sandbox(value: &Value) -> Result<Value, ()> {
    patch_mapping(
        value,
        &[
            "enabled",
            "failIfUnavailable",
            "autoAllowBashIfSandboxed",
            "allowUnsandboxedCommands",
            "enableWeakerNestedSandbox",
            "enableWeakerNetworkIsolation",
            "allowAppleEvents",
            "excludedCommands",
            "filesystem",
            "network",
        ],
        |key, item| match key {
            "excludedCommands" => patch_string_list(item),
            "filesystem" => patch_mapping(
                item,
                &[
                    "disabled",
                    "allowWrite",
                    "denyWrite",
                    "allowRead",
                    "denyRead",
                ],
                |key, item| {
                    if key == "disabled" {
                        patch_bool(item)
                    } else {
                        patch_string_list(item)
                    }
                },
            ),
            "network" => patch_mapping(
                item,
                &[
                    "allowAllUnixSockets",
                    "allowLocalBinding",
                    "strictAllowlist",
                    "allowedDomains",
                    "deniedDomains",
                    "allowUnixSockets",
                    "allowMachLookup",
                    "httpProxyPort",
                    "socksProxyPort",
                ],
                |key, item| match key {
                    "allowAllUnixSockets" | "allowLocalBinding" | "strictAllowlist" => {
                        patch_bool(item)
                    }
                    "httpProxyPort" | "socksProxyPort" => patch_positive_integer(item),
                    _ => patch_string_list(item),
                },
            ),
            _ => patch_bool(item),
        },
    )
}

fn deep_merge(target: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (key, value) in patch {
        if value.is_null() {
            target.remove(key);
            continue;
        }
        let both_objects = target.get(key).is_some_and(Value::is_object) && value.is_object();
        if both_objects {
            if let (Some(target), Some(patch)) = (
                target.get_mut(key).and_then(Value::as_object_mut),
                value.as_object(),
            ) {
                deep_merge(target, patch);
            }
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn normalize_structured_claude_patch(payload: &Value) -> Result<Value, ()> {
    let payload = object(payload).ok_or(())?;
    let mut result = Map::new();
    for (key, value) in payload {
        let normalized = if TOP_LEVEL_STRING_FIELDS.contains(&key.as_str()) {
            let value = patch_string(value)?;
            if key == "autoUpdatesChannel"
                && !value.is_null()
                && !matches!(value.as_str(), Some("latest" | "stable"))
            {
                return Err(());
            }
            value
        } else if TOP_LEVEL_BOOLEAN_FIELDS.contains(&key.as_str())
            || EXTRA_TOP_LEVEL_BOOLEAN_FIELDS.contains(&key.as_str())
        {
            patch_bool(value)?
        } else if TOP_LEVEL_LIST_FIELDS.contains(&key.as_str()) {
            patch_string_list(value)?
        } else if matches!(
            key.as_str(),
            "disableAutoMode" | "disableDeepLinkRegistration"
        ) {
            patch_disable_literal(value)?
        } else if key == "feedbackSurveyRate" {
            patch_interval(value, true)?
        } else if key == "skillListingBudgetFraction" {
            patch_interval(value, false)?
        } else if matches!(
            key.as_str(),
            "skillListingMaxDescChars" | "cleanupPeriodDays"
        ) {
            patch_positive_integer(value)?
        } else if key == "fallbackModel" {
            if value.is_null() {
                Value::Null
            } else if value.is_string() {
                patch_string(value)?
            } else {
                let normalized = patch_string_list(value)?;
                if normalized.as_array().is_some_and(|rows| rows.len() > 3) {
                    return Err(());
                }
                normalized
            }
        } else if key == "env" {
            if value.is_null() {
                Value::Null
            } else if value.is_object() {
                value.clone()
            } else {
                return Err(());
            }
        } else if key == "attribution" {
            patch_attribution(value)?
        } else if key == "autoMode" {
            patch_auto_mode(value)?
        } else if key == "vimInsertModeRemaps" {
            patch_vim_remaps(value)?
        } else if key == "voice" {
            patch_voice(value)?
        } else if key == "skillOverrides" {
            patch_skill_overrides(value)?
        } else if key == "spinnerTipsOverride" {
            patch_spinner_tips(value)?
        } else if key == "spinnerVerbs" {
            patch_spinner_verbs(value)?
        } else if key == "worktree" {
            patch_worktree(value)?
        } else if key == "permissions" {
            patch_permissions(value)?
        } else if key == "sandbox" {
            patch_sandbox(value)?
        } else {
            return Err(());
        };
        result.insert(key.clone(), normalized);
    }
    Ok(Value::Object(result))
}

pub(super) fn claude_structured_patch(current: &Value, payload: &Value) -> Result<Value, ()> {
    let patch = normalize_structured_claude_patch(payload)?;
    let mut merged = current.as_object().cloned().ok_or(())?;
    deep_merge(&mut merged, patch.as_object().ok_or(())?);
    let merged = Value::Object(merged);
    claude_settings_valid(&merged).then_some(merged).ok_or(())
}

fn deployment_alias<'a>(deployment: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| deployment.get(*key))
}

fn selected_deployment_text(
    value: Option<&Value>,
    missing: &'static str,
    invalid: &'static str,
    required: bool,
) -> Result<Option<String>, &'static str> {
    match value {
        None | Some(Value::Null) if required => Err(missing),
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.contains(['\r', '\n']) && !text.trim().is_empty() => {
            Ok(Some(text.trim().to_owned()))
        }
        Some(_) => Err(invalid),
    }
}

fn claude_deployment_settings(settings: &Value) -> Result<Map<String, Value>, &'static str> {
    settings
        .as_object()
        .cloned()
        .ok_or("settings must be a JSON object")
}

fn claude_deployment_env(
    settings: &Map<String, Value>,
) -> Result<Map<String, Value>, &'static str> {
    match settings.get("env") {
        None => Ok(Map::new()),
        Some(Value::Object(env)) => Ok(env.clone()),
        Some(_) => Err("env must be a JSON object"),
    }
}

pub(super) fn claude_select_deployment(
    settings: &Value,
    deployment: &Value,
) -> Result<Value, &'static str> {
    let selected = deployment
        .as_object()
        .ok_or("deployment must be a JSON object")?;
    let model = selected_deployment_text(
        deployment_alias(selected, &["model", "public_model", "publicModel"]),
        "deployment.model must be a non-empty string",
        "deployment.model must be a non-empty single-line string",
        true,
    )?
    .ok_or("deployment.model must be a non-empty string")?;
    let base_url = selected_deployment_text(
        deployment_alias(selected, &["base_url", "baseUrl"]),
        "deployment.base_url must be a non-empty string",
        "deployment.base_url must be a non-empty single-line string",
        true,
    )?
    .ok_or("deployment.base_url must be a non-empty string")?;
    let token = selected_deployment_text(
        deployment_alias(selected, &["token", "auth_token", "authToken"]),
        "",
        "deployment.token must be a non-empty single-line string",
        false,
    )?;
    if !http_url(&base_url, true) {
        return Err("deployment.base_url must be an http or https URL");
    }

    let mut updated = claude_deployment_settings(settings)?;
    let mut env = claude_deployment_env(&updated)?;
    env.insert("ANTHROPIC_MODEL".into(), model.clone().into());
    env.insert("ANTHROPIC_BASE_URL".into(), base_url.into());
    if let Some(token) = token {
        env.insert("ANTHROPIC_AUTH_TOKEN".into(), token.into());
    }
    updated.insert("model".into(), model.into());
    updated.insert("env".into(), Value::Object(env));
    let updated = Value::Object(updated);
    claude_settings_valid(&updated)
        .then_some(updated)
        .ok_or("Claude Settings contains invalid values")
}

pub(super) fn claude_patch_deployment(
    settings: &Value,
    patch: &Value,
) -> Result<Value, &'static str> {
    let data = patch
        .as_object()
        .ok_or("deployment must be a JSON object")?;
    if data.is_empty()
        || data
            .keys()
            .any(|key| !matches!(key.as_str(), "model" | "base_url"))
    {
        return Err("Unknown Claude deployment field");
    }
    let mut updated = claude_deployment_settings(settings)?;
    let mut env = claude_deployment_env(&updated)?;
    if let Some(value) = data.get("model") {
        let value = value
            .as_str()
            .filter(|value| !value.contains(['\r', '\n']))
            .ok_or("deployment.model must be a single-line string")?;
        let model = value.trim();
        if model.is_empty() {
            updated.remove("model");
            env.remove("ANTHROPIC_MODEL");
        } else {
            updated.insert("model".into(), model.to_owned().into());
            env.insert("ANTHROPIC_MODEL".into(), model.to_owned().into());
        }
    }
    if let Some(value) = data.get("base_url") {
        let value = value
            .as_str()
            .filter(|value| !value.contains(['\r', '\n']))
            .ok_or("deployment.base_url must be a single-line string")?;
        let base_url = value.trim();
        if base_url.is_empty() {
            env.remove("ANTHROPIC_BASE_URL");
        } else {
            if !http_url(base_url, true) {
                return Err("deployment.base_url must be an http or https URL");
            }
            env.insert("ANTHROPIC_BASE_URL".into(), base_url.to_owned().into());
        }
    }
    if env.is_empty() {
        updated.remove("env");
    } else {
        updated.insert("env".into(), Value::Object(env));
    }
    let updated = Value::Object(updated);
    claude_settings_valid(&updated)
        .then_some(updated)
        .ok_or("Claude Settings contains invalid values")
}

pub(super) fn claude_desktop_patch(current: &Value, payload: &Value) -> Result<Value, ()> {
    let payload = object(payload).ok_or(())?;
    let allowed = [
        "inferenceProvider",
        "inferenceGatewayBaseUrl",
        "inferenceGatewayAuthScheme",
        "inferenceCredentialKind",
        "inferenceModels",
        "inferenceCustomHeaders",
        "modelPrefer1mContext",
    ];
    if payload.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(());
    }
    let mut candidate = current.as_object().cloned().ok_or(())?;
    for (key, value) in payload {
        let remove = value.is_null()
            || value.as_str() == Some("")
            || (key == "inferenceModels" && value.as_array().is_some_and(Vec::is_empty));
        if remove {
            candidate.remove(key);
        } else {
            candidate.insert(key.clone(), value.clone());
        }
    }
    let candidate = Value::Object(candidate);
    claude_desktop_valid(&candidate)
        .then_some(candidate)
        .ok_or(())
}

pub(super) fn claude_developer_patch(current: &Value, payload: &Value) -> Result<Value, ()> {
    let payload = object(payload).ok_or(())?;
    if payload.len() != 1 || !payload.get("allowDevTools").is_some_and(Value::is_boolean) {
        return Err(());
    }
    let mut candidate = current.as_object().cloned().ok_or(())?;
    candidate.insert("allowDevTools".into(), payload["allowDevTools"].clone());
    let candidate = Value::Object(candidate);
    claude_developer_valid(&candidate)
        .then_some(candidate)
        .ok_or(())
}

pub(super) fn claude_desktop_models_patch(current: &Value, payload: &Value) -> Result<Value, ()> {
    let payload = object(payload).ok_or(())?;
    if payload.len() != 1 || !payload.contains_key("model_names") {
        return Err(());
    }
    let requested = payload["model_names"]
        .as_array()
        .ok_or(())?
        .iter()
        .map(|item| single_line(item).ok_or(()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut existing = Map::<String, Value>::new();
    if let Some(rows) = current.get("inferenceModels").and_then(Value::as_array) {
        for row in rows {
            let name = row
                .as_str()
                .or_else(|| row.get("name").and_then(Value::as_str))
                .and_then(|name| single_line(&Value::String(name.to_owned())))
                .filter(|name| !existing.contains_key(name));
            if let Some(name) = name {
                existing.insert(name, row.clone());
            }
        }
    }
    let mut rows = Vec::with_capacity(requested.len());
    for name in requested {
        let mut entry = match existing.get(&name).cloned() {
            Some(Value::Object(mut row)) => {
                row.insert("name".into(), name.clone().into());
                row
            }
            Some(Value::String(_)) => {
                rows.push(Value::String(name));
                continue;
            }
            _ => {
                let mut row = Map::new();
                row.insert("name".into(), name.clone().into());
                row
            }
        };
        entry.remove("labelOverride");
        rows.push(Value::Object(entry));
    }
    let mut candidate = current.as_object().cloned().ok_or(())?;
    if rows.is_empty() {
        candidate.remove("inferenceModels");
    } else {
        candidate.insert("inferenceModels".into(), Value::Array(rows));
    }
    let candidate = Value::Object(candidate);
    claude_desktop_valid(&candidate)
        .then_some(candidate)
        .ok_or(())
}

/// Replace the Desktop picker list while preserving the metadata of rows this
/// app already wrote. `labels` carries the public name behind each derived
/// alias as `labelOverride`; an empty list removes the key so the app falls
/// back to discovery instead of rejecting the empty array.
pub(super) fn claude_desktop_set_model_names(
    current: &Value,
    names: &[String],
    labels: &std::collections::HashMap<String, String>,
) -> Result<Value, ()> {
    let mut existing = Map::<String, Value>::new();
    if let Some(rows) = current.get("inferenceModels").and_then(Value::as_array) {
        for row in rows {
            let name = row
                .as_str()
                .or_else(|| row.get("name").and_then(Value::as_str))
                .and_then(|name| single_line(&Value::String(name.to_owned())))
                .filter(|name| !existing.contains_key(name));
            if let Some(name) = name {
                existing.insert(name, row.clone());
            }
        }
    }
    let mut next_entries = Vec::with_capacity(names.len());
    for name in names {
        let mut entry = match existing.get(name) {
            Some(Value::Object(row)) => {
                let mut row = row.clone();
                row.insert("name".into(), name.clone().into());
                Value::Object(row)
            }
            Some(Value::String(_)) => Value::String(name.clone()),
            _ => json!({"name": name}),
        };
        let label = labels.get(name).map(String::as_str).unwrap_or_default();
        if !label.is_empty() {
            let mut row = match entry {
                Value::Object(row) => row,
                _ => Map::new(),
            };
            row.remove("labelOverride");
            row.insert("name".into(), name.clone().into());
            row.insert("labelOverride".into(), label.to_owned().into());
            entry = Value::Object(row);
        } else if let Value::Object(row) = &mut entry {
            row.remove("labelOverride");
        }
        next_entries.push(entry);
    }
    let mut candidate = current.as_object().cloned().ok_or(())?;
    if next_entries.is_empty() {
        candidate.remove("inferenceModels");
    } else {
        candidate.insert("inferenceModels".into(), Value::Array(next_entries));
    }
    let candidate = Value::Object(candidate);
    claude_desktop_valid(&candidate)
        .then_some(candidate)
        .ok_or(())
}

fn http_url(value: &str, allow_fragment: bool) -> bool {
    let lower = value.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"));
    let Some(rest) = rest else {
        return false;
    };
    // Python's urlsplit keeps an absent authority distinct from a host; the
    // WHATWG URL parser otherwise accepts `https:///host` by borrowing the
    // first path segment as the host.
    if rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .is_empty()
    {
        return false;
    }
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.username().is_empty()
        && url.password().is_none()
        && (allow_fragment || url.fragment().is_none())
}

pub(super) fn direct_api_url(value: &str, optional: bool) -> Result<String, ()> {
    let value = value.trim();
    if value.is_empty() && optional {
        return Ok(String::new());
    }
    if value.len() > 2048 || value.chars().any(char::is_whitespace) || !http_url(value, false) {
        return Err(());
    }
    Ok(value.to_owned())
}

pub(super) fn anthropic_base_url(value: &str) -> String {
    value
        .trim()
        .trim_end_matches('/')
        .strip_suffix("/v1")
        .unwrap_or(value.trim().trim_end_matches('/'))
        .to_owned()
}

pub(super) fn public_direct_api_url(value: &Value) -> String {
    let Ok(value) = direct_api_url(value.as_str().unwrap_or_default(), true) else {
        return String::new();
    };
    if value.is_empty() {
        return String::new();
    }
    let Ok(url) = Url::parse(&value) else {
        return String::new();
    };
    if url.query_pairs().any(|(key, _)| {
        let key = key.to_ascii_lowercase();
        SENSITIVE_QUERY_MARKERS
            .iter()
            .any(|marker| key.contains(marker))
    }) {
        return String::new();
    }
    value
}

pub(super) fn key_fingerprint(carrier: &str, key: &str) -> String {
    let key = key.trim();
    if key.is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(format!("{carrier}\x1f{key}"));
    format!("{digest:x}")[..16].to_owned()
}

fn redacted_list(value: Option<&Value>) -> Value {
    let rows = value.and_then(Value::as_array);
    if rows.is_some_and(|rows| !rows.is_empty()) {
        json!([REDACTED])
    } else {
        json!([])
    }
}

fn clean_string_list(value: Option<&Value>) -> Value {
    Value::Array(
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|row| single_line(row).map(Value::String))
            .collect(),
    )
}

fn safe_permissions(settings: &Value) -> Value {
    let permissions = settings.get("permissions").and_then(Value::as_object);
    let mut result = Map::new();
    for key in PERMISSION_LIST_FIELDS {
        result.insert(
            key.into(),
            redacted_list(permissions.and_then(|row| row.get(key))),
        );
    }
    if let Some(mode) = permissions.and_then(|row| row.get("defaultMode"))
        && !mode.is_null()
    {
        result.insert(
            "defaultMode".into(),
            Value::String(single_line(mode).unwrap_or_default()),
        );
    }
    if let Some(value) = permissions.and_then(|row| row.get("disableBypassPermissionsMode")) {
        result.insert("disableBypassPermissionsMode".into(), value.clone());
    }
    Value::Object(result)
}

fn safe_sandbox(settings: &Value) -> Value {
    let sandbox = settings.get("sandbox").and_then(Value::as_object);
    let mut result = Map::new();
    for key in SANDBOX_BOOLEAN_FIELDS {
        if let Some(value) = sandbox.and_then(|row| row.get(key)) {
            result.insert(key.into(), value.clone());
        }
    }
    if let Some(value) = sandbox.and_then(|row| row.get("excludedCommands")) {
        result.insert("excludedCommands".into(), redacted_list(Some(value)));
    }
    if let Some(filesystem) = sandbox
        .and_then(|row| row.get("filesystem"))
        .and_then(Value::as_object)
        .filter(|row| !row.is_empty())
    {
        let mut safe = Map::new();
        if let Some(value) = filesystem.get("disabled") {
            safe.insert("disabled".into(), value.clone());
        }
        for key in FILESYSTEM_LIST_FIELDS {
            if let Some(value) = filesystem.get(key) {
                safe.insert(key.into(), redacted_list(Some(value)));
            }
        }
        result.insert("filesystem".into(), Value::Object(safe));
    }
    if let Some(network) = sandbox
        .and_then(|row| row.get("network"))
        .and_then(Value::as_object)
        .filter(|row| !row.is_empty())
    {
        let mut safe = Map::new();
        for key in NETWORK_BOOLEAN_FIELDS
            .iter()
            .chain(NETWORK_PORT_FIELDS.iter())
        {
            if let Some(value) = network.get(*key) {
                safe.insert((*key).into(), value.clone());
            }
        }
        for key in NETWORK_LIST_FIELDS {
            if let Some(value) = network.get(key) {
                if matches!(key, "allowedDomains" | "deniedDomains" | "allowUnixSockets") {
                    safe.insert(key.into(), redacted_list(Some(value)));
                } else {
                    safe.insert(key.into(), value.clone());
                }
            }
        }
        result.insert("network".into(), Value::Object(safe));
    }
    Value::Object(result)
}

fn nested_projection(settings: &Value) -> Map<String, Value> {
    let mut result = Map::new();
    if let Some(row) = settings.get("attribution").and_then(Value::as_object) {
        let mut safe = Map::new();
        for key in ["commit", "pr", "sessionUrl"] {
            if let Some(value) = row.get(key) {
                safe.insert(key.into(), value.clone());
            }
        }
        result.insert("attribution".into(), Value::Object(safe));
    }
    if let Some(row) = settings.get("autoMode").and_then(Value::as_object) {
        let mut safe = Map::new();
        if let Some(value) = row.get("classifyAllShell") {
            safe.insert("classifyAllShell".into(), value.clone());
        }
        for key in ["environment", "allow", "soft_deny", "hard_deny"] {
            if row.contains_key(key) {
                safe.insert(key.into(), clean_string_list(row.get(key)));
            }
        }
        result.insert("autoMode".into(), Value::Object(safe));
    }
    if let Some(row) = settings
        .get("vimInsertModeRemaps")
        .and_then(Value::as_object)
    {
        result.insert("vimInsertModeRemaps".into(), Value::Object(row.clone()));
    }
    if let Some(row) = settings.get("voice").and_then(Value::as_object) {
        let mut safe = Map::new();
        for key in ["enabled", "autoSubmit", "mode"] {
            if let Some(value) = row.get(key) {
                safe.insert(key.into(), value.clone());
            }
        }
        result.insert("voice".into(), Value::Object(safe));
    }
    if let Some(row) = settings.get("skillOverrides").and_then(Value::as_object) {
        let safe = row
            .iter()
            .filter_map(|(name, mode)| {
                let name = name.trim();
                (!name.is_empty()).then(|| (name.to_owned(), mode.clone()))
            })
            .collect();
        result.insert("skillOverrides".into(), Value::Object(safe));
    }
    for (key, list_key) in [("spinnerTipsOverride", "tips"), ("spinnerVerbs", "verbs")] {
        if let Some(row) = settings.get(key).and_then(Value::as_object) {
            let mut safe = Map::new();
            if row.contains_key(list_key) {
                safe.insert(list_key.into(), clean_string_list(row.get(list_key)));
            }
            let other = if key == "spinnerTipsOverride" {
                "excludeDefault"
            } else {
                "mode"
            };
            if let Some(value) = row.get(other) {
                safe.insert(other.into(), value.clone());
            }
            result.insert(key.into(), Value::Object(safe));
        }
    }
    if let Some(row) = settings.get("worktree").and_then(Value::as_object) {
        let mut safe = Map::new();
        for key in ["baseRef", "bgIsolation"] {
            if let Some(value) = row.get(key) {
                safe.insert(key.into(), value.clone());
            }
        }
        result.insert("worktree".into(), Value::Object(safe));
    }
    result
}

pub(super) fn claude_settings_snapshot(
    settings: &Value,
    file_exists: bool,
    revision: u64,
    risks: Vec<String>,
) -> Value {
    let env = settings.get("env").and_then(Value::as_object);
    let mut result = Map::new();
    let env_model = env
        .and_then(|env| env.get("ANTHROPIC_MODEL"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let model = settings
        .get("model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| env_model.map(str::to_owned));
    result.insert(
        "model".into(),
        model.map(Value::String).unwrap_or(Value::Null),
    );
    let token_configured = env.is_some_and(|env| {
        ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"]
            .iter()
            .any(|key| {
                env.get(*key).is_some_and(|value| {
                    value.is_string() && !value.as_str().unwrap_or_default().is_empty()
                })
            })
    });
    result.insert("token_configured".into(), token_configured.into());
    let gateway = env.and_then(|env| env.get("ANTHROPIC_BASE_URL"));
    result.insert(
        "gateway_configured".into(),
        gateway
            .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
            .into(),
    );
    let public_gateway = gateway.map(public_direct_api_url).unwrap_or_default();
    result.insert(
        "gateway_url".into(),
        (!public_gateway.is_empty())
            .then_some(Value::String(public_gateway))
            .unwrap_or(Value::Null),
    );
    result.insert(
        "autoMemoryDirectoryConfigured".into(),
        settings
            .get("autoMemoryDirectory")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
            .into(),
    );
    result.insert("permissions".into(), safe_permissions(settings));
    result.insert("sandbox".into(), safe_sandbox(settings));
    let mut risks = risks;
    risks.sort();
    result.insert("risk_confirmations".into(), json!(risks));
    result.insert("file_exists".into(), file_exists.into());
    result.insert("revision".into(), revision.into());

    for key in TOP_LEVEL_STRING_FIELDS {
        if key == "model" {
            continue;
        }
        if let Some(value) = settings.get(key) {
            result.insert(
                key.into(),
                single_line(value).map(Value::String).unwrap_or(Value::Null),
            );
        }
    }
    for key in ["disableAutoMode", "disableDeepLinkRegistration"] {
        if let Some(value) = settings.get(key) {
            result.insert(key.into(), value.clone());
        }
    }
    for key in [
        "feedbackSurveyRate",
        "skillListingBudgetFraction",
        "skillListingMaxDescChars",
        "cleanupPeriodDays",
    ] {
        if let Some(value) = settings.get(key) {
            result.insert(key.into(), value.clone());
        }
    }
    if let Some(value) = settings.get("fallbackModel") {
        result.insert("fallbackModel".into(), value.clone());
    }
    for key in TOP_LEVEL_BOOLEAN_FIELDS
        .iter()
        .chain(EXTRA_TOP_LEVEL_BOOLEAN_FIELDS.iter())
    {
        if let Some(value) = settings.get(*key) {
            result.insert((*key).into(), value.clone());
        }
    }
    for key in TOP_LEVEL_LIST_FIELDS {
        if settings.get(key).is_some() {
            result.insert(key.into(), clean_string_list(settings.get(key)));
        }
    }
    result.extend(nested_projection(settings));
    Value::Object(result)
}

pub(super) fn claude_desktop_valid(config: &Value) -> bool {
    let Some(config) = object(config) else {
        return false;
    };
    if config
        .get("inferenceProvider")
        .is_some_and(|value| !value.is_null() && single_line(value).is_none())
        || config
            .get("inferenceCredentialKind")
            .is_some_and(|value| !value.is_null() && single_line(value).is_none())
    {
        return false;
    }
    if let Some(value) = config.get("inferenceGatewayBaseUrl")
        && !value.is_null()
    {
        let Some(url) = single_line(value) else {
            return false;
        };
        if !http_url(&url, true) {
            return false;
        }
    }
    if let Some(value) = config.get("inferenceGatewayAuthScheme")
        && !value.is_null()
        && !matches!(value.as_str(), Some("bearer" | "x-api-key"))
    {
        return false;
    }
    if let Some(value) = config.get("inferenceGatewayApiKey")
        && !value.is_null()
    {
        let Some(value) = value.as_str() else {
            return false;
        };
        if value.contains(['\r', '\n']) {
            return false;
        }
    }
    if let Some(models) = config.get("inferenceModels")
        && !models.is_null()
    {
        let Some(models) = models.as_array() else {
            return false;
        };
        if !models.iter().all(|row| {
            (row.is_string() && single_line(row).is_some())
                || row
                    .as_object()
                    .and_then(|row| row.get("name"))
                    .is_some_and(|name| single_line(name).is_some())
        }) {
            return false;
        }
    }
    if let Some(headers) = config.get("inferenceCustomHeaders")
        && !headers.is_null()
    {
        let Some(headers) = headers.as_object() else {
            return false;
        };
        if !headers.values().all(Value::is_string) {
            return false;
        }
    }
    true
}

pub(super) fn claude_desktop_snapshot(config: Option<&Value>, exists: bool) -> Value {
    let config = config.filter(|value| value.is_object());
    let Some(config) = config else {
        return json!({"available":false});
    };
    let row = config.as_object().unwrap_or(&Map::new()).clone();
    let provider = row.get("inferenceProvider").and_then(Value::as_str);
    let base_url = row.get("inferenceGatewayBaseUrl").and_then(Value::as_str);
    let public_url = row
        .get("inferenceGatewayBaseUrl")
        .map(public_direct_api_url)
        .unwrap_or_default();
    let auth_scheme = row
        .get("inferenceGatewayAuthScheme")
        .and_then(Value::as_str)
        .unwrap_or("bearer");
    let credential_kind = row.get("inferenceCredentialKind").and_then(Value::as_str);
    let models = row.get("inferenceModels");
    let model_names: Vec<String> = models
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            row.as_str()
                .or_else(|| {
                    row.as_object()
                        .and_then(|row| row.get("name"))
                        .and_then(Value::as_str)
                })
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        })
        .collect();
    json!({
        "available": true,
        "config_exists": exists,
        "provider": provider,
        "gateway_configured": base_url.is_some_and(|value| !value.is_empty()),
        "gateway_url": (!public_url.is_empty()).then_some(Value::String(public_url)).unwrap_or(Value::Null),
        "auth_scheme": auth_scheme,
        "credential_kind": credential_kind,
        "credential_configured": row.get("inferenceGatewayApiKey").is_some_and(|value| value.is_string() && !value.as_str().unwrap_or_default().is_empty()),
        "models_configured": models.is_some_and(|value| match value {
            Value::Array(rows) => !rows.is_empty(),
            Value::Object(rows) => !rows.is_empty(),
            Value::String(text) => !text.is_empty(),
            _ => false,
        }),
        "model_names": model_names,
    })
}

pub(super) fn claude_developer_valid(value: &Value) -> bool {
    value.is_object()
        && value
            .get("allowDevTools")
            .is_none_or(|value| value.is_null() || value.is_boolean())
}

pub(super) fn claude_developer_snapshot(value: Option<&Value>, exists: bool) -> Value {
    let Some(value) = value.filter(|value| value.is_object()) else {
        return json!({"available":false});
    };
    json!({
        "available": true,
        "file_exists": exists,
        "developer_mode_enabled": value.get("allowDevTools") == Some(&Value::Bool(true)),
    })
}

pub(super) fn python_truthy_toml(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(value) => !value.is_empty(),
        toml::Value::Integer(value) => *value != 0,
        toml::Value::Float(value) => *value != 0.0,
        toml::Value::Boolean(value) => *value,
        toml::Value::Datetime(_) => true,
        toml::Value::Array(value) => !value.is_empty(),
        toml::Value::Table(value) => !value.is_empty(),
    }
}

pub(super) fn codex_config_valid(config: &toml::Table) -> bool {
    codex_config_errors(config).is_empty()
}

pub(super) fn codex_config_errors(config: &toml::Table) -> Vec<String> {
    let mut errors = Vec::new();
    let table = |key: &str| config.get(key).and_then(toml::Value::as_table);
    if config.contains_key("default_permissions")
        && (config.contains_key("sandbox_mode") || config.contains_key("sandbox_workspace_write"))
    {
        errors.push("Permissions conflict: this config contains both Legacy sandbox and Permission profile. Select one in Settings; Apply removes the other.".into());
    }
    if let Some(mode) = config.get("sandbox_mode")
        && !matches!(
            mode.as_str(),
            Some("read-only" | "workspace-write" | "danger-full-access")
        )
    {
        errors
            .push("sandbox_mode must be read-only, workspace-write, or danger-full-access".into());
    }
    if config.contains_key("sandbox_workspace_write") && table("sandbox_workspace_write").is_none()
    {
        errors.push("sandbox_workspace_write must be a TOML table or inline object".into());
    }
    if let Some(features) = table("features") {
        for key in super::CODEX_SUPPORTED_FEATURE_KEYS {
            if features.get(key).is_some_and(|value| !value.is_bool()) {
                errors.push(format!("features.{key} must be true or false"));
            }
        }
    } else if config.contains_key("features") {
        errors.push("features must be a TOML table".into());
    }
    if let Some(providers) = table("model_providers") {
        for (id, provider) in providers {
            if RESERVED_PROVIDER_IDS
                .iter()
                .any(|reserved| id.eq_ignore_ascii_case(reserved))
            {
                errors.push("A custom provider uses a reserved built-in provider id".into());
            }
            let Some(provider) = provider.as_table() else {
                errors.push("Each custom provider must be a TOML table".into());
                continue;
            };
            if provider
                .get("wire_api")
                .is_some_and(|value| value.as_str() != Some("responses"))
            {
                errors.push("A custom provider wire_api must be responses".into());
            }
            let command = provider.contains_key("auth");
            let env = provider.get("env_key").is_some_and(python_truthy_toml);
            let bearer = provider
                .get("experimental_bearer_token")
                .is_some_and(python_truthy_toml);
            let openai = provider
                .get("requires_openai_auth")
                .and_then(toml::Value::as_bool)
                == Some(true);
            if command && (env || bearer || openai) {
                errors.push("A custom provider command auth cannot be combined with env_key, bearer token, or requires_openai_auth".into());
            }
            if openai && (env || bearer) {
                errors.push("A custom provider requires_openai_auth cannot be combined with env_key or bearer token".into());
            }
            if env && bearer {
                errors
                    .push("A custom provider cannot define both env_key and a bearer token".into());
            }
        }
    } else if config.contains_key("model_providers") {
        errors.push("model_providers must be a TOML table".into());
    }
    if let Some(servers) = table("mcp_servers") {
        for server in servers.values() {
            let Some(server) = server.as_table() else {
                errors.push("Each MCP server must be a TOML table".into());
                continue;
            };
            let present = |key: &str| server.get(key).is_some_and(python_truthy_toml);
            if present("command") && present("url") {
                errors.push("An MCP server cannot define both command and url".into());
            }
        }
    } else if config.contains_key("mcp_servers") {
        errors.push("mcp_servers must be a TOML table".into());
    }
    errors
}

pub(super) fn codex_models(document: &Value) -> Vec<Value> {
    let providers = document.get("providers").and_then(Value::as_object);
    let Some(rows) = document.get("model_list").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for row in rows {
        let Some(row) = row.as_object() else { continue };
        let params = row.get("litellm_params").and_then(Value::as_object);
        let info = row.get("model_info").and_then(Value::as_object);
        let model = row
            .get("model_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if model.is_empty() {
            continue;
        }
        let provider_name = info
            .and_then(|info| info.get("provider"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let provider = providers.and_then(|providers| providers.get(provider_name));
        let model_enabled = info
            .and_then(|info| info.get("x-young-router-model-enabled"))
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                provider
                    .and_then(|provider| provider.get("enabled"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
            });
        let compaction = info.and_then(|info| {
            ["supports_responses_compaction", "supports_compaction"]
                .iter()
                .find_map(|key| info.get(*key).and_then(Value::as_bool))
        });
        result.push(json!({
            "model": model,
            "provider": provider_name,
            "deployment_id": info.and_then(|info| info.get("id")).and_then(Value::as_str).unwrap_or_default().trim(),
            "api_key_name": info.and_then(|info| info.get("api_key_name")).and_then(Value::as_str).unwrap_or_default().trim(),
            "order": params.and_then(|params| params.get("order")).cloned().unwrap_or(Value::Null),
            "upstream_model": params.and_then(|params| params.get("model")).and_then(Value::as_str).unwrap_or_default().trim(),
            "api_base": params.and_then(|params| params.get("api_base")).and_then(Value::as_str)
                .or_else(|| provider.and_then(|provider| provider.get("api_base")).and_then(Value::as_str))
                .unwrap_or_default().trim(),
            "upstream_url_surface": info.and_then(|info| info.get("upstream_url_surface")).and_then(Value::as_str).unwrap_or_default().trim().to_ascii_lowercase(),
            "mode": info.and_then(|info| info.get("mode")).and_then(Value::as_str).unwrap_or_default().trim().to_ascii_lowercase(),
            "model_enabled": model_enabled,
            "supports_responses_compaction": compaction,
        }));
    }
    result
}

pub(super) fn public_catalog_models(configured: &[Value], listing: &Value) -> Vec<String> {
    let allowed: std::collections::HashSet<_> = configured
        .iter()
        .filter_map(|row| row["model"].as_str().map(str::trim))
        .filter(|name| !name.is_empty())
        .collect();
    let mut names: Vec<String> = listing["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["id"].as_str())
        .map(str::trim)
        .filter(|name| allowed.contains(name))
        .map(str::to_owned)
        .collect();
    names.sort_by_key(|name| {
        let folded = name.to_ascii_lowercase();
        (if folded.contains("gpt") { 0 } else { 1 }, folded)
    });
    names.dedup();
    names
}

pub(super) fn catalog_is_usable(path: &Path) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value["models"].as_array().map(Vec::len))
        .unwrap_or(0)
        > 0
}

#[cfg(test)]
mod deployment_tests {
    use super::*;

    #[test]
    fn claude_deployment_selection_uses_aliases_and_preserves_unrelated_fields() {
        let current = json!({
            "env": {
                "KEEP_THIS": "value",
                "OLD_MODEL": "do-not-rewrite",
                "ANTHROPIC_API_KEY": "existing-key"
            },
            "hooks": {"PreToolUse": []},
            "futureField": {"keep": true}
        });
        let selected = claude_select_deployment(
            &current,
            &json!({
                "publicModel": " public-chat ",
                "baseUrl": " https://gateway.example.test/v1 ",
                "authToken": " synthetic-selection-token ",
                "ignored": true
            }),
        )
        .unwrap();
        assert_eq!(
            selected,
            json!({
                "env": {
                    "KEEP_THIS": "value",
                    "OLD_MODEL": "do-not-rewrite",
                    "ANTHROPIC_API_KEY": "existing-key",
                    "ANTHROPIC_MODEL": "public-chat",
                    "ANTHROPIC_BASE_URL": "https://gateway.example.test/v1",
                    "ANTHROPIC_AUTH_TOKEN": "synthetic-selection-token"
                },
                "hooks": {"PreToolUse": []},
                "futureField": {"keep": true},
                "model": "public-chat"
            })
        );
        let snapshot = claude_settings_snapshot(&selected, true, 2, Vec::new());
        assert_eq!(snapshot["model"], "public-chat");
        assert_eq!(snapshot["token_configured"], true);
        assert_eq!(snapshot["gateway_url"], "https://gateway.example.test/v1");
        assert!(!snapshot.to_string().contains("synthetic-selection-token"));

        let absent = claude_select_deployment(
            &selected,
            &json!({
                "model": "other-model",
                "base_url": "http://other.example.test",
                "authToken": null
            }),
        )
        .unwrap();
        assert_eq!(
            absent["env"]["ANTHROPIC_AUTH_TOKEN"],
            "synthetic-selection-token"
        );
        assert_eq!(
            claude_select_deployment(
                &current,
                &json!({
                    "model": null,
                    "public_model": "fallback",
                    "base_url": "http://example.test"
                })
            )
            .unwrap_err(),
            "deployment.model must be a non-empty string"
        );
    }

    #[test]
    fn claude_deployment_patch_trims_clears_and_rejects_non_public_fields() {
        let current = json!({
            "model": "old-model",
            "env": {
                "ANTHROPIC_MODEL": "old-model",
                "ANTHROPIC_BASE_URL": "https://old.example.test/v1",
                "KEEP_THIS": "value"
            },
            "futureField": {"keep": true}
        });
        let patched = claude_patch_deployment(
            &current,
            &json!({"model": " public-chat ", "base_url": " https://new.example.test/v1#fragment "}),
        )
        .unwrap();
        assert_eq!(patched["model"], "public-chat");
        assert_eq!(patched["env"]["ANTHROPIC_MODEL"], "public-chat");
        assert_eq!(
            patched["env"]["ANTHROPIC_BASE_URL"],
            "https://new.example.test/v1#fragment"
        );
        assert_eq!(patched["env"]["KEEP_THIS"], "value");
        assert_eq!(patched["futureField"], json!({"keep": true}));

        let cleared =
            claude_patch_deployment(&patched, &json!({"model": "   ", "base_url": "  "})).unwrap();
        assert!(cleared.get("model").is_none());
        assert!(cleared["env"].get("ANTHROPIC_MODEL").is_none());
        assert!(cleared["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert_eq!(cleared["env"]["KEEP_THIS"], "value");

        assert_eq!(
            claude_patch_deployment(
                &json!({"model": "m", "env": {"ANTHROPIC_MODEL": "m"}}),
                &json!({"model": ""})
            )
            .unwrap(),
            json!({})
        );
        for (deployment, message) in [
            (json!({}), "Unknown Claude deployment field"),
            (
                json!({"token": "synthetic-secret"}),
                "Unknown Claude deployment field",
            ),
            (
                json!({"baseUrl": "https://example.test"}),
                "Unknown Claude deployment field",
            ),
            (
                json!({"base_url": "not-a-url"}),
                "deployment.base_url must be an http or https URL",
            ),
            (
                json!({"base_url": "https://user:pass@example.test"}),
                "deployment.base_url must be an http or https URL",
            ),
            (
                json!({"model": null}),
                "deployment.model must be a single-line string",
            ),
            (
                json!({"model": "two\nlines"}),
                "deployment.model must be a single-line string",
            ),
            (
                json!({"base_url": 4}),
                "deployment.base_url must be a single-line string",
            ),
        ] {
            assert_eq!(
                claude_patch_deployment(&current, &deployment).unwrap_err(),
                message,
                "{deployment}"
            );
        }
    }
}
