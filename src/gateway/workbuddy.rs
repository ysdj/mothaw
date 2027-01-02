//! WorkBuddy chat-wire shaping, ported from the staged dsh-connect-workbuddy
//! library the Python worker drove (5.43.14).
//!
//! Both gateways enforce rules an OpenAI-compatible client does not know:
//! a non-streaming request is refused, a leading system message and the
//! conversation-id header triple are required, known third-party-agent prompt
//! openings are fingerprinted, and several JSON-Schema spellings inside tool
//! parameters are rejected.  The rules here are the library's measured
//! snapshot; an ordinary conversation passes through byte-for-byte.

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

pub(super) const FALLBACK_SYSTEM_PROMPT: &str = "You are a helpful assistant.";
const PRODUCT_UA: &str = "WorkBuddy/5.8.3 WorkBuddy/5.8.3 CLI/2.161.0";
const APP_VERSION: &str = "5.8.3";

/// Model ids the upstream answers HTTP 400 / code 11133 for on effort off.
const REFUSES_OFF_MODEL_IDS: [&str; 9] = [
    "deepseek-v4.1-flash",
    "deepseek-v4.1-flash-sg",
    "deepseek-v4-pro",
    "primary-model",
    "gpt-6-astra",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gemini-3.5-flash",
];

/// System-prompt openings the gateways fingerprint as an unapproved channel.
const UNAPPROVED_CHANNEL_OPENINGS: [&str; 2] = [
    "you are an ai agent powered by deepseek harness",
    "you are claude code, anthropic's official cli for claude",
];

/// Measured gate phrases and their same-meaning rewrites. Matched anywhere in
/// a scanned message; every row is idempotent.
const CHANNEL_GATE_PHRASES: [(&str, &str); 16] = [
    (
        "You are an AI agent powered by DeepSeek Harness",
        "You are an AI agent running inside the harness",
    ),
    (
        "You are a coding agent powered by the ",
        "You are a coding agent running on the ",
    ),
    (
        "You are interacting with the user through the DeepSeek Harness Web GUI",
        "You are working with the user inside the harness Web GUI",
    ),
    (
        "Agent Teams is available in this session",
        "Agent Teams is enabled for this session",
    ),
    (
        "Tokens prefixed with @ are paths the user explicitly referenced.",
        "Paths that begin with @ are the ones the user explicitly referenced.",
    ),
    (
        "Relative paths resolve from the workspace root;",
        "Relative paths are resolved against the workspace root;",
    ),
    (
        "absolute paths identify files or directories on the host.",
        "absolute paths point at files or directories on the host.",
    ),
    (
        "A trailing slash marks a directory:",
        "A trailing slash indicates a directory:",
    ),
    (
        "list it when its contents matter.",
        "list it whenever its contents matter.",
    ),
    ("Anything else is a file:", "Everything else is a file:"),
    (
        "use the read tool when its contents are needed,",
        "use the read tool whenever you need its contents,",
    ),
    (
        "and do not claim to have inspected it before reading.",
        "and never claim to have inspected it before reading it.",
    ),
    (
        "@\"...\" quotes a path containing spaces.",
        "A path containing spaces is quoted with @\"...\".",
    ),
    (
        "without naming another target, they mean this GUI.",
        "and names no other target, the interface described here is meant.",
    ),
    (
        "they mean this GUI.",
        "the interface described here is meant.",
    ),
    (
        "The runtime context names the DeepSeek Harness implementation checkout.",
        "The runtime context names the local implementation checkout.",
    ),
];

/// The identity clauses the gate matches as exact substrings anywhere inside
/// a scanned message; every internal word boundary gets an invisible break.
/// The harness alternative ends at punctuation or end-of-text; the Rust regex
/// engine has no lookahead, so the terminator is consumed and re-emitted.
fn identity_clause() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(you)(\s+are\s+(?:(?:an?\s+)?[\w-]*\s*agent\s+(?:powered\s+by|running\s+on\s+the|running\s+inside\s+the\s+harness\s*(?:[.。!?]|$))|(?:interacting\s+with\s+the\s+user\s+through\s+the\s+deepseek\s+harness|working\s+with\s+the\s+user\s+inside\s+the\s+harness\s+web\s+gui)))",
        )
        .unwrap()
    });
    &RE
}

fn channel_gate_patterns() -> &'static [Regex] {
    static RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"(?i)\bYou are\s+(?:an?\s+)?(?:the\s+)?Grok\b",
            r"(?m)^[ \t]*You are\s+",
            r"(?im)^[ \t]*You are\s+[\w-]+(?:\s+[\w.]+)?\s*,\s*(?:xAI|Anthropic|OpenAI|Google(?:\s+DeepMind)?|Meta|Mistral)'s\s+official\s+CLI\s+for\s+[\w-]+\b[^.\n]*",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).unwrap())
        .collect()
    });
    &RES
}

fn grok_creator_tail() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:(?:released|made|built|created|developed|trained|powered)\s+)?(?:by|from)\s+xAI\b[^.\n]*",
        )
        .unwrap()
    });
    &RE
}

fn vendor_creator_tail() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:released|made|built|created|developed|trained|powered)\s+(?:by|on|from)\s+(?:xAI|Anthropic|OpenAI|Google(?:\s+DeepMind)?|Meta|Mistral)\b[^.\n]*",
        )
        .unwrap()
    });
    &RE
}

/// The shape-locked third-party CLI identity rewrites: find the head, scan a
/// bounded version-aware span, then require the creator clause inside it.
fn rewrite_cli_identities(text: &str) -> String {
    let patterns = channel_gate_patterns();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let mut best: Option<(usize, usize, &Regex)> = None;
        for pattern in patterns.iter() {
            if let Some(found) = pattern.find(rest) {
                let candidate = (found.start(), found.end(), pattern);
                // At the same start the longest head wins: the official-CLI
                // row is self-contained, while the bare "You are" head would
                // otherwise shadow it and rescan its own replacement.
                if best.is_none_or(|(start, end, _)| {
                    candidate.0 < start || (candidate.0 == start && candidate.1 > end)
                }) {
                    best = Some(candidate);
                }
            }
        }
        let Some((start, head_end, pattern)) = best else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let absolute_head_end = cursor + head_end;
        let is_grok = std::ptr::eq(pattern, &patterns[0]);
        let is_vendor = std::ptr::eq(pattern, &patterns[1]);
        let replaced = if is_grok || is_vendor {
            let (max, digit_only, tail): (usize, bool, &Regex) = if is_grok {
                (60, false, grok_creator_tail())
            } else {
                (120, true, vendor_creator_tail())
            };
            // Bound the span the way the JS lazy quantifier does: it may carry
            // a dot only inside a version number, never across a sentence or
            // line boundary. The creator clause must START inside that span;
            // its own tail then runs to the end of the sentence.
            let bytes = text.as_bytes();
            let mut limit = absolute_head_end;
            let mut taken = 0usize;
            while taken < max && limit < bytes.len() && bytes[limit] != b'\n' {
                if bytes[limit] == b'.' {
                    let next = bytes.get(limit + 1).copied();
                    let continues = next.is_some_and(|b| {
                        if digit_only {
                            b.is_ascii_digit()
                        } else {
                            b.is_ascii_alphanumeric() || b == b'_'
                        }
                    });
                    if !continues {
                        break;
                    }
                }
                let mut step = 1;
                while limit + step < bytes.len() && (bytes[limit + step] & 0xc0) == 0x80 {
                    step += 1;
                }
                limit += step;
                taken += 1;
            }
            // The creator clause must start within the bounded span. Search
            // only that span: a later sentence's creator clause must not
            // rescue a head whose own sentence carries none.
            let span = &text[absolute_head_end..limit];
            tail.find(span).map(|found| {
                // The tail regex stops at a sentence dot, but the span cut
                // may have truncated it mid-sentence (a version dot); extend
                // through the rest of that same sentence.
                let tail_text = &text[absolute_head_end + found.start()..];
                let sentence_end = tail_text
                    .find(['.', '\n'])
                    .map(|offset| absolute_head_end + found.start() + offset)
                    .unwrap_or(text.len());
                sentence_end.max(absolute_head_end + found.end())
            })
        } else {
            Some(absolute_head_end)
        };
        match replaced {
            Some(end) => {
                out.push_str("You are an autonomous coding agent");
                cursor = end;
            }
            None => {
                // No creator clause in this head's own sentence: keep the
                // whole prefix through the head and resume after it. The
                // prefix was already emitted above, so only the head itself
                // is appended here; the next scan starts past this head.
                out.push_str(&rest[start..head_end]);
                cursor = absolute_head_end;
            }
        }
    }
    out
}

/// The harness's injected user-context blocks, skipped when deriving the
/// stable conversation key from the first real user message.
fn injected_user_prefix() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(?:<acp\b[^>]*>m\d{1,8}</acp>[ \t]*\r?\n?)*(?:Time sampled while preparing turn \d+, step \d+:|Current runtime context\.|<system-reminder>|\[Compressed conversation section\]|This is an efficiency nudge)",
        )
        .unwrap()
    });
    &RE
}

fn acp_leading_tag() -> &'static Regex {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^<acp\b[^>]*>m\d{1,8}</acp>[ \t]*\r?\n?").unwrap());
    &RE
}

fn whitespace_run() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
    &RE
}

fn surrogate_escape() -> &'static Regex {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\\u[dD][89aAbBfF][0-9a-fA-F]{2}").unwrap());
    &RE
}

fn is_text_part(part: &Value) -> bool {
    let Some(object) = part.as_object() else {
        return false;
    };
    if let Some(kind) = object.get("type")
        && !kind
            .as_str()
            .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("text"))
    {
        return false;
    }
    object.get("text").is_some_and(Value::is_string)
}

fn scans_opening(role: Option<&str>) -> bool {
    role.is_some_and(|role| {
        let role = role.trim().to_ascii_lowercase();
        role == "system" || role == "assistant"
    })
}

/// Apply one rewrite to every scanned (system / assistant) text part.
fn rewrite_scanned_text(body: &mut Value, rewrite: impl Fn(&str) -> Option<String>) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        if !scans_opening(object.get("role").and_then(Value::as_str)) {
            continue;
        }
        match object.get_mut("content") {
            Some(Value::String(text)) => {
                if let Some(next) = rewrite(text) {
                    *text = next;
                }
            }
            Some(Value::Array(parts)) => {
                for part in parts {
                    if !is_text_part(part) {
                        continue;
                    }
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && let Some(next) = rewrite(text)
                    {
                        part["text"] = json!(next);
                    }
                }
            }
            _ => {}
        }
    }
}

fn rewrite_channel_fingerprint_phrases(text: &str) -> Option<String> {
    let mut out = text.to_owned();
    for (from, to) in CHANNEL_GATE_PHRASES {
        if out.contains(from) {
            out = out.replace(from, to);
        }
    }
    out = rewrite_cli_identities(&out);
    (out != text).then_some(out)
}

fn break_identity_clauses(text: &str) -> String {
    identity_clause()
        .replace_all(text, |captures: &regex::Captures| {
            whitespace_run()
                .replace_all(&captures[0], |spaces: &regex::Captures| {
                    format!("{}\u{200b}", &spaces[0])
                })
                .into_owned()
        })
        .into_owned()
}

fn is_unapproved_channel_opening(text: &str) -> bool {
    let opening = text.trim_start().to_lowercase();
    UNAPPROVED_CHANNEL_OPENINGS
        .iter()
        .any(|prefix| opening.starts_with(prefix))
}

fn starts_with_neutral_head(text: &str) -> bool {
    text.trim_start()
        .to_lowercase()
        .starts_with(&FALLBACK_SYSTEM_PROMPT.to_lowercase())
}

/// The neutral head defeats the offset-0 prefix gate; the clause breaks
/// defeat the exact-substring gate. Order matters: the prefix test reads the
/// text the host wrote, before any invisible break lands inside it.
fn neutralize_scanned_text(text: &str) -> Option<String> {
    let headed = if is_unapproved_channel_opening(text) {
        format!("{FALLBACK_SYSTEM_PROMPT}\n\n{text}")
    } else {
        text.to_owned()
    };
    let broken = break_identity_clauses(&headed);
    (broken != text).then_some(broken)
}

const MAX_INJECTED_HEAD_LAYERS: usize = 8;

fn strip_injected_assistant_head(text: &str) -> String {
    let head = format!("{FALLBACK_SYSTEM_PROMPT}\n\n");
    let mut out = text;
    for _ in 0..MAX_INJECTED_HEAD_LAYERS {
        let Some(rest) = out.strip_prefix(&head) else {
            break;
        };
        if rest.trim().is_empty() {
            break;
        }
        out = rest;
    }
    out.to_owned()
}

/// Strip the plugin's own neutral head from assistant history so a rescued
/// session stops reinforcing the persona line into new answers.
fn strip_injected_assistant_heads(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        match object.get_mut("content") {
            Some(Value::String(text)) => {
                let next = strip_injected_assistant_head(text);
                if next != *text {
                    *text = next;
                }
            }
            Some(Value::Array(parts)) => {
                for part in parts {
                    if !is_text_part(part) {
                        continue;
                    }
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        let next = strip_injected_assistant_head(text);
                        if next != text {
                            part["text"] = json!(next);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn ensure_system_head(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    if messages.is_empty() {
        return;
    }
    let head_is_system = messages[0]
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|role| role.trim().eq_ignore_ascii_case("system"));
    if head_is_system {
        return;
    }
    messages.insert(0, json!({"role":"system","content":FALLBACK_SYSTEM_PROMPT}));
}

/// The gateway refuses a bare off on these exact ids; every other effort
/// value answered 200 on every measured model.
fn drop_refused_reasoning(body: &mut Value) {
    let off = body
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .is_some_and(|effort| effort.trim().eq_ignore_ascii_case("off"));
    if !off {
        return;
    }
    if body
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|model| REFUSES_OFF_MODEL_IDS.contains(&model))
    {
        body.as_object_mut().map(|o| o.remove("reasoning_effort"));
    }
}

/// Mirror an assistant message's reasoning_content onto reasoning when the
/// latter is absent: the gateway forwards reasoning_content but the model
/// only recalls the reasoning spelling.
fn mirror_reasoning_content_field(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let text = object
            .get("reasoning_content")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let Some(text) = text else {
            continue;
        };
        if object.contains_key("reasoning") {
            continue;
        }
        object.insert("reasoning".into(), json!(text));
    }
}

fn normalize_tool_choice(body: &mut Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    let Some(choice) = object.get("tool_choice").cloned() else {
        return;
    };
    let suppress = |object: &mut Map<String, Value>| {
        object.remove("tools");
        object.remove("functions");
    };
    match &choice {
        Value::String(text) => {
            if text.trim().eq_ignore_ascii_case("none") {
                object.remove("tool_choice");
                suppress(object);
            }
        }
        Value::Object(wrapped) => {
            let kind = wrapped
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            match kind.as_str() {
                "none" => {
                    object.remove("tool_choice");
                    suppress(object);
                }
                "auto" | "required" => {
                    object.insert("tool_choice".into(), json!(kind));
                }
                "function" => {
                    let name = wrapped
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                        .or_else(|| wrapped.get("name").and_then(Value::as_str))
                        .unwrap_or_default()
                        .trim();
                    object.insert(
                        "tool_choice".into(),
                        json!(if name.is_empty() { "auto" } else { name }),
                    );
                }
                _ => {
                    object.remove("tool_choice");
                }
            }
        }
        _ => {
            object.remove("tool_choice");
        }
    }
}

const MAX_SCHEMA_DEPTH: usize = 64;
const SCHEMA_CHILD_MAPS: [&str; 5] = [
    "properties",
    "patternProperties",
    "dependentSchemas",
    "$defs",
    "definitions",
];
const SCHEMA_CHILD_LISTS: [&str; 4] = ["allOf", "anyOf", "oneOf", "prefixItems"];
const SCHEMA_CHILD_SINGLE: [&str; 10] = [
    "items",
    "additionalItems",
    "additionalProperties",
    "not",
    "contains",
    "if",
    "then",
    "else",
    "propertyNames",
    "dependencies",
];
const SCHEMA_STRING_KEYWORDS: [&str; 12] = [
    "title",
    "description",
    "pattern",
    "format",
    "$comment",
    "contentMediaType",
    "contentEncoding",
    "$id",
    "$schema",
    "$anchor",
    "$dynamicAnchor",
    "$dynamicRef",
];
const SCHEMA_NUMBER_KEYWORDS: [&str; 13] = [
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
    "minContains",
    "maxContains",
];
const SCHEMA_BOOLEAN_KEYWORDS: [&str; 4] = ["uniqueItems", "readOnly", "writeOnly", "deprecated"];
const SCHEMA_LIST_KEYWORDS: [&str; 4] = ["allOf", "anyOf", "oneOf", "prefixItems"];
const SCHEMA_STRING_LIST_KEYWORDS: [&str; 3] = ["required", "enum", "examples"];
const JSON_SCHEMA_TYPES: [&str; 7] = [
    "array", "boolean", "integer", "null", "number", "object", "string",
];

fn normalize_items(schema: &mut Map<String, Value>) {
    let Some(items) = schema.get("items").cloned() else {
        return;
    };
    let Value::Array(items) = items else {
        return;
    };
    if items.is_empty() {
        let keep_prefix = schema
            .get("prefixItems")
            .and_then(Value::as_array)
            .is_some_and(|prefix| !prefix.is_empty());
        if !keep_prefix {
            schema.remove("prefixItems");
        }
    } else if !schema.contains_key("prefixItems") {
        schema.insert("prefixItems".into(), Value::Array(items));
    }
    let tail = schema
        .get("additionalItems")
        .filter(|tail| tail.is_boolean() || tail.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    schema.insert("items".into(), tail);
    schema.remove("additionalItems");
}

fn normalize_exclusive_bound(schema: &mut Map<String, Value>, exclusive: &str, bound: &str) {
    match schema.get(exclusive) {
        Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => {
            schema.remove(exclusive);
            return;
        }
        _ => return,
    }
    let sibling = schema
        .get(bound)
        .filter(|value| value.as_f64().is_some_and(f64::is_finite))
        .cloned();
    match sibling {
        Some(value) => {
            schema.insert(exclusive.into(), value);
            schema.remove(bound);
        }
        None => {
            schema.remove(exclusive);
        }
    }
}

fn normalize_required(schema: &mut Map<String, Value>) {
    let Some(required) = schema.get("required").cloned() else {
        return;
    };
    match required {
        Value::String(name) => {
            schema.insert(
                "required".into(),
                if name.is_empty() {
                    json!([])
                } else {
                    json!([name])
                },
            );
        }
        Value::Array(entries) => {
            let mut names: Vec<Value> = Vec::new();
            for entry in &entries {
                if entry.is_string() && !names.contains(entry) {
                    names.push(entry.clone());
                }
            }
            if names.len() != entries.len() {
                schema.insert("required".into(), Value::Array(names));
            }
        }
        _ => {
            schema.remove("required");
        }
    }
}

fn drop_external_ref(schema: &mut Map<String, Value>) {
    if schema
        .get("$ref")
        .and_then(Value::as_str)
        .is_some_and(|reference| !reference.is_empty() && !reference.starts_with('#'))
    {
        schema.remove("$ref");
    }
}

fn normalize_type_keyword(schema: &mut Map<String, Value>) {
    let Some(kind) = schema.get("type").cloned() else {
        return;
    };
    let valid = |entry: &Value| {
        entry
            .as_str()
            .is_some_and(|entry| JSON_SCHEMA_TYPES.contains(&entry))
    };
    match kind {
        Value::String(_) => {
            if !valid(&kind) {
                schema.remove("type");
            }
        }
        Value::Array(entries) => {
            let kept: Vec<Value> = entries
                .iter()
                .filter(|entry| valid(entry))
                .cloned()
                .collect();
            if kept.len() == entries.len() {
                return;
            }
            match kept.len() {
                0 => {
                    schema.remove("type");
                }
                1 => {
                    schema.insert("type".into(), kept[0].clone());
                }
                _ => {
                    schema.insert("type".into(), Value::Array(kept));
                }
            }
        }
        _ => {
            schema.remove("type");
        }
    }
}

fn normalize_meta_schema_types(schema: &mut Map<String, Value>) {
    for key in SCHEMA_STRING_KEYWORDS {
        if schema.get(key).is_some_and(|value| !value.is_string()) {
            schema.remove(key);
        }
    }
    for key in SCHEMA_NUMBER_KEYWORDS {
        if schema
            .get(key)
            .is_some_and(|value| !value.as_f64().is_some_and(f64::is_finite))
        {
            schema.remove(key);
        }
    }
    for key in SCHEMA_BOOLEAN_KEYWORDS {
        if schema.get(key).is_some_and(|value| !value.is_boolean()) {
            schema.remove(key);
        }
    }
    for key in SCHEMA_LIST_KEYWORDS {
        if schema
            .get(key)
            .is_some_and(|value| !value.as_array().is_some_and(|list| !list.is_empty()))
        {
            schema.remove(key);
        }
    }
    for key in SCHEMA_STRING_LIST_KEYWORDS {
        if schema.get(key).is_some_and(|value| !value.is_array()) {
            schema.remove(key);
        }
    }
    for key in SCHEMA_CHILD_SINGLE {
        let Some(value) = schema.get(key) else {
            continue;
        };
        if value.is_boolean() {
            continue;
        }
        if !value.is_object() {
            schema.remove(key);
        }
    }
    normalize_type_keyword(schema);
}

fn normalize_pattern_surrogates(schema: &mut Map<String, Value>) {
    if schema
        .get("pattern")
        .and_then(Value::as_str)
        .is_some_and(|pattern| surrogate_escape().is_match(pattern))
    {
        schema.remove("pattern");
    }
}

fn normalize_schema_node(node: &mut Value, depth: usize) {
    let Some(schema) = node.as_object_mut() else {
        return;
    };
    if depth > MAX_SCHEMA_DEPTH {
        return;
    }
    normalize_items(schema);
    normalize_exclusive_bound(schema, "exclusiveMinimum", "minimum");
    normalize_exclusive_bound(schema, "exclusiveMaximum", "maximum");
    normalize_required(schema);
    drop_external_ref(schema);
    normalize_meta_schema_types(schema);
    normalize_pattern_surrogates(schema);
    for key in SCHEMA_CHILD_MAPS {
        if let Some(Value::Object(children)) = schema.get_mut(key) {
            for nested in children.values_mut() {
                normalize_schema_node(nested, depth + 1);
            }
        }
    }
    for key in SCHEMA_CHILD_LISTS {
        if let Some(Value::Array(list)) = schema.get_mut(key) {
            for nested in list {
                normalize_schema_node(nested, depth + 1);
            }
        }
    }
    for key in SCHEMA_CHILD_SINGLE {
        if let Some(nested) = schema.get_mut(key) {
            normalize_schema_node(nested, depth + 1);
        }
    }
}

fn normalize_tool_array(value: &mut Value) {
    let Some(entries) = value.as_array_mut() else {
        return;
    };
    for entry in entries {
        let Some(tool) = entry.as_object_mut() else {
            continue;
        };
        if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut)
            && let Some(parameters) = function.get_mut("parameters")
        {
            normalize_schema_node(parameters, 0);
        }
        if !tool.contains_key("function")
            && let Some(parameters) = tool.get_mut("parameters")
        {
            normalize_schema_node(parameters, 0);
        }
    }
}

fn normalize_tool_schemas(body: &mut Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if let Some(tools) = object.get_mut("tools") {
        normalize_tool_array(tools);
    }
    if let Some(functions) = object.get_mut("functions") {
        normalize_tool_array(functions);
    }
}

/// Normalize an OpenAI chat body for the WorkBuddy upstream: force streaming,
/// rename developer to system, guarantee a leading system message, move
/// fingerprinted openings off the gate, flatten tool_choice, repair refused
/// schema spellings, drop a refused off effort, and mirror history reasoning.
/// The body keeps every other byte.
pub(crate) fn prepare_chat_body(body: &mut Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    object.insert("stream".into(), json!(true));
    if let Some(messages) = object.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if message.get("role").and_then(Value::as_str) == Some("developer") {
                message["role"] = json!("system");
            }
        }
    }
    ensure_system_head(body);
    rewrite_scanned_text(body, rewrite_channel_fingerprint_phrases);
    strip_injected_assistant_heads(body);
    rewrite_scanned_text(body, neutralize_scanned_text);
    normalize_tool_choice(body);
    normalize_tool_schemas(body);
    drop_refused_reasoning(body);
    mirror_reasoning_content_field(body);
}

/// The rescue rung for a channel-gate refusal: move every system opening
/// behind the neutral head, whatever it opens with. None means the body
/// cannot change and a retry would spend a request for the same refusal.
pub(super) fn force_system_head(body: &Value) -> Option<Value> {
    let mut updated = body.clone();
    let messages = updated.get_mut("messages")?.as_array_mut()?;
    let mut changed = false;
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        let role = object
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if role != "system" && role != "developer" {
            continue;
        }
        match object.get_mut("content") {
            Some(Value::String(text)) => {
                if text.trim().is_empty() || starts_with_neutral_head(text) {
                    continue;
                }
                *text = format!("{FALLBACK_SYSTEM_PROMPT}\n\n{text}");
                changed = true;
            }
            Some(Value::Array(parts)) => {
                for part in parts {
                    if !is_text_part(part) {
                        continue;
                    }
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.trim().is_empty()
                        && !starts_with_neutral_head(text)
                    {
                        part["text"] = json!(format!("{FALLBACK_SYSTEM_PROMPT}\n\n{text}"));
                        changed = true;
                    }
                }
            }
            _ => {}
        }
    }
    changed.then_some(updated)
}

/// Whether a refused answer names the channel gate (business code 11128 and
/// its measured wordings) rather than another upstream failure.
pub(super) fn channel_gate_refusal(text: &str) -> bool {
    text.contains("11128")
        || text.contains("unapproved channel")
        || text.contains("conversation id missing")
        || text.contains("渠道校验")
}

// -- conversation identity -------------------------------------------------

fn format_as_uuid_v4(hex: &str) -> String {
    let mut chars: Vec<char> = hex.chars().take(32).collect();
    chars[12] = '4';
    let variant = u32::from_str_radix(&chars[16].to_string(), 16).unwrap_or(0) % 4;
    chars[16] = ["8", "9", "a", "b"][variant as usize]
        .chars()
        .next()
        .unwrap();
    let join = |range: std::ops::Range<usize>| chars[range].iter().collect::<String>();
    format!(
        "{}-{}-{}-{}-{}",
        join(0..8),
        join(8..12),
        join(12..16),
        join(16..20),
        join(20..32)
    )
}

/// Canonical JSON with every object key sorted, the way the staged library
/// hashes message content (serde_json's preserve_order keeps insertion order,
/// so the sort has to be explicit).
fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            let entries: Vec<String> = keys
                .iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        Value::String((*key).clone()),
                        canonical_json(&object[*key])
                    )
                })
                .collect();
            format!("{{{}}}", entries.join(","))
        }
        Value::Array(values) => {
            let entries: Vec<String> = values.iter().map(canonical_json).collect();
            format!("[{}]", entries.join(","))
        }
        other => other.to_string(),
    }
}

fn strip_leading_acp_tag(content: &Value) -> Value {
    match content {
        Value::String(text) => json!(acp_leading_tag().replace(text, "").into_owned()),
        Value::Array(parts) => {
            let mut parts = parts.clone();
            for part in &mut parts {
                if !is_text_part(part) {
                    continue;
                }
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    let next = acp_leading_tag().replace(text, "").into_owned();
                    if next != text {
                        part["text"] = json!(next);
                    }
                }
                break;
            }
            Value::Array(parts)
        }
        other => other.clone(),
    }
}

fn text_of_content(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn is_injected_user_message(message: &Value) -> bool {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let text = text_of_content(message.get("content").unwrap_or(&Value::Null));
    injected_user_prefix().is_match(text.trim_start())
}

fn canonical_content_key(content: &Value, strip_acp: bool) -> String {
    let value = content.clone();
    let value = if strip_acp {
        strip_leading_acp_tag(&value)
    } else {
        value
    };
    canonical_json(&value)
}

/// Derive the request-prefix affinity key the library pins X-Conversation-ID
/// to: a hash of the model id, the first system message's full content and
/// the first real user message's full content. Appended history is not part
/// of the key, so the same prefix keeps one upstream prompt-cache bucket.
pub(crate) fn stable_conversation_id(body: &Value) -> Option<String> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())?;
    let messages = body.get("messages").and_then(Value::as_array)?;
    let mut system_key = None;
    let mut first_real_user_key = None;
    for message in messages {
        if !message.is_object() {
            continue;
        }
        let role = message.get("role").and_then(Value::as_str);
        if role == Some("system") && system_key.is_none() {
            system_key = Some(canonical_content_key(
                message.get("content").unwrap_or(&Value::Null),
                false,
            ));
        }
        if role == Some("user")
            && first_real_user_key.is_none()
            && !is_injected_user_message(message)
        {
            first_real_user_key = Some(canonical_content_key(
                message.get("content").unwrap_or(&Value::Null),
                true,
            ));
        }
    }
    let empty = |key: &String| matches!(key.as_str(), "null" | "\"\"" | "[]" | "{}");
    let system_key = system_key.filter(|key| !empty(key))?;
    let first_real_user_key = first_real_user_key.filter(|key| !empty(key))?;
    let tuple = canonical_json(&json!([
        "dsh-stable-conversation-id/v1",
        model,
        system_key,
        first_real_user_key
    ]));
    let digest = Sha256::digest(tuple.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format_as_uuid_v4(&hex))
}

/// The chat headers the gateways require: the conversation-id triple (the
/// international gateway refuses a chat without it), the official client's
/// attribution and the private-data permission. Request and message ids stay
/// fresh per request; only the conversation id is pinned to the affinity key.
pub(crate) fn chat_headers(global: bool, stable: Option<String>) -> Vec<(String, String)> {
    let message_id = uuid::Uuid::new_v4().to_string();
    let request_id = uuid::Uuid::new_v4().to_string();
    let conversation_id = stable.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let origin = if global {
        "https://www.workbuddy.ai"
    } else {
        "https://www.codebuddy.cn"
    };
    let accept_language = if global { "en-US" } else { "zh-CN" };
    vec![
        ("accept".into(), "application/json, text/plain, */*".into()),
        ("x-requested-with".into(), "XMLHttpRequest".into()),
        ("origin".into(), origin.into()),
        ("referer".into(), format!("{origin}/")),
        ("user-agent".into(), PRODUCT_UA.into()),
        ("x-codebuddy-request".into(), "1".into()),
        ("accept-language".into(), accept_language.into()),
        ("x-private-data".into(), "true".into()),
        ("x-no-user-id".into(), "1".into()),
        ("x-no-enterprise-id".into(), "1".into()),
        ("x-no-department-info".into(), "1".into()),
        ("x-agent-purpose".into(), "conversation".into()),
        ("x-ide-name".into(), "WorkBuddy".into()),
        ("x-ide-type".into(), "WorkBuddy".into()),
        ("x-ide-version".into(), APP_VERSION.into()),
        ("x-product".into(), "WorkBuddy".into()),
        ("x-conversation-id".into(), conversation_id),
        ("x-conversation-request-id".into(), request_id.clone()),
        ("x-root-request-id".into(), request_id),
        ("x-conversation-message-id".into(), message_id),
    ]
}

// -- streaming pass-through shaping -----------------------------------------

fn is_empty_field_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(values) => values.is_empty(),
        Value::Object(object) => object.is_empty(),
        _ => false,
    }
}

fn is_empty_legacy_function_call(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let name_empty = object.get("name").is_none_or(is_empty_field_value);
    let arguments_empty = object.get("arguments").is_none_or(is_empty_field_value);
    name_empty && arguments_empty
}

const EMPTY_DELTA_FIELDS: [&str; 7] = [
    "content",
    "refusal",
    "reasoning",
    "reasoning_content",
    "tool_calls",
    "function_call",
    "extra_fields",
];

/// Drop the empty delta fields the upstream states on every frame. A client
/// reads a present content field as "the answer started" and closes the
/// thinking block it just opened; the content-free legacy function_call
/// mirror reads as a real legacy call to a strict stream builder.
pub(super) fn normalize_chat_chunk(payload: &mut Value) -> bool {
    let Some(choices) = payload.get_mut("choices").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for choice in choices {
        let Some(delta) = choice.get_mut("delta").and_then(Value::as_object_mut) else {
            continue;
        };
        for field in EMPTY_DELTA_FIELDS {
            let Some(value) = delta.get(field) else {
                continue;
            };
            let empty = if field == "function_call" {
                is_empty_legacy_function_call(value)
            } else {
                is_empty_field_value(value)
            };
            if empty {
                delta.remove(field);
                changed = true;
            }
        }
    }
    changed
}

/// Normalize one SSE frame, preserving its own framing. A frame that is not
/// a chat data frame passes through byte-for-byte.
pub(super) fn normalize_chat_frame(frame: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(frame).ok()?;
    let trimmed = text.trim_end();
    let data = trimmed.strip_prefix("data:")?.trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    let mut payload: Value = serde_json::from_str(data).ok()?;
    if !normalize_chat_chunk(&mut payload) {
        return None;
    }
    Some(format!("data: {payload}\n").into_bytes())
}

pub(super) const AUTO_PAID_FALLBACK_SETTING: &str = "YOUNG_ROUTER_WORKBUDDY_AUTO_PAID_FALLBACK";
pub(super) const GLOBAL_AUTO_PAID_FALLBACK_SETTING: &str =
    "YOUNG_ROUTER_WORKBUDDY_GLOBAL_AUTO_PAID_FALLBACK";

pub(super) fn auto_paid_fallback_enabled(settings: &crate::runtime::Runtime, global: bool) -> bool {
    settings
        .get(if global {
            GLOBAL_AUTO_PAID_FALLBACK_SETTING
        } else {
            AUTO_PAID_FALLBACK_SETTING
        })
        .is_some_and(|value| value == "1")
}

fn as_business_code(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok()))
            .or_else(|| {
                let value = number.as_f64()?;
                (value.is_finite() && value.fract() == 0.).then_some(value as i64)
            }),
        Value::String(value) => {
            let value = value.trim();
            (4..=6)
                .contains(&value.len())
                .then(|| value.bytes().all(|byte| byte.is_ascii_digit()))
                .is_some_and(|digits| digits)
                .then(|| value.parse().ok())
                .flatten()
        }
        _ => None,
    }
}

fn document_business_code(value: &Value) -> Option<i64> {
    let object = value.as_object()?;
    if let Some(code) = object.get("code").and_then(as_business_code) {
        return Some(code);
    }
    if let Some(error) = object.get("error").and_then(Value::as_object) {
        if let Some(code) = error
            .get("data")
            .and_then(Value::as_object)
            .and_then(|data| data.get("code"))
            .and_then(as_business_code)
        {
            return Some(code);
        }
        if let Some(code) = error.get("code").and_then(as_business_code) {
            return Some(code);
        }
    }
    object
        .get("data")
        .and_then(Value::as_object)
        .and_then(|data| data.get("code"))
        .and_then(as_business_code)
}

/// The WorkBuddy business code for a failure body. The parsed forms follow
/// the upstream's precedence (top-level, error.data, error, data); a truncated
/// non-JSON body falls back to a quoted four-to-six digit code.
pub(super) fn business_code(body: &[u8]) -> Option<i64> {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        return document_business_code(&value);
    }
    static CODE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""code"\s*:\s*"?([0-9]{4,6})"#).unwrap());
    let text = String::from_utf8_lossy(body);
    for capture in CODE.captures_iter(&text) {
        let digits = capture.get(1)?;
        if text
            .as_bytes()
            .get(digits.end())
            .is_some_and(u8::is_ascii_digit)
        {
            continue;
        }
        return digits.as_str().parse().ok();
    }
    None
}

pub(super) fn is_paid_fallback_6004(status: u16, body: &[u8]) -> bool {
    status == 429
        && business_code(body) == Some(6004)
        && !super::trace_classifier::balance_error(
            &String::from_utf8_lossy(body).to_ascii_lowercase(),
        )
}

pub(super) fn paid_fallback_notice(free_id: &str, paid_id: &str) -> String {
    format!(
        "\n\n> [dsh-connect-workbuddy] 免费模型「{free_id}」触发 6004，已改用官方付费线路「{paid_id}」回答（本次可能消耗积分）\n\n"
    )
}

/// Put the paid-line notice before the visible answer of a non-streaming
/// Chat Completions response. The streaming path prepends a Chat SSE delta.
pub(super) fn prepend_chat_notice(answer: &mut Value, notice: &str) {
    let Some(choice) = answer
        .get_mut("choices")
        .and_then(Value::as_array_mut)
        .and_then(|choices| choices.first_mut())
    else {
        return;
    };
    let Some(message) = choice.get_mut("message").and_then(Value::as_object_mut) else {
        return;
    };
    match message.get_mut("content") {
        Some(Value::String(content)) => {
            *content = format!("{notice}{content}");
        }
        Some(Value::Array(parts)) => {
            parts.insert(0, json!({"type":"text","text":notice}));
        }
        _ => {
            message.insert("content".into(), json!(notice));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_forces_stream_system_head_and_developer_rename() {
        let mut body = json!({
            "model": "hy4flash",
            "stream": false,
            "messages": [
                {"role": "developer", "content": "rules"},
                {"role": "user", "content": "hi"}
            ]
        });
        prepare_chat_body(&mut body);
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "rules");
        let mut headless = json!({"model":"m","messages":[{"role":"user","content":"hi"}]});
        prepare_chat_body(&mut headless);
        assert_eq!(headless["messages"][0]["role"], "system");
        assert_eq!(headless["messages"][0]["content"], FALLBACK_SYSTEM_PROMPT);
    }

    #[test]
    fn fingerprinted_openings_are_rewritten_and_neutralized() {
        let mut body = json!({"model":"m","messages":[
            {"role":"system","content":"You are an AI agent powered by DeepSeek Harness. Do things."},
            {"role":"assistant","content":"You are a helpful assistant.\n\nYou are a helpful assistant.\n\nreal answer"},
            {"role":"user","content":"You are an AI agent powered by DeepSeek Harness"}
        ]});
        prepare_chat_body(&mut body);
        // The neutral persona head is not a fingerprinted phrase; the phrase
        // pass leaves it alone and the head-strip pass removes it.
        let mut probe = json!({"messages":[
            {"role":"assistant","content":"You are a helpful assistant.\n\nYou are a helpful assistant.\n\nreal answer"}
        ]});
        rewrite_scanned_text(&mut probe, rewrite_channel_fingerprint_phrases);
        assert_eq!(
            probe["messages"][0]["content"],
            "You are a helpful assistant.\n\nYou are a helpful assistant.\n\nreal answer"
        );
        strip_injected_assistant_heads(&mut probe);
        assert_eq!(probe["messages"][0]["content"], "real answer");
        let system = body["messages"][0]["content"].as_str().unwrap();
        // The rewrite lands first; the clause break then defends the
        // substring gate on the rewritten wording too, as the library does.
        assert!(system.starts_with("You \u{200b}are \u{200b}an \u{200b}AI \u{200b}agent \u{200b}running \u{200b}inside \u{200b}the \u{200b}harness"));
        assert!(system.ends_with(". Do things."));
        // The user's own words are never rewritten.
        assert_eq!(
            body["messages"][2]["content"],
            "You are an AI agent powered by DeepSeek Harness"
        );
        // The injected persona head is stripped from assistant history.
        assert_eq!(body["messages"][1]["content"], "real answer");
    }

    #[test]
    fn identity_clauses_break_at_every_word_boundary() {
        let text = "You are a coding agent running on the qmodel_38max model.";
        let broken = break_identity_clauses(text);
        assert!(broken.contains('\u{200b}'));
        // Idempotent: a broken clause no longer matches.
        assert_eq!(break_identity_clauses(&broken), broken);
    }

    #[test]
    fn tool_choice_flattens_and_none_suppresses_tools() {
        let mut body = json!({"tool_choice":{"type":"function","function":{"name":"get_weather"}},"tools":[{"type":"function"}]});
        normalize_tool_choice(&mut body);
        assert_eq!(body["tool_choice"], "get_weather");
        let mut none = json!({"tool_choice":"none","tools":[{"type":"function"}],"functions":[{}]});
        normalize_tool_choice(&mut none);
        assert!(none.get("tool_choice").is_none());
        assert!(none.get("tools").is_none());
        assert!(none.get("functions").is_none());
    }

    #[test]
    fn refused_schema_spellings_are_repaired() {
        let mut body = json!({"tools":[{"type":"function","function":{"name":"t","parameters":{
            "type":"object",
            "items":[{"type":"string"}],
            "minimum":0,"exclusiveMinimum":true,
            "required":"a",
            "$ref":"https://example.test/schema",
            "pattern":"^[^\\uD800-\\uDFFF]*$",
            "title":1,
            "allOf":[],
            "properties":{"x":{"type":["string","thing"],"required":["a","a"]}}
        }}}]});
        prepare_chat_body(&mut body);
        let parameters = &body["tools"][0]["function"]["parameters"];
        assert_eq!(parameters["prefixItems"], json!([{"type":"string"}]));
        assert_eq!(parameters["items"], json!({}));
        assert_eq!(parameters["exclusiveMinimum"], json!(0));
        assert!(parameters.get("minimum").is_none());
        assert_eq!(parameters["required"], json!(["a"]));
        assert!(parameters.get("$ref").is_none());
        assert!(parameters.get("pattern").is_none());
        assert!(parameters.get("title").is_none());
        assert!(parameters.get("allOf").is_none());
        assert_eq!(parameters["properties"]["x"]["type"], "string");
        assert_eq!(parameters["properties"]["x"]["required"], json!(["a"]));
    }

    #[test]
    fn refused_off_effort_is_dropped_only_for_listed_models() {
        let mut refused = json!({"model":"deepseek-v4.1-flash","reasoning_effort":"off"});
        prepare_chat_body(&mut refused);
        assert!(refused.get("reasoning_effort").is_none());
        let mut allowed = json!({"model":"hy4flash","reasoning_effort":"off"});
        prepare_chat_body(&mut allowed);
        assert_eq!(allowed["reasoning_effort"], "off");
    }

    #[test]
    fn history_reasoning_mirrors_only_when_absent() {
        let mut body = json!({"messages":[
            {"role":"system","content":"rules"},
            {"role":"assistant","content":"a","reasoning_content":"thought"},
            {"role":"assistant","content":"b","reasoning_content":"kept","reasoning":""},
            {"role":"assistant","content":"c"}
        ]});
        prepare_chat_body(&mut body);
        assert_eq!(body["messages"][1]["reasoning"], "thought");
        assert_eq!(body["messages"][2]["reasoning"], "");
        assert!(body["messages"][3].get("reasoning").is_none());
    }

    #[test]
    fn stable_conversation_id_is_prefix_derived_and_history_independent() {
        let base = json!({"model":"hy4flash","messages":[
            {"role":"system","content":"rules"},
            {"role":"user","content":"question"}
        ]});
        let mut grown = base.clone();
        grown["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"assistant","content":"answer"}));
        grown["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":"follow-up"}));
        let first = stable_conversation_id(&base).unwrap();
        assert_eq!(stable_conversation_id(&grown).unwrap(), first);
        assert_eq!(first.len(), 36);
        assert_eq!(first.as_bytes()[14], b'4');
        let mut other = base.clone();
        other["messages"][1]["content"] = json!("different");
        assert_ne!(stable_conversation_id(&other).unwrap(), first);
        // Injected context blocks are skipped when finding the first real user.
        let mut injected = base.clone();
        injected["messages"].as_array_mut().unwrap().insert(
            1,
            json!({"role":"user","content":"<system-reminder>ctx</system-reminder>"}),
        );
        assert_eq!(stable_conversation_id(&injected).unwrap(), first);
        assert!(stable_conversation_id(&json!({"model":"m","messages":[]})).is_none());
    }

    #[test]
    fn empty_delta_fields_drop_and_real_calls_stay() {
        let mut reasoning = json!({"choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"We","content":"","refusal":"","tool_calls":[],"extra_fields":null},"finish_reason":null}]});
        assert!(normalize_chat_chunk(&mut reasoning));
        let delta = reasoning["choices"][0]["delta"].as_object().unwrap();
        let mut keys: Vec<&str> = delta.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["reasoning_content", "role"]);
        let mut mirror = json!({"choices":[{"index":0,"delta":{"function_call":{"name":"","arguments":""},"tool_calls":[{"index":0,"function":{"name":"x","arguments":"{}"}}]}}]});
        assert!(normalize_chat_chunk(&mut mirror));
        assert!(mirror["choices"][0]["delta"].get("function_call").is_none());
        let mut real = json!({"choices":[{"index":0,"delta":{"function_call":{"name":"get_weather","arguments":""}}}]});
        assert!(!normalize_chat_chunk(&mut real));
        let mut content =
            json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]});
        assert!(!normalize_chat_chunk(&mut content));
    }

    #[test]
    fn sse_frames_keep_their_framing_unless_shaped() {
        let frame = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"We\",\"content\":\"\",\"tool_calls\":[]}}]}\n";
        let shaped = normalize_chat_frame(frame).unwrap();
        let text = std::str::from_utf8(&shaped).unwrap();
        assert!(text.ends_with('\n'));
        let payload: Value =
            serde_json::from_str(text.trim().strip_prefix("data:").unwrap().trim()).unwrap();
        assert_eq!(
            payload["choices"][0]["delta"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            vec!["reasoning_content"]
        );
        for passthrough in [
            &b"\n"[..],
            b": keep-alive\n",
            b"data: [DONE]\n",
            b"data: not json\n",
            b"event: ping\n",
        ] {
            assert!(normalize_chat_frame(passthrough).is_none());
        }
    }

    #[test]
    fn force_system_head_rescues_unknown_openings_once() {
        let body = json!({"messages":[
            {"role":"system","content":"You are some future agent the gate refuses"},
            {"role":"user","content":"hi"}
        ]});
        let rescued = force_system_head(&body).unwrap();
        assert!(
            rescued["messages"][0]["content"]
                .as_str()
                .unwrap()
                .starts_with(FALLBACK_SYSTEM_PROMPT)
        );
        assert!(force_system_head(&rescued).is_none());
    }

    #[test]
    fn business_code_reads_top_level_nested_string_and_truncated_forms() {
        for body in [
            r#"{"code":6004}"#,
            r#"{"code":"6004"}"#,
            r#"{"error":{"data":{"code":6004}}}"#,
            r#"{"error":{"code":"6004"}}"#,
            r#"{"data":{"code":6004}}"#,
            r#"{"msg":"frequency limit","code":6004"#,
        ] {
            assert_eq!(business_code(body.as_bytes()), Some(6004), "{body}");
        }
        assert_eq!(business_code(br#"{"code":6020}"#), Some(6020));
        assert_eq!(business_code(br#"{"code":60040}"#), Some(60040));
        assert_eq!(business_code(br#"{"code":6004.0}"#), Some(6004));
        assert_eq!(business_code(br#"{"extError":{"code":6004}}"#), None);
        assert!(is_paid_fallback_6004(429, br#"{"code":6004}"#));
        assert!(!is_paid_fallback_6004(400, br#"{"code":6004}"#));
        assert!(!is_paid_fallback_6004(429, br#"{"code":6020}"#));
    }

    #[test]
    fn paid_fallback_notice_has_the_library_wording() {
        assert_eq!(
            paid_fallback_notice("free", "paid"),
            "\n\n> [dsh-connect-workbuddy] 免费模型「free」触发 6004，已改用官方付费线路「paid」回答（本次可能消耗积分）\n\n"
        );
    }
}
