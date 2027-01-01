use axum::http::HeaderMap;
use serde::de::{Deserialize, MapAccess, SeqAccess, Visitor};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[path = "codex_workspace.rs"]
pub(super) mod codex_workspace;

const CLEANUP_KEY: &str = "codex_descendant_cleanup";
const CLEANUP_ENV: &str = "YOUNG_ROUTER_CODEX_DESCENDANT_CLEANUP";
const PROGRESS_ENV: &str = "YOUNG_ROUTER_CODEX_COMMENTARY_DISCIPLINE";
const DESCENDANT_LIFECYCLE_TOOLS: [&str; 3] = ["followup_task", "interrupt_agent", "spawn_agent"];
const LIFECYCLE_LOOP_TOOLS: [&str; 4] = [
    "followup_task",
    "interrupt_agent",
    "spawn_agent",
    "list_agents",
];
const LOOP_THRESHOLD: usize = 5;
const LOOP_EXHAUSTED_THRESHOLD: usize = 10;
const INTERRUPTED_RECOVERY_MESSAGE: &str = "A previously running child agent was interrupted when this Codex session stopped. Resume the existing child with collaboration.followup_task using its exact agent path and ask it to continue its original assignment. Then call list_agents again and collect the child's result before answering. Do not create a duplicate child with spawn_agent.";
const LOOP_RECOVERY_MESSAGE: &str = "The recent tool results repeat an earlier result or return an edit to a previous version. Compare the current state with the user's requested deliverable and use the evidence already collected to finish it. For remaining file edits, inspect the affected current contents and, when apply_patch is available, combine related replacements into one patch with multiple hunks or file sections. After a patch context mismatch, re-read the affected files and rebuild the remaining edits against their current contents. The tools remain available to complete and verify the work. Once the requested deliverable is verified, return the result.";
const LEGACY_LOOP_RECOVERY_MESSAGE: &str = "The recent tool results repeat an earlier result or return an edit to a previous version. Use the evidence already collected. Compare the current state with the user's requested deliverable. If anything is missing, take a different concrete step to finish or verify it; the tools remain available. If the requirements are already met, deliver the result now instead of repeating checks or polishing the same wording.";
const ALTERNATING_TOOL_LOOP_HINT: &str = "The same two tool calls have alternated three times with unchanged results. Try a different approach for this step and continue the user's original task. All tools remain available.";
const PROGRESS_LOOP_RECOVERY_MESSAGE: &str = "The previous two responses contained only progress commentary and no tool call. Treat that as a stalled turn. Use the available tools to complete or verify the user's request now; do not send another progress-only response. If the requested work is complete, return the result.";
pub(super) const REQUIRED_CALL_CONTINUATION_MESSAGE: &str = "The task is unfinished. The turn still requires a tool call before it can finish, so continue the original request from the progress so far.";
pub(super) const WAIT_AGENT_CONTINUATION_MESSAGE: &str = "A child agent is still running. Call wait_agent before ending the turn so its result can be received. A timed-out wait may yield the turn; Codex will resume it when the child reports back.";
const INTERNAL_CONTEXT_PREFIXES: [&str; 11] = [
    "another language model started to solve this problem",
    "<codex_internal_context",
    "<environment_context>",
    "<permissions instructions>",
    "<app-context>",
    "<collaboration_mode>",
    "<skills_instructions>",
    "<plugins_instructions>",
    "<skill>",
    "<subagent_notification>",
    "<send_user_message_question_reply>",
];
const ROOT_MARKER: &str = "You are `/root`, the primary agent";
const SUBAGENT_MARKER: &str = "You are `/root/";
const GENERIC_AGENT_MARKER: &str =
    "You are an agent in a team of agents collaborating to complete a task.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Failure {
    pub message: String,
}

// Python's ``object_pairs_hook`` rejects duplicate JSON keys. serde_json's
// Value silently keeps the last one, so parse the small lifecycle transcript
// through this strict intermediate representation instead.
#[derive(Debug)]
enum StrictJson {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<Self>),
    Object(Vec<(String, Self)>),
}

impl<'de> Deserialize<'de> for StrictJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StrictVisitor;

        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictJson;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("strict JSON")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(StrictJson::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(StrictJson::Number(value.into()))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(StrictJson::Number(value.into()))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(StrictJson::Number)
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StrictJson::String(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(StrictJson::String(value))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJson::Null)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJson::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                StrictJson::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut values: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut result = Vec::new();
                while let Some(value) = values.next_element::<StrictJson>()? {
                    result.push(value);
                }
                Ok(StrictJson::Array(result))
            }

            fn visit_map<A>(self, mut values: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut result = Vec::new();
                let mut seen = HashSet::new();
                while let Some(key) = values.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom("duplicate JSON field"));
                    }
                    result.push((key, values.next_value::<StrictJson>()?));
                }
                Ok(StrictJson::Object(result))
            }
        }

        deserializer.deserialize_any(StrictVisitor)
    }
}

impl From<StrictJson> for Value {
    fn from(value: StrictJson) -> Self {
        match value {
            StrictJson::Null => Value::Null,
            StrictJson::Bool(value) => Value::Bool(value),
            StrictJson::Number(value) => Value::Number(value),
            StrictJson::String(value) => Value::String(value),
            StrictJson::Array(values) => {
                Value::Array(values.into_iter().map(Value::from).collect())
            }
            StrictJson::Object(values) => Value::Object(
                values
                    .into_iter()
                    .map(|(key, value)| (key, Value::from(value)))
                    .collect(),
            ),
        }
    }
}

pub(super) fn strict_json(text: &str) -> Option<Value> {
    serde_json::from_str::<StrictJson>(text)
        .ok()
        .map(Value::from)
}

fn message_text(item: &Value) -> String {
    if let Some(text) = item["content"].as_str() {
        return text.to_owned();
    }
    item["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| {
            part["text"]
                .as_str()
                .or_else(|| part["input_text"].as_str())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_output_text(output: &Value) -> String {
    if let Some(text) = output.as_str() {
        return text.to_owned();
    }
    output
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| {
            part["text"]
                .as_str()
                .or_else(|| part["input_text"].as_str())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_name(item: &Value) -> Option<&str> {
    item["function"]["name"]
        .as_str()
        .or_else(|| item["name"].as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn call_arguments(item: &Value) -> Option<Value> {
    if item["arguments"].is_object() {
        return Some(item["arguments"].clone());
    }
    serde_json::from_str::<Value>(item["arguments"].as_str()?)
        .ok()
        .filter(Value::is_object)
}

fn list_agents_covers_root(item: &Value) -> bool {
    let Some(arguments) = call_arguments(item) else {
        return false;
    };
    arguments
        .get("path_prefix")
        .is_none_or(|prefix| prefix == "/root")
}

fn is_descendant_final_message(item: &Value) -> bool {
    item["type"] == "agent_message"
        && item["recipient"] == "/root"
        && item["author"]
            .as_str()
            .is_some_and(|author| author.starts_with("/root/"))
        && message_text(item)
            .lines()
            .next()
            .is_some_and(|line| line.trim() == "Message Type: FINAL_ANSWER")
}

fn lifted_image_part_kind(text: &str) -> Option<&'static str> {
    let stripped = text.trim();
    if is_lifted_tool_result_reference(stripped) {
        return Some("reference");
    }
    if let Some((first, remainder)) = stripped.split_once('\n')
        && is_lifted_tool_result_reference(first)
    {
        return is_image_context_placeholder(remainder.trim_start())
            .then_some("reference_and_image_context");
    }
    is_image_context_placeholder(stripped).then_some("image_context")
}

fn is_lifted_tool_result_reference(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("Tool result ") else {
        return false;
    };
    let Some((call_id, image)) = rest.split_once(", image ") else {
        return false;
    };
    !call_id.is_empty()
        && !call_id.contains(['\n', ','])
        && image.ends_with('.')
        && image[..image.len() - 1]
            .chars()
            .all(|character| character.is_ascii_digit())
        && !image[..image.len() - 1].is_empty()
}

fn is_image_context_placeholder(text: &str) -> bool {
    let text = text.trim_start();
    if let Some(rest) = text.strip_prefix("[图片 IMG-") {
        let Some(space) = rest.find(' ') else {
            return false;
        };
        let body = &rest[space + 1..];
        return rest[..space].len() >= 3
            && rest[..space]
                .chars()
                .all(|character| character.is_ascii_digit())
            && ["已省略", "已提供", "未重复提供", "取回的原图"]
                .iter()
                .any(|kind| {
                    body.contains(&format!("{kind}｜")) || body.contains(&format!("{kind}]"))
                });
    }
    if let Some(rest) = text.strip_prefix("[Image IMG-") {
        let Some(space) = rest.find(' ') else {
            return false;
        };
        let body = &rest[space + 1..];
        return rest[..space].len() >= 3
            && rest[..space]
                .chars()
                .all(|character| character.is_ascii_digit())
            && ["omitted", "provided", "not repeated", "fetched original"]
                .iter()
                .any(|kind| {
                    body.contains(&format!("{kind} |")) || body.contains(&format!("{kind}]"))
                });
    }
    for (prefix, marker) in [("[IMG-", " 的原图："), ("[original of IMG-", ":")] {
        if let Some(rest) = text.strip_prefix(prefix) {
            let Some(marker_at) = rest.find(marker) else {
                return false;
            };
            return rest[..marker_at].len() >= 3
                && rest[..marker_at]
                    .chars()
                    .all(|character| character.is_ascii_digit())
                && rest[marker_at + marker.len()..].contains(']');
        }
    }
    false
}

fn synthetic_user_message(item: &Value, final_authors: &HashSet<String>) -> bool {
    let item_id = item["id"].as_str();
    if item["type"] == "agent_message"
        || item_id.is_some_and(|id| id.starts_with("amsg_") || final_authors.contains(id))
    {
        return true;
    }
    let text = message_text(item).trim().to_ascii_lowercase();
    if INTERNAL_CONTEXT_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix))
    {
        return true;
    }
    let Some(content) = item["content"].as_array().filter(|parts| !parts.is_empty()) else {
        return false;
    };
    let mut saw_image = false;
    let mut saw_reference = false;
    let mut saw_image_context = false;
    for part in content {
        if !part.is_object() {
            return false;
        }
        if matches!(part["type"].as_str(), Some("input_image" | "image_url")) {
            saw_image = true;
            continue;
        }
        let Some(kind) = part["text"].as_str().and_then(lifted_image_part_kind) else {
            return false;
        };
        saw_reference |= matches!(kind, "reference" | "reference_and_image_context");
        saw_image_context |= matches!(kind, "image_context" | "reference_and_image_context");
    }
    saw_reference && (saw_image || saw_image_context)
}

pub(super) fn user_message_starts_turn(item: &Value, final_authors: &HashSet<String>) -> bool {
    if item["role"]
        .as_str()
        .is_none_or(|role| !role.eq_ignore_ascii_case("user"))
    {
        return false;
    }
    !synthetic_user_message(item, final_authors)
}

fn is_regex_word(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

fn is_python_regex_space(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\u{1c}'..='\u{1f}')
}

fn strip_ascii_case_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut chars = text.chars();
    for expected in prefix.chars() {
        if !chars.next()?.eq_ignore_ascii_case(&expected) {
            return None;
        }
    }
    Some(chars.as_str())
}

/// Mirror the original opening-tag scan, which runs the case-insensitive
/// regex `\bsource\s*=\s*(?:"(?:goal|user_goal)"|'(?:goal|user_goal)')` over
/// the text up to and including the first `>`.
pub(super) fn goal_context_source_in_opening_tag(header: &str) -> bool {
    for (index, _) in header.char_indices() {
        if header[..index]
            .chars()
            .next_back()
            .is_some_and(is_regex_word)
        {
            continue;
        }
        let Some(rest) = strip_ascii_case_prefix(&header[index..], "source") else {
            continue;
        };
        let Some(rest) = rest
            .trim_start_matches(is_python_regex_space)
            .strip_prefix('=')
        else {
            continue;
        };
        let rest = rest.trim_start_matches(is_python_regex_space);
        let Some(quote) = rest
            .chars()
            .next()
            .filter(|quote| matches!(*quote, '"' | '\''))
        else {
            continue;
        };
        let rest = &rest[quote.len_utf8()..];
        for value in ["user_goal", "goal"] {
            if strip_ascii_case_prefix(rest, value).is_some_and(|after| after.starts_with(quote)) {
                return true;
            }
        }
    }
    false
}

/// Whether a replay item starts a fresh loop-evidence segment.
///
/// Besides ordinary user turns, Codex's goal-loop harness re-sends an active
/// thread as `<codex_internal_context source="goal|user_goal">`. That message
/// is turn-internal for descendant cleanup, but it begins a new loop-evidence
/// segment so the previous turn's completed lifecycle cycle cannot exhaust it.
fn loop_evidence_starts_segment(item: &Value) -> bool {
    if !item.is_object() {
        return false;
    }
    let is_user = item["role"]
        .as_str()
        .is_some_and(|role| role.eq_ignore_ascii_case("user"));
    if is_user && !synthetic_user_message(item, &HashSet::new()) {
        return true;
    }
    if !is_user {
        return false;
    }
    let text = message_text(item);
    let text = text.trim_start();
    const OPENING: &[u8] = b"<codex_internal_context";
    if !text
        .as_bytes()
        .get(..OPENING.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(OPENING))
    {
        return false;
    }
    let Some(opening_end) = text.find('>') else {
        return false;
    };
    goal_context_source_in_opening_tag(&text[..=opening_end])
}

fn agent_identity(text: &str, mut is_root: Option<bool>) -> Option<bool> {
    let markers = [
        (text.rfind(ROOT_MARKER), Some(true)),
        (text.rfind(SUBAGENT_MARKER), Some(false)),
        (text.rfind(GENERIC_AGENT_MARKER), Some(false)),
    ];
    if let Some((_, identity)) = markers
        .into_iter()
        .filter_map(|(position, identity)| position.map(|position| (position, identity)))
        .max_by_key(|(position, _)| *position)
    {
        is_root = identity;
    }
    is_root
}

fn request_is_root_agent(body: &Value) -> bool {
    let Some(items) = body["input"].as_array() else {
        return false;
    };
    let mut is_root = None;
    for item in items {
        if !matches!(item["role"].as_str(), Some("developer" | "system")) {
            continue;
        }
        is_root = agent_identity(&message_text(item), is_root);
    }
    if is_root.is_none()
        && let Some(instructions) = body["instructions"].as_str()
    {
        is_root = agent_identity(instructions, None);
    }
    is_root == Some(true)
}

fn declared_tools(body: &Value) -> Vec<&Value> {
    let mut tools = Vec::new();
    fn visit<'a>(tool: &'a Value, tools: &mut Vec<&'a Value>) {
        if !tool.is_object() {
            return;
        }
        tools.push(tool);
        if let Some(children) = tool["tools"].as_array() {
            for child in children {
                visit(child, tools);
            }
        }
    }
    for tool in body["tools"].as_array().into_iter().flatten() {
        visit(tool, &mut tools);
    }
    for item in body["input"].as_array().into_iter().flatten() {
        if item["type"] == "additional_tools" {
            for tool in item["tools"].as_array().into_iter().flatten() {
                visit(tool, &mut tools);
            }
        } else if item["type"] == "tool_search_output" {
            for tool in item["tools"].as_array().into_iter().flatten() {
                visit(tool, &mut tools);
            }
        }
    }
    tools
}

pub(super) fn declared_tool_names(body: &Value) -> HashSet<String> {
    declared_tools(body)
        .into_iter()
        .filter_map(tool_name)
        .map(str::to_owned)
        .collect()
}

/// Match a standalone work commitment or an observation ending in ongoing work.
/// An introductory promise followed by the actual answer must still end the turn.
pub(super) fn message_promises_tool_work(item: &Value) -> bool {
    use regex::Regex;
    use std::sync::LazyLock;

    static CHINESE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:^(?:好的?[，,] *)?(?:我(?:会|将|先|来)|接下来(?:我会|我将|先))",
            r"(?:先|再|继续|现在|把[^，。！？\n]+)?",
            r"|(?:^|[。！？\n])\s*我正在(?:用[^，。！？：；\n]+)?)",
            r"(?:检查|查看|读取|搜索|运行|执行|测试|验证|核对|调查|修复|修改|更新|构建|复现|打开|确认|同步|收尾|区分|排查|对比)",
            r"(?:[^了过。！？\n][^。！？\n]*)?(?:。(?:先|再|然后|接下来|最后)[^。！？\n]+)*。?$",
        ))
        .unwrap()
    });
    static ENGLISH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:(?:ok|okay|sure), +)?(?:i['’]ll|i will|i am going to|i['’]m going to|let me) +",
            r"(?:check|inspect|read|search|run|test|verify|validate|investigate|review|fix|repair|edit|update|build|reproduce|confirm|open|look at|finish|complete)\b",
            r"(?:[^.!?\n]|\.\w)*\.?$",
        ))
        .unwrap()
    });
    let text = message_text(item);
    let text = text.trim();
    CHINESE.is_match(text) || ENGLISH.is_match(text)
}

/// Whether this request declares the client's deferred tool search.
///
/// Codex sends the hosted `{"type": "tool_search"}` declaration; a surface
/// bridge turns that same declaration into a function named `tool_search` on
/// the wire.  Both spellings let the model call the deferred registry.
pub(super) fn declares_tool_search(body: &Value) -> bool {
    fn declared_name(tool: &Value) -> Option<&str> {
        let function = tool.get("function").and_then(Value::as_object);
        let function_name = function
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty());
        let name = function_name.or_else(|| {
            tool.get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
        })?;
        (!name.trim().is_empty()).then_some(name)
    }

    fn visit(tool: &Value) -> bool {
        if !tool.is_object() {
            return false;
        }
        if tool["type"] == "tool_search" || declared_name(tool) == Some("tool_search") {
            return true;
        }
        tool["tools"]
            .as_array()
            .is_some_and(|children| children.iter().any(visit))
    }

    if declared_tools(body).into_iter().any(visit) {
        return true;
    }

    // `tool_search_output` tools can be nested anywhere in the input.  The
    // original response helper walks the whole input to find them.
    fn search(value: &Value, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        match value {
            Value::Object(items) => {
                if items.get("type").and_then(Value::as_str) == Some("tool_search_output") {
                    return items
                        .get("tools")
                        .and_then(Value::as_array)
                        .is_some_and(|tools| tools.iter().any(visit));
                }
                items.values().any(|value| search(value, depth + 1))
            }
            Value::Array(items) => items.iter().any(|value| search(value, depth + 1)),
            _ => false,
        }
    }
    body.get("input").is_some_and(|input| search(input, 0))
}

fn has_codex_evidence(body: &Value, headers: &HeaderMap) -> bool {
    let leading_additional_tools = body["input"]
        .as_array()
        .into_iter()
        .flatten()
        .take_while(|item| item["type"] == "additional_tools")
        .any(|item| {
            item["tools"].as_array().is_some_and(|tools| {
                tools
                    .iter()
                    .any(|tool| tool["type"] == "namespace" && tool["name"] == "functions")
            })
        });
    if leading_additional_tools {
        return true;
    }
    let namespaces: HashSet<&str> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tool| tool["type"] == "namespace")
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    if namespaces.contains("functions") && namespaces.contains("collaboration") {
        return true;
    }
    for name in [
        "x-codex-turn-metadata",
        "x-codex-window-id",
        "x-codex-beta-features",
        "x-codex-installation-id",
    ] {
        if headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| !value.trim().is_empty())
        {
            return true;
        }
    }
    for name in ["originator", "user-agent"] {
        if headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("codex"))
        {
            return true;
        }
    }
    for metadata in ["client_metadata", "litellm_metadata", "metadata"] {
        if let Some(values) = body[metadata].as_object()
            && values.iter().any(|(key, value)| {
                key.to_ascii_lowercase().starts_with("x-codex-")
                    && value.as_str().is_some_and(|value| !value.trim().is_empty())
            })
        {
            return true;
        }
    }
    false
}

// A Codex argument parse error precedes execution. Pair it before replay so a
// rejected call cannot invalidate a concurrent snapshot or change a wait.
fn descendant_history(items: &[Value]) -> Option<HashSet<usize>> {
    let mut rejected_ids = HashSet::new();
    let mut rejected = HashSet::new();
    let mut has_history = false;
    for (position, item) in items.iter().enumerate().rev() {
        match item["type"].as_str() {
            Some("function_call_output" | "custom_tool_call_output") => {
                if let Some(id) = loop_item_identifier(item) {
                    let output = &item["output"];
                    let first = output.as_str().or_else(|| output[0]["text"].as_str());
                    if first.is_some_and(|text| {
                        text.trim_start()
                            .starts_with("failed to parse function arguments:")
                    }) {
                        rejected_ids.insert(id);
                    }
                }
            }
            Some("function_call" | "custom_tool_call") => {
                if loop_item_identifier(item).is_some_and(|id| rejected_ids.remove(id)) {
                    rejected.insert(position);
                } else if tool_name(item).is_some_and(|name| LIFECYCLE_LOOP_TOOLS.contains(&name)) {
                    has_history = true;
                }
            }
            _ => {}
        }
    }
    has_history.then_some(rejected)
}

fn active_status(status: &Value) -> bool {
    const TERMINAL: [&str; 5] = ["cancelled", "completed", "errored", "failed", "interrupted"];
    if let Some(status) = status.as_str() {
        return !TERMINAL.contains(&status.trim().to_ascii_lowercase().as_str());
    }
    if let Some(status) = status.as_object() {
        return !status
            .keys()
            .any(|key| TERMINAL.contains(&key.trim().to_ascii_lowercase().as_str()));
    }
    true
}

fn list_agents_descendants(
    output: &Value,
) -> Option<(HashSet<String>, HashSet<String>, HashSet<String>)> {
    let text = tool_output_text(output);
    let payload: Value = serde_json::from_str(text.trim()).ok()?;
    let agents = payload.get("agents")?.as_array()?;
    let mut active = HashSet::new();
    let mut interrupted = HashSet::new();
    let mut listed = HashSet::new();
    for agent in agents {
        let name = agent.get("agent_name")?.as_str()?;
        if name == "/root" || !name.starts_with("/root/") {
            continue;
        }
        listed.insert(name.to_owned());
        let status = &agent["agent_status"];
        if active_status(status) {
            active.insert(name.to_owned());
        }
        let is_interrupted = status
            .as_str()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("interrupted"))
            || status.as_object().is_some_and(|values| {
                values
                    .keys()
                    .any(|key| key.trim().eq_ignore_ascii_case("interrupted"))
            });
        if is_interrupted {
            interrupted.insert(name.to_owned());
        }
    }
    Some((active, interrupted, listed))
}

/// The lifecycle state a root turn still owes. The names mirror the original
/// response state machine so request and response contracts make one decision.
fn descendant_state(body: &Value) -> Option<&'static str> {
    if !request_is_root_agent(body) {
        return None;
    }
    let items = body["input"].as_array()?;
    let rejected = descendant_history(items)?;
    let final_authors = descendant_final_authors(body, items);
    let metadata_bridge = &body["litellm_metadata"]["agent_message_items_bridged"];
    let bridged_authors: HashMap<String, String> = metadata_bridge["descendant_final_authors"]
        .as_object()
        .into_iter()
        .flat_map(|authors| {
            authors.iter().filter_map(|(id, author)| {
                author
                    .as_str()
                    .map(|author| (id.clone(), author.to_owned()))
            })
        })
        .collect();

    let mut calls: HashMap<String, (String, bool, usize, usize)> = HashMap::new();
    let mut batch = 0usize;
    let mut batch_open = false;
    let mut lifecycle_batches = HashSet::new();
    let mut snapshot_active = HashSet::new();
    let mut snapshot_interrupted = HashSet::new();
    let mut known_active = HashSet::new();
    let mut resumed = HashSet::new();
    let mut explicitly_interrupted = HashSet::new();
    let mut waited_for_descendants = false;
    let mut snapshot_valid = false;
    let mut had_lifecycle_call = false;
    let mut pending_lifecycle_calls: HashMap<usize, Option<String>> = HashMap::new();
    let mut final_positions: HashMap<String, usize> = HashMap::new();

    for (position, item) in items.iter().enumerate() {
        let final_author = is_descendant_final_message(item)
            .then(|| item["author"].as_str().map(str::to_owned))
            .flatten()
            .or_else(|| {
                item["id"]
                    .as_str()
                    .and_then(|id| bridged_authors.get(id).cloned())
            });
        if let Some(author) = final_author {
            final_positions.insert(author.clone(), position);
            snapshot_active.remove(&author);
            snapshot_interrupted.remove(&author);
            known_active.remove(&author);
            resumed.remove(&author);
            pending_lifecycle_calls.retain(|_, target| target.as_deref() != Some(author.as_str()));
        }
        if user_message_starts_turn(item, &final_authors) {
            calls.clear();
            batch = 0;
            batch_open = false;
            lifecycle_batches.clear();
            snapshot_active.clear();
            snapshot_interrupted.clear();
            known_active.clear();
            snapshot_valid = false;
            had_lifecycle_call = false;
            pending_lifecycle_calls.clear();
            waited_for_descendants = false;
            final_positions.clear();
            continue;
        }
        let item_type = item["type"].as_str().unwrap_or_default();
        if matches!(item_type, "function_call" | "custom_tool_call") {
            if rejected.contains(&position) {
                continue;
            }
            if !batch_open {
                batch += 1;
                batch_open = true;
            }
            let call_id = item["call_id"].as_str().or_else(|| item["id"].as_str());
            let name = tool_name(item);
            let target = name
                .filter(|name| matches!(*name, "interrupt_agent" | "followup_task"))
                .and_then(|name| {
                    let name = name.to_owned();
                    call_arguments(item)
                        .and_then(|args| args["target"].as_str().map(str::trim).map(str::to_owned))
                        .map(|target| (name, target))
                });
            if let (Some(call_id), Some(name)) = (call_id, name)
                && !call_id.is_empty()
            {
                let covers_root = name == "list_agents" && list_agents_covers_root(item);
                calls.insert(
                    call_id.to_owned(),
                    (name.to_owned(), covers_root, batch, position),
                );
            }
            if let Some(name) = name {
                if DESCENDANT_LIFECYCLE_TOOLS.contains(&name) {
                    had_lifecycle_call = true;
                    lifecycle_batches.insert(batch);
                    pending_lifecycle_calls
                        .insert(position, target.as_ref().map(|(_, target)| target.clone()));
                    if let Some((call_name, target)) = target {
                        if call_name == "interrupt_agent" {
                            explicitly_interrupted.insert(target.clone());
                            resumed.remove(&target);
                            known_active.remove(&target);
                            snapshot_active.remove(&target);
                            snapshot_interrupted.remove(&target);
                        } else {
                            explicitly_interrupted.remove(&target);
                            resumed.insert(target.clone());
                            snapshot_interrupted.remove(&target);
                        }
                    }
                    if matches!(name, "spawn_agent" | "followup_task") {
                        waited_for_descendants = false;
                    }
                } else if name == "wait_agent" {
                    waited_for_descendants = true;
                }
            }
            continue;
        }
        if !matches!(
            item_type,
            "function_call_output" | "custom_tool_call_output"
        ) {
            continue;
        }
        batch_open = false;
        let call_id = item["call_id"].as_str().or_else(|| item["id"].as_str());
        let Some((name, covers_root, call_batch, call_position)) =
            call_id.and_then(|id| calls.get(id)).cloned()
        else {
            continue;
        };
        if name == "spawn_agent" {
            let spawned = serde_json::from_str::<Value>(tool_output_text(&item["output"]).trim())
                .ok()
                .and_then(|value| {
                    value
                        .get("task_name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            if let Some(target) = spawned
                && target.starts_with("/root/")
                && pending_lifecycle_calls.contains_key(&call_position)
            {
                if final_positions
                    .get(&target)
                    .is_some_and(|position| *position > call_position)
                {
                    pending_lifecycle_calls.remove(&call_position);
                } else {
                    pending_lifecycle_calls.insert(call_position, Some(target));
                }
            }
        }
        if name != "list_agents" || !covers_root || lifecycle_batches.contains(&call_batch) {
            continue;
        }
        let Some((mut active, mut interrupted, listed)) = list_agents_descendants(&item["output"])
        else {
            continue;
        };
        for name in &explicitly_interrupted {
            active.remove(name);
            interrupted.remove(name);
        }
        known_active.extend(active.iter().cloned());
        for name in listed.difference(&active) {
            known_active.remove(name);
        }
        resumed.retain(|name| listed.contains(name));
        for name in interrupted.iter().chain(listed.difference(&active)) {
            resumed.remove(name);
        }
        snapshot_active = active
            .into_iter()
            .filter(|name| {
                final_positions
                    .get(name)
                    .is_none_or(|position| *position < call_position)
            })
            .collect();
        let mut interrupted_all = interrupted;
        interrupted_all.extend(known_active.difference(&listed).cloned());
        snapshot_interrupted = interrupted_all
            .into_iter()
            .filter(|name| {
                !explicitly_interrupted.contains(name)
                    && final_positions
                        .get(name)
                        .is_none_or(|position| *position < call_position)
            })
            .collect();
        snapshot_valid = true;
        pending_lifecycle_calls.clear();
    }
    if !pending_lifecycle_calls.is_empty() {
        return Some("snapshot_invalidated");
    }
    if !snapshot_interrupted.is_empty() {
        return Some("interrupted_descendants");
    }
    if snapshot_valid && !snapshot_active.is_empty() {
        if waited_for_descendants {
            return None;
        }
        if snapshot_active.iter().any(|name| resumed.contains(name)) {
            return Some("awaiting_descendant_result");
        }
        return Some("active_descendants");
    }
    // Without a snapshot, only matching final answers can have cleared this
    // turn's pending calls. Prior-turn history alone still needs a snapshot.
    (!snapshot_valid && !had_lifecycle_call).then_some("snapshot_missing")
}

fn descendant_final_authors(body: &Value, items: &[Value]) -> HashSet<String> {
    let mut authors: HashSet<String> = items
        .iter()
        .filter(|item| is_descendant_final_message(item))
        .filter_map(|item| item["author"].as_str().map(str::to_owned))
        .collect();
    let metadata_bridge = &body["litellm_metadata"]["agent_message_items_bridged"];
    authors.extend(
        metadata_bridge["descendant_final_authors"]
            .as_object()
            .into_iter()
            .flat_map(|authors| authors.keys().cloned()),
    );
    authors
}

fn exec_receipt_tail(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("Chunk ID: ")?;
    let hex_len = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_hexdigit())
        .count();
    if hex_len == 0 {
        return None;
    }
    let mut rest = &rest[hex_len..];
    rest = rest.strip_prefix('\r').unwrap_or(rest);
    rest = rest.strip_prefix('\n')?;
    rest = rest.strip_prefix("Wall time: ")?;
    let line_end = rest.find(|c| c == '\r' || c == '\n')?;
    if line_end == 0 {
        return None;
    }
    rest = &rest[line_end..];
    rest = rest.strip_prefix('\r').unwrap_or(rest);
    rest = rest.strip_prefix('\n')?;
    let tail = rest.strip_prefix("Process exited with code ")?;
    let digits = tail.strip_prefix('-').unwrap_or(tail);
    let count = digits
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if count == 0 {
        return None;
    }
    let after = &digits[count..];
    let after = after.strip_prefix('\r').unwrap_or(after);
    after.starts_with('\n').then_some(rest)
}

fn remove_wall_time_lines(text: &str) -> String {
    text.split('\n')
        .filter(|line| {
            !line
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("wall time:")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_zero_exit_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower
        .strip_prefix("exit code:")
        .or_else(|| lower.strip_prefix("process exited with code:"))
        .is_some_and(|value| value.trim() == "0")
}

fn normalize_tool_output(value: &Value) -> Value {
    match value {
        Value::String(text) => {
            if let Some(rest) = exec_receipt_tail(text) {
                return Value::String(rest.to_owned());
            }
            let normalized = remove_wall_time_lines(text);
            let meaningful = normalized.lines().any(|line| {
                let line = line.trim();
                !line.is_empty()
                    && !matches!(line, "Script completed" | "Output:" | "Final output:")
                    && !is_zero_exit_line(line)
            });
            if meaningful {
                Value::String(normalized)
            } else {
                Value::String("<empty-tool-output>".into())
            }
        }
        Value::Array(values) => Value::Array(values.iter().map(normalize_tool_output).collect()),
        Value::Object(values) => Value::Object(
            values
                .iter()
                .map(|(key, value)| (key.clone(), normalize_tool_output(value)))
                .collect(),
        ),
        value => value.clone(),
    }
}

fn canonical(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(values) => {
                let mut rows: Vec<_> = values.iter().collect();
                rows.sort_by_key(|(key, _)| *key);
                Value::Object(
                    rows.into_iter()
                        .map(|(key, value)| (key.clone(), sorted(value)))
                        .collect(),
                )
            }
            Value::Array(values) => Value::Array(values.iter().map(sorted).collect()),
            value => value.clone(),
        }
    }
    serde_json::to_string(&sorted(value)).unwrap_or_default()
}

fn trailing_repeated_cycle_length(pairs: &[(Option<String>, String, String, String)]) -> usize {
    let mut longest = 0;
    for period in 1..=3.min(pairs.len() / 2) {
        let mut repeated_cycles = 1;
        while (repeated_cycles + 1) * period <= pairs.len()
            && pairs[pairs.len() - period..]
                == pairs[pairs.len() - (repeated_cycles + 1) * period
                    ..pairs.len() - repeated_cycles * period]
        {
            repeated_cycles += 1;
        }
        if repeated_cycles >= 2 {
            longest = longest.max(repeated_cycles * period);
        }
    }
    longest
}

#[derive(Default, Debug, PartialEq, Eq)]
struct LoopEvidence {
    repeated_pairs: usize,
    edit_revisits: usize,
    tail_tool: Option<String>,
    active_repeated_pairs: usize,
    active_edit_revisits: usize,
    new_alternating_loop: bool,
    active_lifecycle_repeated_pairs: usize,
}

impl LoopEvidence {
    fn confirmed(&self) -> bool {
        self.active_repeated_pairs.max(self.active_edit_revisits) >= 3
    }
}

const ALTERNATING_LOOP_WAIT_TOOLS: [&str; 9] = [
    "followup_task",
    "interrupt_agent",
    "spawn_agent",
    "list_agents",
    "sleep",
    "wait",
    "wait_agent",
    "wait_threads",
    "write_stdin",
];

fn loop_item_identifier(item: &Value) -> Option<&str> {
    item["call_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .or_else(|| item["id"].as_str().filter(|id| !id.is_empty()))
}

#[cfg(test)]
fn loop_evidence(body: &Value) -> LoopEvidence {
    loop_evidence_with(body, false, has_codex_evidence(body, &HeaderMap::new()))
}

fn loop_evidence_with(body: &Value, detect_alternating: bool, codex_client: bool) -> LoopEvidence {
    let Some(items) = body["input"].as_array() else {
        return LoopEvidence::default();
    };
    loop_evidence_items(items, detect_alternating, codex_client)
}

fn loop_evidence_items(
    items: &[Value],
    detect_alternating: bool,
    codex_client: bool,
) -> LoopEvidence {
    let start = items
        .iter()
        .rposition(loop_evidence_starts_segment)
        .map_or(0, |index| index + 1);
    let recovery_messages: HashSet<&str> = [
        LOOP_RECOVERY_MESSAGE,
        ALTERNATING_TOOL_LOOP_HINT,
        LEGACY_LOOP_RECOVERY_MESSAGE,
        PROGRESS_LOOP_RECOVERY_MESSAGE,
        super::codex_handoff::HANDOFF_CONTINUATION_MESSAGE,
    ]
    .into_iter()
    .collect();
    let mut edits = super::codex_edit_replay::EditRun::new();
    let mut alternating =
        detect_alternating.then(super::codex_edit_replay::AlternatingToolRun::new);
    let mut pending: HashMap<String, Value> = HashMap::new();
    let mut parallel = false;
    let mut repeated = 0usize;
    let mut maximum_repeated = 0usize;
    let mut maximum_edits = 0usize;
    let mut active_edits = 0usize;
    let mut previous_pair: Option<(Option<String>, String, String, String)> = None;
    let mut tail_tool: Option<String> = None;
    let mut lifecycle_pairs: Vec<(Option<String>, String, String, String)> = Vec::new();
    let mut active_lifecycle_repeated_pairs = 0usize;
    for item in &items[start..] {
        if !item.is_object() {
            continue;
        }
        let role = item["role"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let checkpoint = if role == "developer" {
            message_text(item)
        } else {
            String::new()
        };
        if recovery_messages.contains(checkpoint.as_str()) {
            pending.clear();
            parallel = false;
            repeated = 0;
            previous_pair = None;
            active_edits = 0;
            lifecycle_pairs.clear();
            active_lifecycle_repeated_pairs = 0;
            edits.observe(None);
            if let Some(alternating) = &mut alternating {
                if checkpoint == ALTERNATING_TOOL_LOOP_HINT {
                    alternating.mark_reminded();
                } else {
                    alternating.reset();
                }
            }
            continue;
        }
        if role == "assistant" && !message_text(item).trim().is_empty() {
            if !pending.is_empty() {
                edits.observe(None);
                active_edits = 0;
                repeated = 0;
                previous_pair = None;
                lifecycle_pairs.clear();
                active_lifecycle_repeated_pairs = 0;
                if let Some(alternating) = &mut alternating {
                    alternating.reset();
                }
            }
            pending.clear();
            parallel = false;
            tail_tool = None;
            continue;
        }
        let item_type = item["type"].as_str();
        if matches!(item_type, Some("function_call" | "custom_tool_call")) {
            tail_tool = None;
            if let Some(id) = loop_item_identifier(item) {
                parallel = parallel || !pending.is_empty();
                pending.insert(id.to_owned(), item.clone());
            }
            continue;
        }
        if !matches!(
            item_type,
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            if item_type != Some("reasoning") {
                lifecycle_pairs.clear();
                active_lifecycle_repeated_pairs = 0;
            }
            if let Some(alternating) = &mut alternating
                && !matches!(item_type, None | Some("message" | "reasoning"))
            {
                alternating.reset();
            }
            continue;
        }
        let call = loop_item_identifier(item).and_then(|id| pending.remove(id));
        let serial = !parallel;
        if pending.is_empty() {
            parallel = false;
        }
        let name = call
            .as_ref()
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let completed = |value: &Value| value["status"].is_null() || value["status"] == "completed";
        let valid = serial
            && call
                .as_ref()
                .is_some_and(|call| name.is_some() && completed(call) && completed(item));
        if !valid {
            previous_pair = None;
            tail_tool = None;
            repeated = 0;
            active_edits = 0;
            lifecycle_pairs.clear();
            active_lifecycle_repeated_pairs = 0;
            edits.observe(None);
            if let Some(alternating) = &mut alternating {
                alternating.reset();
            }
            continue;
        }
        let call = call.expect("validated call");
        let name = name.expect("validated name");
        let output = &item["output"];
        active_edits = edits
            .observe(super::codex_edit_replay::literal_edit(&call, output, codex_client).as_ref());
        maximum_edits = maximum_edits.max(active_edits);
        let argument_key = if call["type"] == "custom_tool_call" {
            "input"
        } else {
            "arguments"
        };
        let pair = (
            call["namespace"].as_str().map(str::to_owned),
            name.clone(),
            canonical(&call[argument_key]),
            canonical(&normalize_tool_output(output)),
        );
        if let Some(alternating) = &mut alternating {
            let short = name.rsplit("__").next().unwrap_or(name.as_str());
            if output.is_null() || ALTERNATING_LOOP_WAIT_TOOLS.contains(&short) {
                alternating.reset();
            } else {
                let arguments = if argument_key == "arguments" {
                    call_arguments(&call)
                } else {
                    None
                };
                if let Some(arguments) = arguments {
                    alternating.observe((
                        pair.0.clone(),
                        name.clone(),
                        canonical(&arguments),
                        pair.3.clone(),
                    ));
                } else {
                    alternating.observe(pair.clone());
                }
            }
        }
        repeated = if previous_pair.as_ref() == Some(&pair) {
            repeated + 1
        } else {
            1
        };
        previous_pair = Some(pair.clone());
        maximum_repeated = maximum_repeated.max(repeated);
        tail_tool = Some(name.clone());
        if LIFECYCLE_LOOP_TOOLS.contains(&name.as_str()) {
            lifecycle_pairs.push(pair);
            if lifecycle_pairs.len() > 18 {
                lifecycle_pairs.remove(0);
            }
            active_lifecycle_repeated_pairs = trailing_repeated_cycle_length(&lifecycle_pairs);
        } else {
            lifecycle_pairs.clear();
            active_lifecycle_repeated_pairs = 0;
        }
    }
    if tail_tool.is_none() || !pending.is_empty() {
        return LoopEvidence::default();
    }
    LoopEvidence {
        repeated_pairs: maximum_repeated,
        edit_revisits: maximum_edits,
        tail_tool,
        active_repeated_pairs: repeated,
        active_edit_revisits: active_edits,
        new_alternating_loop: alternating
            .as_ref()
            .is_some_and(|value| value.just_detected()),
        active_lifecycle_repeated_pairs,
    }
}

pub(super) fn alternating_tool_loop_hint_enabled(settings: &crate::runtime::Runtime) -> bool {
    settings
        .get("YOUNG_ROUTER_ALTERNATING_TOOL_LOOP_HINT_ENABLED")
        .as_deref()
        == Some("1")
}

fn codex_tool_choice_name(choice: &Value) -> Option<String> {
    if let Some(text) = choice.as_str() {
        if matches!(text, "auto" | "required" | "none") {
            return None;
        }
        return Some(text.to_owned());
    }
    if !choice.is_object() {
        return None;
    }
    let function_name = choice["function"]["name"]
        .as_str()
        .filter(|name| !name.is_empty());
    let name = function_name.or_else(|| choice.get("name").and_then(Value::as_str));
    name.filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
}

fn has_injected_tool_choice(body: &Value) -> bool {
    let Some(injected) = injected_choice(body) else {
        return false;
    };
    let current = &body["tool_choice"];
    if current == &Value::String(injected.clone()) {
        return true;
    }
    codex_tool_choice_name(current).is_some()
        && codex_tool_choice_name(current) == codex_tool_choice_name(&Value::String(injected))
}

// ---------------------------------------------------------------------------
// Official DeepSeek thinking + forced tool_choice compatibility
//
// Port of young_router/proxy/codex_contract.py:395-675.  The official
// DeepSeek API accepts an automatic choice in thinking mode but refuses a
// forced one.  An official request is adapted to `auto` before it is sent;
// the refusal itself is also repairable when the wire was unknown.
// ---------------------------------------------------------------------------

#[allow(dead_code)]
const DEEPSEEK_API_HOST: &str = "api.deepseek.com";
const SURFACE_OPENAI_CHAT: &str = "openai/chat";
const SURFACE_OPENAI_RESPONSES: &str = "openai/responses";
const SURFACE_ANTHROPIC: &str = "anthropic";
#[allow(dead_code)]
const CURRENT_UPSTREAM_URL_SURFACE_KEY: &str = "_young_router_upstream_url_surface";
#[allow(dead_code)]
const INJECTED_TOOL_CHOICE_KEY: &str = "codex_contract_injected_tool_choice";

#[allow(dead_code)]
fn request_api_base(request: &Value) -> String {
    if let Some(text) = request.get("api_base").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(text) = request
        .get("litellm_params")
        .and_then(|params| params.get("api_base"))
        .and_then(Value::as_str)
    {
        return text.to_owned();
    }
    for key in ["litellm_metadata", "metadata"] {
        if let Some(text) = request
            .get(key)
            .and_then(|metadata| metadata.get("api_base"))
            .and_then(Value::as_str)
        {
            return text.to_owned();
        }
    }
    for key in ["litellm_metadata", "metadata"] {
        if let Some(text) = request
            .get("litellm_params")
            .and_then(|params| params.get(key))
            .and_then(|metadata| metadata.get("api_base"))
            .and_then(Value::as_str)
        {
            return text.to_owned();
        }
    }
    String::new()
}

#[allow(dead_code)]
pub(super) fn request_targets_official_deepseek(request: &Value) -> bool {
    let params = request
        .get("litellm_params")
        .filter(|value| value.is_object());
    let api_base = params
        .and_then(|value| value.get("api_base"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| request_api_base(request));
    if !api_base.is_empty() {
        return targets_official_deepseek(&api_base);
    }
    let model = params
        .and_then(|value| value.get("model"))
        .and_then(Value::as_str)
        .or_else(|| request.get("model").and_then(Value::as_str))
        .unwrap_or("");
    let provider = params
        .and_then(|value| value.get("custom_llm_provider"))
        .and_then(Value::as_str)
        .or_else(|| request.get("custom_llm_provider").and_then(Value::as_str))
        .unwrap_or("");
    if !(provider == "deepseek" || model.starts_with("deepseek/")) {
        return false;
    }
    let configured_base = std::env::var("DEEPSEEK_API_BASE").unwrap_or_default();
    if !configured_base.is_empty() {
        return targets_official_deepseek(&configured_base);
    }
    true
}

pub(super) fn targets_official_deepseek(api_base: &str) -> bool {
    super::browser_compat::api_base_host(api_base) == DEEPSEEK_API_HOST
}

/// The upstream surface a request is currently aimed at (the original
/// `_tool_choice_upstream_surface`).  `client_surface` is the caller's own
/// known surface, used when the request carries no selected-surface marker.
#[allow(dead_code)]
pub(super) fn tool_choice_upstream_surface(request: &Value, client_surface: &str) -> String {
    if let Some(surface) = request
        .get(CURRENT_UPSTREAM_URL_SURFACE_KEY)
        .and_then(Value::as_str)
        .filter(|surface| !surface.is_empty())
    {
        return surface.to_owned();
    }
    for key in ["litellm_metadata", "metadata"] {
        if let Some(surface) = request
            .get(key)
            .and_then(|metadata| metadata.get(CURRENT_UPSTREAM_URL_SURFACE_KEY))
            .and_then(Value::as_str)
            .filter(|surface| !surface.is_empty())
        {
            return surface.to_owned();
        }
    }
    if request.get("use_chat_completions_api") == Some(&Value::Bool(true)) {
        return SURFACE_OPENAI_CHAT.to_owned();
    }
    if !client_surface.is_empty() {
        return client_surface.to_owned();
    }
    if request.get("input").is_some() {
        return SURFACE_OPENAI_RESPONSES.to_owned();
    }
    if request.get("messages").is_some() {
        return SURFACE_OPENAI_CHAT.to_owned();
    }
    String::new()
}

fn deepseek_thinking_rejects_forced_choice_when(
    request: &Value,
    surface: &str,
    official: bool,
) -> bool {
    if !official {
        return false;
    }
    let params = request.get("litellm_params");
    for container in [request.get("extra_body"), Some(request), params] {
        let Some(container) = container.filter(|value| value.is_object()) else {
            continue;
        };
        let thinking = &container["thinking"];
        if let Some(kind) = thinking.get("type").and_then(Value::as_str) {
            if kind == "enabled" {
                return true;
            }
            if kind == "disabled" {
                return false;
            }
        }
    }
    // Chat uses the native thinking switch.  A Responses effort of none only
    // disables thinking when the selected call is actually sent as Responses.
    if surface == SURFACE_OPENAI_RESPONSES
        && request
            .get("reasoning")
            .and_then(|reasoning| reasoning.get("effort"))
            .and_then(Value::as_str)
            == Some("none")
    {
        return false;
    }
    true
}

#[allow(dead_code)]
pub(super) fn deepseek_thinking_rejects_forced_choice(request: &Value, surface: &str) -> bool {
    deepseek_thinking_rejects_forced_choice_when(
        request,
        surface,
        request_targets_official_deepseek(request),
    )
}

pub(super) fn deepseek_forced_tool_choice(request: &Value) -> Option<Value> {
    // OpenAI's extra body is merged into the provider body last.  It can also
    // supply the choice when the client SDK leaves the top-level field empty.
    for container in [
        request.get("extra_body"),
        Some(request),
        request.get("litellm_params"),
    ] {
        let Some(container) = container.filter(|value| value.is_object()) else {
            continue;
        };
        let choice = &container["tool_choice"];
        if choice.is_null() {
            continue;
        }
        let kind = if let Some(kind) = choice.get("type").and_then(Value::as_str) {
            kind.to_owned()
        } else {
            choice.as_str().unwrap_or("").to_owned()
        };
        if matches!(kind.as_str(), "required" | "any")
            || (matches!(kind.as_str(), "function" | "tool" | "custom")
                && codex_tool_choice_name(choice).is_some())
        {
            return Some(choice.clone());
        }
        break;
    }
    None
}

/// Keep the native Chat thinking switch through the OpenAI adapter.
pub(super) fn with_deepseek_thinking_passthrough(request: &Value, surface: &str) -> Value {
    if surface != SURFACE_OPENAI_CHAT {
        return request.clone();
    }
    let Some(thinking) = request.get("thinking").filter(|value| value.is_object()) else {
        return request.clone();
    };
    if request
        .get("extra_body")
        .and_then(Value::as_object)
        .is_some_and(|extra| extra.contains_key("thinking"))
    {
        return request.clone();
    }
    let mut updated = request.clone();
    let mut extra = request
        .get("extra_body")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    extra.insert("thinking".into(), thinking.clone());
    if let Some(object) = updated.as_object_mut() {
        object.insert("extra_body".into(), Value::Object(extra));
    }
    updated
}

/// Adapt a forced choice to an automatic one without changing thinking.
pub(super) fn with_deepseek_automatic_tool_choice(request: &Value, surface: &str) -> Value {
    let mut updated = request.clone();
    if let Some(object) = updated.as_object_mut() {
        object.insert(
            "tool_choice".into(),
            if surface == SURFACE_ANTHROPIC {
                json!({"type": "auto"})
            } else {
                json!("auto")
            },
        );
        object.remove("function_call");
        for key in ["litellm_params", "extra_body"] {
            if let Some(nested) = object.get_mut(key).and_then(Value::as_object_mut) {
                nested.remove("tool_choice");
                nested.remove("function_call");
            }
        }
    }
    with_deepseek_thinking_passthrough(&updated, surface)
}

#[allow(dead_code)]
fn is_thinking_tool_choice_unsupported_error(status: u16, text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    matches!(status, 400 | 422)
        && !crate::responses_bridge::terminal_prompt_or_policy_text(&lower)
        && crate::thinking::thinking_choice_unsupported(&lower)
}

/// Build the retry after an official-DeepSeek thinking refusal.
///
/// `endpoint_host` and `endpoint_path` are the refusing endpoint from the
/// exception when there is one.  None means the exception named no endpoint;
/// then only a request already known to target official DeepSeek is repaired.
#[allow(dead_code)]
pub(super) fn deepseek_tool_choice_retry_kwargs(
    status: u16,
    text: &str,
    request: &Value,
    surface: &str,
    endpoint_host: Option<&str>,
    endpoint_path: Option<&str>,
) -> Option<Value> {
    if !is_thinking_tool_choice_unsupported_error(status, text) {
        return None;
    }
    if deepseek_forced_tool_choice(request).is_none() {
        return None;
    }
    if let Some(host) = endpoint_host
        && host != DEEPSEEK_API_HOST
    {
        return None;
    }
    if endpoint_host.is_none() && !request_targets_official_deepseek(request) {
        return None;
    }
    let expected_surface = surface.to_owned();
    let path = endpoint_path.unwrap_or("").trim_end_matches('/');
    let mut surface = expected_surface.clone();
    if path.ends_with("/responses") {
        surface = SURFACE_OPENAI_RESPONSES.to_owned();
    } else if path.ends_with("/chat/completions") {
        surface = SURFACE_OPENAI_CHAT.to_owned();
    } else if path.ends_with("/messages") {
        surface = SURFACE_ANTHROPIC.to_owned();
    }
    let mut updated = with_deepseek_automatic_tool_choice(request, &surface);
    if !surface.is_empty()
        && surface != expected_surface
        && let Some(object) = updated.as_object_mut()
    {
        object.insert(
            CURRENT_UPSTREAM_URL_SURFACE_KEY.into(),
            Value::String(surface),
        );
    }
    Some(updated)
}

#[allow(dead_code)]
fn injected_tool_choice_record(request: &Value) -> Option<&Value> {
    for key in ["litellm_metadata", "metadata"] {
        if let Some(record) = request
            .get(key)
            .and_then(|value| value.get(INJECTED_TOOL_CHOICE_KEY))
            && record.is_object()
        {
            return Some(record);
        }
    }
    None
}

#[allow(dead_code)]
fn has_legacy_injected_tool_choice(request: &Value) -> bool {
    let Some(injected) = injected_tool_choice_record(request) else {
        return false;
    };
    if !matches!(injected.get("original"), None | Some(Value::Null))
        && injected.get("original").and_then(Value::as_str) != Some("auto")
    {
        return false;
    }
    let current = &request["tool_choice"];
    let original_injection = injected.get("injected").cloned().unwrap_or(Value::Null);
    if current == &original_injection {
        return true;
    }
    codex_tool_choice_name(current).is_some()
        && codex_tool_choice_name(current) == codex_tool_choice_name(&original_injection)
}

/// Undo an earlier contract injection after selecting an incompatible wire.
#[allow(dead_code)]
pub(super) fn restore_unsupported_injected_tool_choice(
    request: &Value,
    surface: &str,
) -> Option<Value> {
    if !deepseek_thinking_rejects_forced_choice(request, surface) {
        return None;
    }
    let record = injected_tool_choice_record(request)?.clone();
    if !has_legacy_injected_tool_choice(request) {
        return None;
    }
    let mut modified = request.clone();
    if record.get("present") == Some(&Value::Bool(true)) {
        if let Some(object) = modified.as_object_mut() {
            object.insert(
                "tool_choice".into(),
                record.get("original").cloned().unwrap_or(Value::Null),
            );
        }
    } else if let Some(object) = modified.as_object_mut() {
        object.remove("tool_choice");
    }
    for key in ["litellm_metadata", "metadata"] {
        if let Some(metadata) = modified.get_mut(key).and_then(Value::as_object_mut) {
            metadata.remove(INJECTED_TOOL_CHOICE_KEY);
        }
    }
    Some(modified)
}

/// Pre-send half of the original `_call_with_tool_choice_compat`.
///
/// `official` is the caller's selected-deployment answer to
/// `request_targets_official_deepseek` (the wire body no longer carries the
/// deployment's api_base).  Returns the adapted request and whether the
/// forced choice was turned into `auto` (trace:
/// `deepseek_forced_tool_choice_adapted`).
pub(super) fn deepseek_pre_send_adaptation(
    request: &Value,
    surface: &str,
    official: bool,
) -> (Value, bool) {
    let passed = with_deepseek_thinking_passthrough(request, surface);
    if deepseek_forced_tool_choice(&passed).is_some()
        && deepseek_thinking_rejects_forced_choice_when(&passed, surface, official)
    {
        return (with_deepseek_automatic_tool_choice(&passed, surface), true);
    }
    (passed, false)
}

fn apply_patch_context_failure(body: &Value) -> bool {
    let Some(items) = body["input"].as_array() else {
        return false;
    };
    let recovery_messages: HashSet<&str> = [
        LOOP_RECOVERY_MESSAGE,
        ALTERNATING_TOOL_LOOP_HINT,
        LEGACY_LOOP_RECOVERY_MESSAGE,
        PROGRESS_LOOP_RECOVERY_MESSAGE,
        super::codex_handoff::HANDOFF_CONTINUATION_MESSAGE,
    ]
    .into_iter()
    .collect();
    let mut pending: HashMap<String, Value> = HashMap::new();
    let mut latest_failure = false;
    for item in items {
        if !item.is_object() {
            continue;
        }
        let role = item["role"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if user_message_starts_turn(item, &HashSet::new()) {
            pending.clear();
            latest_failure = false;
            continue;
        }
        if role == "developer" && recovery_messages.contains(message_text(item).as_str()) {
            pending.clear();
            latest_failure = false;
            continue;
        }
        let item_type = item["type"].as_str();
        if matches!(item_type, Some("function_call" | "custom_tool_call")) {
            latest_failure = false;
            if let Some(id) = loop_item_identifier(item) {
                pending.insert(id.to_owned(), item.clone());
            }
            continue;
        }
        if !matches!(
            item_type,
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            continue;
        }
        let call = loop_item_identifier(item).and_then(|id| pending.remove(id));
        let Some(call) = call else {
            continue;
        };
        if call["name"].as_str() != Some("apply_patch") {
            continue;
        }
        let completed = |value: &Value| value.is_null() || value.as_str() == Some("completed");
        if !completed(call.get("status").unwrap_or(&Value::Null))
            || !completed(item.get("status").unwrap_or(&Value::Null))
        {
            continue;
        }
        let output = item.get("output").unwrap_or(&Value::Null);
        let text = match output {
            Value::String(text) => text.clone(),
            value => serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned()),
        };
        let normalized = text.to_lowercase();
        latest_failure = [
            "failed to find",
            "could not find",
            "context mismatch",
            "patch failed",
            "does not apply",
        ]
        .iter()
        .any(|marker| normalized.contains(marker));
    }
    latest_failure
}

fn repeated_tool_loop_contract(
    body: &mut Value,
    headers: &HeaderMap,
    codex_evidence: bool,
    detect_alternating: bool,
) -> Option<Value> {
    if body.get("input").is_none()
        && body
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| !messages.is_empty())
    {
        return chat_repeated_tool_loop_contract(body, detect_alternating);
    }
    if body
        .get("input")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        return None;
    }
    let compaction = super::audio::is_codex_compaction(headers, body);
    let codex_client = codex_evidence && !compaction;
    if !codex_client && (!detect_alternating || compaction) {
        return None;
    }
    let injected_any = [&body, &body["extra_body"], &body["litellm_params"]]
        .into_iter()
        .any(|fields| fields.is_object() && has_injected_tool_choice(fields));
    let explicit = explicit_choice(body);
    let evidence = loop_evidence_with(body, detect_alternating, codex_client);
    let lifecycle_loop = evidence
        .tail_tool
        .as_deref()
        .is_some_and(|name| LIFECYCLE_LOOP_TOOLS.contains(&name));
    if explicit && !(injected_any && lifecycle_loop) {
        return None;
    }
    let patch_context_failure = codex_client && apply_patch_context_failure(body);
    let reason = if patch_context_failure {
        "apply_patch_context_failure"
    } else if codex_client && lifecycle_loop {
        let count = evidence
            .active_repeated_pairs
            .max(evidence.active_lifecycle_repeated_pairs);
        if count < LOOP_THRESHOLD {
            return None;
        }
        if count >= LOOP_EXHAUSTED_THRESHOLD {
            return None;
        }
        "descendant_lifecycle_tool_loop"
    } else if codex_client && evidence.confirmed() {
        "repeated_tool_loop"
    } else if evidence.new_alternating_loop && !declared_tool_names(body).is_empty() {
        "alternating_tool_loop"
    } else {
        return None;
    };
    let trace = route_trace(
        body,
        "codex_tool_loop_recovery",
        json!({
            "repeated_tool_pairs": evidence.repeated_pairs,
            "edit_revisits": evidence.edit_revisits,
            "recovery_reason": reason,
        }),
    );
    let note_text = if reason == "alternating_tool_loop" {
        ALTERNATING_TOOL_LOOP_HINT
    } else {
        LOOP_RECOVERY_MESSAGE
    };
    if let Some(items) = body["input"].as_array_mut() {
        items.push(json!({
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": note_text}],
        }));
    }
    Some(trace)
}

fn chat_replay_as_responses_items(messages: &[Value]) -> Vec<Value> {
    let mut projected = Vec::new();
    for message in messages {
        if !message.is_object() {
            continue;
        }
        let role = message["role"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if matches!(role.as_str(), "user" | "system" | "developer") {
            projected.push(json!({
                "type": "message",
                "role": role,
                "content": message.get("content").cloned().unwrap_or(Value::Null),
            }));
            continue;
        }
        if role == "assistant" {
            let tool_calls = message.get("tool_calls").and_then(Value::as_array);
            if tool_calls.is_some_and(|calls| !calls.is_empty()) {
                for (offset, call) in tool_calls.unwrap().iter().enumerate() {
                    if !call.is_object() {
                        continue;
                    }
                    let function = call.get("function").and_then(Value::as_object);
                    let call_id = call["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                        .or_else(|| Some(format!("chat-call-{}-{}", projected.len(), offset)));
                    projected.push(json!({
                        "type": "function_call",
                        "call_id": call_id,
                        "name": function.and_then(|f| f.get("name")).cloned().unwrap_or(Value::Null),
                        "arguments": function.and_then(|f| f.get("arguments")).cloned().unwrap_or(json!("")),
                        "status": "completed",
                    }));
                }
            } else if message
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
            {
                projected.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": message["content"],
                }));
            }
            continue;
        }
        if role == "tool" {
            if let Some(call_id) = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                projected.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": message.get("content").cloned().unwrap_or(json!("")),
                    "status": "completed",
                }));
            }
        }
    }
    projected
}

const CHAT_TOOL_LOOP_FAILURE_MARKERS: [&str; 8] = [
    "no edits were applied",
    "target content not found",
    "target content does not match",
    "context mismatch",
    "patch failed",
    "does not apply",
    "failed to find",
    "could not find",
];

fn chat_tool_loop_failure_count(messages: &[Value]) -> usize {
    let mut count = 0usize;
    for message in messages {
        if message["role"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
            != "tool"
        {
            continue;
        }
        let content = message.get("content").cloned().unwrap_or(Value::Null);
        let text = match content {
            Value::String(text) => text,
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| {
                    part.as_object().map(|_| {
                        part.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned()
                    })
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        let text = text.to_lowercase();
        if CHAT_TOOL_LOOP_FAILURE_MARKERS
            .iter()
            .any(|marker| text.contains(marker))
        {
            count += 1;
        }
    }
    count
}

fn chat_loop_checkpoint_present(messages: &[Value]) -> bool {
    let recovery_messages = [
        LOOP_RECOVERY_MESSAGE,
        ALTERNATING_TOOL_LOOP_HINT,
        LEGACY_LOOP_RECOVERY_MESSAGE,
        PROGRESS_LOOP_RECOVERY_MESSAGE,
        super::codex_handoff::HANDOFF_CONTINUATION_MESSAGE,
    ];
    for message in messages {
        if !message.is_object() {
            continue;
        }
        let role = message["role"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !matches!(role.as_str(), "system" | "developer") {
            continue;
        }
        let content = &message["content"];
        if content
            .as_str()
            .is_some_and(|text| recovery_messages.iter().any(|m| text.contains(m)))
        {
            return true;
        }
        if let Some(parts) = content.as_array()
            && parts.iter().any(|part| {
                part.is_object()
                    && part
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| recovery_messages.iter().any(|m| text.contains(m)))
            })
        {
            return true;
        }
    }
    false
}

fn chat_loop_recovery_keys(body: &Value) -> Vec<String> {
    let mut containers: Vec<&Value> = vec![body];
    for key in ["litellm_params", "litellm_metadata", "metadata"] {
        if let Some(nested) = body.get(key).filter(|value| value.is_object()) {
            containers.push(nested);
            for inner in ["litellm_metadata", "metadata"] {
                if let Some(deeper) = nested.get(inner).filter(|value| value.is_object()) {
                    containers.push(deeper);
                }
            }
        }
    }
    let mut keys: Vec<String> = Vec::new();
    for container in &containers {
        if let Some(value) = container.get("litellm_trace_id").and_then(Value::as_str) {
            let value = value.trim();
            if !value.is_empty() {
                keys.push(format!("trace:{value}"));
                break;
            }
        }
    }
    let session = super::context_window::trace_session_value(body);
    let session_id = session.get("id").and_then(Value::as_str);
    let transcript_key =
        crate::runtime_store::state::chat_loop_transcript_key(&body["messages"], session_id);
    if !transcript_key.is_empty() {
        keys.push(transcript_key);
    }
    if keys.is_empty()
        && let Some(fallback) = super::context_window::request_id(body)
    {
        keys.push(fallback);
    }
    let mut deduped = Vec::new();
    for key in keys {
        if !deduped.contains(&key) {
            deduped.push(key);
        }
    }
    deduped
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn chat_loop_memory() -> &'static std::sync::Mutex<HashMap<String, f64>> {
    static MEMORY: std::sync::OnceLock<std::sync::Mutex<HashMap<String, f64>>> =
        std::sync::OnceLock::new();
    MEMORY.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn chat_loop_memory_marked(keys: &[String]) -> bool {
    let now = unix_now();
    let mut memory = chat_loop_memory().lock().unwrap();
    memory.retain(|_, marked_at| {
        now - *marked_at < crate::runtime_store::state::CHAT_TOOL_LOOP_TTL_SECONDS
    });
    keys.iter().any(|key| memory.contains_key(key))
}

fn chat_loop_recovery_marked(body: &Value) -> bool {
    const KEY: &str = "codex_chat_tool_loop_recovery";
    if body.get(KEY) == Some(&Value::Bool(true)) {
        return true;
    }
    let mut holders: Vec<&Value> = vec![body];
    if let Some(params) = body.get("litellm_params").filter(|value| value.is_object()) {
        holders.push(params);
    }
    for holder in holders {
        for metadata_key in ["litellm_metadata", "metadata"] {
            if holder
                .get(metadata_key)
                .and_then(Value::as_object)
                .is_some_and(|metadata| metadata.get(KEY) == Some(&Value::Bool(true)))
            {
                return true;
            }
        }
    }
    let request_ids = chat_loop_recovery_keys(body);
    if request_ids.is_empty() {
        return false;
    }
    if let Some(path) = crate::runtime_store::state::chat_tool_loop_recovery_path()
        && crate::runtime_store::state::chat_loop_recovery_marked(&path, &request_ids, unix_now())
            .unwrap_or(false)
    {
        return true;
    }
    chat_loop_memory_marked(&request_ids)
}

fn claim_chat_loop_recovery(body: &Value) -> bool {
    let request_ids = chat_loop_recovery_keys(body);
    if request_ids.is_empty() {
        return true;
    }
    let now = unix_now();
    if let Some(path) = crate::runtime_store::state::chat_tool_loop_recovery_path()
        && let Ok(claimed) =
            crate::runtime_store::state::claim_chat_loop_recovery(&path, &request_ids, now)
    {
        return claimed;
    }
    let mut memory = chat_loop_memory().lock().unwrap();
    memory.retain(|_, marked_at| {
        now - *marked_at < crate::runtime_store::state::CHAT_TOOL_LOOP_TTL_SECONDS
    });
    if request_ids.iter().any(|key| memory.contains_key(key)) {
        return false;
    }
    for key in &request_ids {
        memory.insert(key.clone(), now);
    }
    true
}

fn with_chat_loop_checkpoint(body: &mut Value, checkpoint: &str) {
    let Some(messages) = body["messages"].as_array().cloned() else {
        return;
    };
    let mut next_messages: Vec<Value> = messages;
    let mut updated = false;
    for message in &mut next_messages {
        if !message.is_object()
            || message["role"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
                != "system"
        {
            continue;
        }
        let content = message.get("content").cloned().unwrap_or(Value::Null);
        if let Some(text) = content.as_str() {
            message["content"] = json!(format!("{checkpoint}\n\n{text}"));
        } else if content.is_array() {
            let mut parts = vec![json!({"type":"text","text":checkpoint})];
            parts.extend(content.as_array().unwrap().iter().cloned());
            message["content"] = Value::Array(parts);
        } else {
            message["content"] = json!(checkpoint);
        }
        updated = true;
        break;
    }
    if !updated {
        next_messages.insert(0, json!({"role":"system","content":checkpoint}));
    }
    body["messages"] = Value::Array(next_messages);
    body["codex_chat_tool_loop_recovery"] = json!(true);
    if !body["litellm_metadata"].is_object() {
        body["litellm_metadata"] = json!({});
    }
    body["litellm_metadata"]["codex_chat_tool_loop_recovery"] = json!(true);
    let request_ids = chat_loop_recovery_keys(body);
    if let Some(path) = crate::runtime_store::state::chat_tool_loop_recovery_path()
        && let Ok(()) =
            crate::runtime_store::state::mark_chat_loop_recovery(&path, &request_ids, unix_now())
    {
    } else {
        let now = unix_now();
        let mut memory = chat_loop_memory().lock().unwrap();
        for key in &request_ids {
            memory.insert(key.clone(), now);
        }
    }
}

pub(super) fn chat_repeated_tool_loop_contract(
    body: &mut Value,
    detect_alternating: bool,
) -> Option<Value> {
    let messages = body["messages"].as_array()?.clone();
    if chat_loop_recovery_marked(body) || chat_loop_checkpoint_present(&messages) {
        return None;
    }
    if !body.get("tools").is_some_and(|tools| match tools {
        Value::Null => false,
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::String(text) => !text.is_empty(),
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
    }) {
        return None;
    }
    for fields in [body, &body["extra_body"], &body["litellm_params"]] {
        if fields.is_object()
            && fields
                .get("tool_choice")
                .is_some_and(|choice| !choice.is_null() && choice != "auto")
        {
            return None;
        }
    }
    let projected = chat_replay_as_responses_items(&messages);
    if projected.is_empty() {
        return None;
    }
    let evidence_body = json!({"input": projected, "messages": messages});
    let evidence = loop_evidence_with(&evidence_body, detect_alternating, false);
    let failure_count = chat_tool_loop_failure_count(&messages);
    let reason = if failure_count >= 2 {
        "chat_patch_context_failure"
    } else if evidence.confirmed() {
        "repeated_tool_loop"
    } else if evidence.new_alternating_loop {
        "alternating_tool_loop"
    } else {
        return None;
    };
    if !claim_chat_loop_recovery(body) {
        return None;
    }
    let trace = route_trace(
        body,
        "chat_tool_loop_recovery",
        json!({
            "repeated_tool_pairs": evidence.repeated_pairs,
            "patch_context_failures": failure_count,
            "recovery_reason": reason,
        }),
    );
    let checkpoint = if reason == "alternating_tool_loop" {
        ALTERNATING_TOOL_LOOP_HINT
    } else {
        LOOP_RECOVERY_MESSAGE
    };
    with_chat_loop_checkpoint(body, checkpoint);
    Some(trace)
}

fn descendant_loop_count(evidence: &LoopEvidence) -> usize {
    if evidence
        .tail_tool
        .as_deref()
        .is_some_and(|name| LIFECYCLE_LOOP_TOOLS.contains(&name))
    {
        evidence
            .active_repeated_pairs
            .max(evidence.active_lifecycle_repeated_pairs)
    } else {
        0
    }
}

fn descendant_snapshot_loop_count(body: &Value) -> usize {
    let mut items = body["input"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    // A checkpoint added to this same request is not fresh evidence.
    while let Some((last, rest)) = items.split_last() {
        if !last["role"]
            .as_str()
            .is_some_and(|r| r.eq_ignore_ascii_case("developer"))
            || !matches!(
                message_text(last).as_str(),
                LOOP_RECOVERY_MESSAGE
                    | LEGACY_LOOP_RECOVERY_MESSAGE
                    | ALTERNATING_TOOL_LOOP_HINT
                    | PROGRESS_LOOP_RECOVERY_MESSAGE
            )
        {
            break;
        }
        items = rest;
    }
    descendant_loop_count(&loop_evidence_items(items, false, true))
}

fn needs_descendant_wait(body: &Value, state: &str) -> bool {
    declared_tool_names(body).contains("wait_agent")
        && (state == "awaiting_descendant_result"
            || state == "active_descendants"
                && descendant_snapshot_loop_count(body) >= LOOP_THRESHOLD)
}

pub(super) fn descendant_tool_loop_exhausted(body: &Value) -> bool {
    descendant_snapshot_loop_count(body) >= LOOP_EXHAUSTED_THRESHOLD
}

fn tool_choice_name(choice: &Value) -> Option<String> {
    choice["function"]["name"]
        .as_str()
        .or_else(|| choice["name"].as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

fn explicit_choice(body: &Value) -> bool {
    [body, &body["extra_body"], &body["litellm_params"]]
        .into_iter()
        .any(|container| !container["tool_choice"].is_null() && container["tool_choice"] != "auto")
}

fn metadata_cleanup(body: &Value) -> Option<&Value> {
    body["litellm_metadata"].get(CLEANUP_KEY)
}

fn injected_choice(body: &Value) -> Option<String> {
    metadata_cleanup(body)?["injected_choice"]
        .as_str()
        .map(str::to_owned)
}

fn remember_state(body: &mut Value, state: &'static str, choice: Option<&str>) {
    if !body["litellm_metadata"].is_object()
        && let Some(body) = body.as_object_mut()
    {
        body.insert("litellm_metadata".into(), json!({}));
    }
    if let Some(metadata) = body["litellm_metadata"].as_object_mut() {
        let mut state = json!({"state": state, "tool_call_required": true});
        if let Some(choice) = choice {
            state["injected_choice"] = choice.into();
        }
        metadata.insert(CLEANUP_KEY.into(), state);
    }
}

fn clear_state(body: &mut Value) {
    if let Some(metadata) = body["litellm_metadata"].as_object_mut() {
        metadata.remove(CLEANUP_KEY);
    }
}

pub(super) fn forget_injected_choice(body: &mut Value) {
    clear_state(body);
}

fn append_developer_message(body: &mut Value, text: &str) {
    let Some(items) = body["input"].as_array_mut() else {
        return;
    };
    if items.iter().any(|item| {
        item["role"]
            .as_str()
            .is_some_and(|role| role.eq_ignore_ascii_case("developer"))
            && message_text(item) == text
    }) {
        return;
    }
    items.push(json!({
        "type":"message",
        "role":"developer",
        "content":[{"type":"input_text","text":text}]
    }));
}

fn with_descendant_cleanup_barrier(body: &mut Value, codex: bool) -> Option<String> {
    if !codex {
        return None;
    }
    let Some(state) = descendant_state(body) else {
        clear_state(body);
        return None;
    };
    if state == "interrupted_descendants" {
        append_developer_message(body, INTERRUPTED_RECOVERY_MESSAGE);
    }
    let remembered = injected_choice(body);
    let mut chosen = None;
    if body["tool_choice"].is_null() || body["tool_choice"] == "auto" {
        let (required, name) = match state {
            "snapshot_missing" | "snapshot_invalidated" => (
                json!({"type":"function","name":"list_agents"}),
                "list_agents",
            ),
            "interrupted_descendants" => (
                json!({"type":"function","name":"followup_task"}),
                "followup_task",
            ),
            state if needs_descendant_wait(body, state) => {
                (json!({"type":"function","name":"wait_agent"}), "wait_agent")
            }
            _ => (json!("required"), "required"),
        };
        set_injected_tool_choice(body, required);
        chosen = Some(name.to_owned());
    }
    remember_state(body, state, chosen.as_deref().or(remembered.as_deref()));
    chosen.or(remembered)
}

fn set_injected_tool_choice(body: &mut Value, choice: Value) {
    body["tool_choice"] = choice.clone();
    if body["litellm_params"].is_object() {
        body["litellm_params"]["tool_choice"] = choice;
    }
}

fn declared_tool_namespaces(body: &Value) -> HashMap<String, String> {
    let mut names = HashMap::new();
    fn visit<'a>(tool: &'a Value, namespace: Option<&str>, names: &mut HashMap<String, String>) {
        if !tool.is_object() {
            return;
        }
        let outer_namespace = tool["name"]
            .as_str()
            .filter(|_| tool["type"].as_str() == Some("namespace"))
            .map(str::to_owned)
            .or_else(|| namespace.map(str::to_owned));
        if let Some(name) = tool["name"].as_str()
            && tool["type"].as_str() != Some("namespace")
        {
            names
                .entry(name.to_owned())
                .or_insert_with(|| outer_namespace.clone().unwrap_or_default());
        }
        for child in tool["tools"].as_array().into_iter().flatten() {
            visit(child, outer_namespace.as_deref(), names);
        }
    }
    for tool in body["tools"].as_array().into_iter().flatten() {
        visit(tool, None, &mut names);
    }
    for item in body["input"].as_array().into_iter().flatten() {
        for tool in item["tools"].as_array().into_iter().flatten() {
            visit(tool, None, &mut names);
        }
    }
    names
}

fn request_thinks(body: &Value) -> bool {
    const OFF: [&str; 6] = ["", "none", "off", "null", "false", "minimal"];
    fn thinks(value: &Value) -> bool {
        value
            .as_str()
            .is_some_and(|text| !OFF.contains(&text.trim().to_ascii_lowercase().as_str()))
    }
    let reasoning = &body["reasoning"];
    if reasoning.is_string() {
        return thinks(reasoning);
    }
    if reasoning.is_object() && (thinks(&reasoning["effort"]) || thinks(&reasoning["summary"])) {
        return true;
    }
    thinks(&body["model_reasoning_summary"])
}

pub(super) fn progress_loop_checkpoint_present(body: &Value) -> bool {
    let Some(items) = body["input"].as_array() else {
        return false;
    };
    let tail_start = items
        .iter()
        .rposition(|item| {
            item["role"]
                .as_str()
                .is_some_and(|role| role.eq_ignore_ascii_case("user"))
        })
        .map_or(0, |index| index + 1);
    items[tail_start..].iter().any(|item| {
        item["role"]
            .as_str()
            .is_some_and(|role| role.eq_ignore_ascii_case("developer"))
            && message_text(item) == PROGRESS_LOOP_RECOVERY_MESSAGE
    })
}

fn append_progress_loop_checkpoint(body: &mut Value) {
    let Some(items) = body["input"].as_array_mut() else {
        return;
    };
    items.push(json!({
        "type":"message",
        "role":"developer",
        "content":[{"type":"input_text","text":PROGRESS_LOOP_RECOVERY_MESSAGE}]
    }));
}

fn textual_lifecycle_call(body: &Value) -> Option<(String, Value)> {
    let allowed = [
        "list_agents",
        "followup_task",
        "wait_agent",
        "interrupt_agent",
        "spawn_agent",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<HashSet<_>>();
    let declared = declared_tool_names(body);
    if allowed.is_disjoint(&declared) {
        return None;
    }
    let items = body["input"].as_array()?;
    for item in items.iter().rev() {
        if item["role"]
            .as_str()
            .is_none_or(|role| !role.eq_ignore_ascii_case("assistant"))
        {
            break;
        }
        let mut text = message_text(item).trim().to_owned();
        if text.is_empty() {
            continue;
        }
        if text.starts_with("```") && text.ends_with("```") {
            let lines: Vec<&str> = text.lines().collect();
            if lines.len() < 3 {
                return None;
            }
            text = lines[1..lines.len() - 1].join("\n").trim().to_owned();
        }
        if text.chars().count() > 2048 {
            return None;
        }
        let parsed = strict_json(&text)?;
        let entries = if parsed.is_array() {
            parsed.as_array().unwrap().clone()
        } else {
            vec![parsed]
        };
        if entries.len() != 1 || !entries[0].is_object() {
            return None;
        }
        let entry = &entries[0];
        let name = entry["name"].as_str()?;
        if !allowed.contains(name) || !declared.contains(name) {
            return None;
        }
        let parameters = entry["parameters"].clone();
        if !parameters.is_object() {
            return None;
        }
        return Some((name.to_owned(), parameters));
    }
    None
}

pub(super) fn textual_lifecycle_recovery_choices(body: &Value, choice: &str) -> HashSet<String> {
    let namespaces = declared_tool_namespaces(body);
    let declared = declared_tool_names(body);
    let declared_lifecycle: HashSet<String> = ["list_agents", "followup_task", "wait_agent"]
        .into_iter()
        .filter(|name| namespaces.get(*name).map(String::as_str) == Some("collaboration"))
        .filter(|name| declared.contains(*name))
        .map(str::to_owned)
        .collect();
    match choice {
        name @ ("list_agents" | "followup_task" | "wait_agent") => declared_lifecycle
            .contains(name)
            .then(|| HashSet::from([name.to_owned()]))
            .unwrap_or_default(),
        "required" => declared_lifecycle,
        _ => HashSet::new(),
    }
}

fn remember_progress_choice(body: &mut Value, choice: &str) {
    if !body["litellm_metadata"].is_object()
        && let Some(body) = body.as_object_mut()
    {
        body.insert("litellm_metadata".into(), json!({}));
    }
    let Some(metadata) = body["litellm_metadata"].as_object_mut() else {
        return;
    };
    if metadata
        .get(CLEANUP_KEY)
        .is_some_and(|state| !state.get("state").unwrap_or(&Value::Null).is_null())
    {
        return;
    }
    metadata.insert(
        CLEANUP_KEY.into(),
        json!({"tool_call_required":true,"injected_choice":choice}),
    );
}

fn apply_forced_tool_choice(body: &mut Value, choice: &Value) {
    body["tool_choice"] = choice.clone();
    for container in ["extra_body", "litellm_params"] {
        if !body[container].is_object()
            && let Some(body) = body.as_object_mut()
        {
            body.insert(container.into(), json!({}));
        }
        body[container]["tool_choice"] = choice.clone();
    }
}

fn progress_enabled() -> bool {
    std::env::var(PROGRESS_ENV).map_or(true, |value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no" | "disabled"
        )
    })
}

pub(super) fn has_automatic_function_tool(body: &Value) -> bool {
    progress_enabled()
        && !explicit_choice(body)
        && declared_tools(body).iter().any(|tool| {
            matches!(
                tool["type"].as_str(),
                Some("function" | "tool_search" | "custom")
            )
        })
}

fn progress_message_contract(body: &mut Value, codex: bool) -> bool {
    if !progress_enabled() || !codex || declared_tool_names(body).is_empty() {
        return false;
    }
    let (trailing_progress, trailing_commentary) = progress_tail(body);
    if trailing_progress == 0 || (explicit_choice(body) && injected_choice(body).is_none()) {
        return false;
    }
    let thinking = request_thinks(body);
    if thinking && trailing_progress < 2 {
        return false;
    }
    let lifecycle_choice = required_tool_call_choice(body);
    let textual_choice = textual_lifecycle_call(body).map(|(name, _)| name);
    if trailing_progress >= 2 && !progress_loop_checkpoint_present(body) {
        append_progress_loop_checkpoint(body);
    }
    // The checkpoint permits a final answer. Replayed commentary alone does
    // not justify forcing an unrelated tool or demoting that answer again.
    if trailing_commentary >= 2 && lifecycle_choice.is_none() && textual_choice.is_none() {
        return true;
    }
    let effective_choice = match lifecycle_choice.as_deref() {
        None | Some("required") => textual_choice,
        Some(choice) => Some(choice.to_owned()),
    };
    let forced = effective_choice.as_deref().map_or(
        json!("required"),
        |name| json!({"type":"function","name":name}),
    );
    let choice_name = effective_choice.as_deref().unwrap_or("required");
    remember_progress_choice(body, choice_name);
    apply_forced_tool_choice(body, &forced);
    true
}

pub(super) fn route_trace_context(body: &Value) -> Value {
    let mut context = serde_json::Map::new();
    if let Some(request_id) = super::context_window::request_id(body) {
        context.insert("request_id".into(), request_id.into());
    }
    let session = super::context_window::trace_session_value(body);
    if session.as_object().is_some_and(|values| !values.is_empty()) {
        context.insert("session".into(), session);
    }
    let model_group = body["model"]
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            ["litellm_metadata", "metadata"]
                .into_iter()
                .find_map(|key| {
                    body[key]["model_group"]
                        .as_str()
                        .map(str::trim)
                        .filter(|model| !model.is_empty())
                        .map(str::to_owned)
                })
        });
    if let Some(model_group) = model_group {
        context.insert("model_group".into(), model_group.into());
    }
    Value::Object(context)
}

pub(crate) fn route_trace_from_context(context: &Value, event: &str, fields: Value) -> Value {
    let mut payload = context.as_object().cloned().unwrap_or_default();
    payload.insert("event".into(), event.into());
    if let Some(fields) = fields.as_object() {
        for (key, value) in fields {
            payload.insert(key.clone(), value.clone());
        }
    }
    Value::Object(payload)
}

pub(super) fn route_trace(body: &Value, event: &str, fields: Value) -> Value {
    route_trace_from_context(&route_trace_context(body), event, fields)
}

/// Prepare a Codex Responses replay before it is dispatched.
///
/// Returns a terminal failure when repeated lifecycle calls exhausted their
/// recovery checkpoint. Otherwise the body carries both the upstream barrier
/// and the metadata the response half uses to enforce that same demand.
#[cfg(test)]
pub(super) fn prepare(body: &mut Value, headers: &HeaderMap) -> Result<(), Failure> {
    prepare_with_trace(body, headers).map(|_| ())
}

pub(super) fn prepare_with_settings(
    body: &mut Value,
    headers: &HeaderMap,
    settings: &crate::runtime::Runtime,
) -> Result<Vec<Value>, Failure> {
    prepare_turn(
        body,
        headers,
        settings.get(CLEANUP_ENV).as_deref() == Some("1"),
        alternating_tool_loop_hint_enabled(settings),
    )
}

#[cfg(test)]
fn prepare_with_trace(body: &mut Value, headers: &HeaderMap) -> Result<Vec<Value>, Failure> {
    prepare_turn(body, headers, true, true)
}

fn prepare_turn(
    body: &mut Value,
    headers: &HeaderMap,
    cleanup_enabled: bool,
    detect_alternating: bool,
) -> Result<Vec<Value>, Failure> {
    let mut traces = Vec::new();
    if let Some(removed) = super::historical_reasoning_note::remove_replayed_notes(body) {
        traces.push(route_trace(
            body,
            "codex_historical_reasoning_note_removed",
            json!({"removed_items": removed}),
        ));
    }
    // Compaction replays lifecycle history to summarize it, not to run tools.
    let codex_turn =
        has_codex_evidence(body, headers) && !super::audio::is_codex_compaction(headers, body);
    if cleanup_enabled {
        with_descendant_cleanup_barrier(body, codex_turn);
    }
    if codex_turn {
        if let Some(removed) =
            super::responses_transcript::remove_replayed_control_transcripts(body)
        {
            traces.push(route_trace(
                body,
                "codex_replayed_tool_control_transcript_removed",
                json!({"removed_items": removed}),
            ));
        }
    }
    // The protocol steps run descendant cleanup, the progress barrier, the
    // repeated-tool-loop contract and the handoff checkpoint in that order.
    if codex_turn {
        progress_message_contract(body, codex_turn);
        if descendant_tool_loop_exhausted(body) {
            return Err(Failure {
                message: "repeated descendant lifecycle tool calls without a changed result after the router's recovery checkpoint".into(),
            });
        }
    }
    if let Some(trace) = repeated_tool_loop_contract(body, headers, codex_turn, detect_alternating)
    {
        traces.push(trace);
    }
    if codex_turn {
        let trailing = super::codex_handoff::handoff_summary_tail_count(body);
        if super::codex_handoff::with_handoff_summary_contract(body, headers) {
            traces.push(route_trace(
                body,
                "codex_handoff_summary_checkpoint",
                json!({"trailing_handoff_summaries": trailing}),
            ));
        }
    }
    if codex_turn && let Some(adapted) = codex_workspace::with_tool_receipt(body) {
        *body = adapted;
    }
    if let Some(updated) = crate::responses_request::with_responses_native_extra_body(body) {
        *body = updated;
    }
    Ok(traces)
}

pub(super) fn required_tool_call_choice(body: &Value) -> Option<String> {
    let choice = &body["tool_choice"];
    if let Some(value) = choice.as_str() {
        if !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "" | "auto" | "required"
        ) {
            return None;
        }
    } else if choice.is_object() {
        if choice["type"] == "none" {
            return None;
        }
        if let Some(name) = tool_choice_name(choice)
            && !matches!(
                name.as_str(),
                "list_agents" | "followup_task" | "wait_agent"
            )
        {
            return None;
        }
    }
    let state = metadata_cleanup(body)
        .filter(|state| state["tool_call_required"] == true)
        .and_then(|state| state["state"].as_str())
        .map(str::to_owned)
        .or_else(|| descendant_state(body).map(str::to_owned));
    let state = state.as_deref();
    match state {
        None => injected_choice(body).filter(|choice| {
            matches!(
                choice.as_str(),
                "required" | "list_agents" | "followup_task" | "wait_agent"
            )
        }),
        Some("snapshot_missing" | "snapshot_invalidated") => Some("list_agents".into()),
        Some("interrupted_descendants") => Some("followup_task".into()),
        Some(state) if needs_descendant_wait(body, state) => Some("wait_agent".into()),
        Some(_) => Some("required".into()),
    }
}

/// Read the serialized attempt's choice. An adapter can remove or relax a
/// requirement even while the original replay still records it.
pub(super) fn required_tool_call_choice_on_wire(body: &Value) -> Option<String> {
    let choice = &body["tool_choice"];
    let kind = choice.as_str().or_else(|| choice["type"].as_str())?.trim();
    match kind.to_ascii_lowercase().as_str() {
        "" | "auto" | "none" => None,
        "required" | "any" => Some("required".into()),
        _ if choice.is_string() => Some(kind.to_owned()),
        _ => tool_choice_name(choice),
    }
}

/// How many tool-free assistant messages form the tail of the current turn.
///
/// The client records each one as a completed action, so a second text-only
/// response after the router already continued the step is a loop. The limit
/// keeps that loop bounded while one ordinary continuation stays untouched.
pub(super) fn required_tool_call_trailing_progress(body: &Value) -> usize {
    progress_tail(body).0
}

fn progress_tail(body: &Value) -> (usize, usize) {
    let Some(items) = body["input"].as_array() else {
        return (0, 0);
    };
    let mut trailing = 0usize;
    let mut commentary = 0usize;
    for item in items {
        let item_type = item["type"].as_str();
        if matches!(
            item_type,
            Some(
                "function_call"
                    | "function_call_output"
                    | "custom_tool_call"
                    | "custom_tool_call_output"
                    | "tool_search_call"
                    | "tool_search_output"
            )
        ) {
            trailing = 0;
            commentary = 0;
            continue;
        }
        let role = item["role"].as_str().unwrap_or_default();
        if role.eq_ignore_ascii_case("developer")
            && message_text(item) == PROGRESS_LOOP_RECOVERY_MESSAGE
        {
            continue;
        }
        if role.eq_ignore_ascii_case("user") && synthetic_user_message(item, &HashSet::new()) {
            continue;
        }
        if !role.is_empty() && !role.eq_ignore_ascii_case("assistant") {
            trailing = 0;
            commentary = 0;
            continue;
        }
        if !role.eq_ignore_ascii_case("assistant") {
            continue;
        }
        if !message_text(item).trim().is_empty() {
            trailing += 1;
            if item["phase"] == "commentary" {
                commentary += 1;
            } else {
                commentary = 0;
            }
        }
    }
    (trailing, commentary)
}

pub(super) fn required_call_unanswered_message(model: &str, choice: &str) -> String {
    let target = if choice.is_empty() || choice == "required" {
        "a tool call".to_owned()
    } else {
        format!("`{choice}`")
    };
    format!(
        "{model} answered in text without making {target}, which this turn requires before it can finish. The router continued the step twice and the route still returned no call, so it stopped the turn instead of replaying it forever; review the current work and start a new turn."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn root_request() -> Value {
        json!({
            "call_type":"aresponses",
            "model":"default-chat",
            "stream":true,
            "instructions":"Keep the requested implementation complete and tested.",
            "client_metadata":{"x-codex-turn-metadata":"{\"request_kind\":\"turn\"}"},
            "input":[
                {
                    "type":"additional_tools",
                    "role":"developer",
                    "tools":[{
                        "type":"namespace",
                        "name":"collaboration",
                        "tools":[
                            {"type":"function","name":"list_agents"},
                            {"type":"function","name":"interrupt_agent"},
                            {"type":"function","name":"spawn_agent"},
                            {"type":"function","name":"followup_task"}
                        ]
                    }]
                },
                {"role":"user","content":"Implement the change."}
            ],
            "tools":[]
        })
    }

    fn as_root(mut request: Value) -> Value {
        request["input"].as_array_mut().unwrap().insert(
            1,
            json!({
                "type":"message",
                "role":"developer",
                "content":[{"type":"input_text","text":"You are `/root`, the primary agent in a team of agents."}]
            }),
        );
        request["tool_choice"] = json!("auto");
        request
    }

    fn append_call(request: &mut Value, id: &str, name: &str, arguments: &str, output: &str) {
        request["input"].as_array_mut().unwrap().extend([
            json!({
                "type":"function_call",
                "call_id":id,
                "name":name,
                "namespace":"collaboration",
                "arguments":arguments
            }),
            json!({
                "type":"function_call_output",
                "call_id":id,
                "output":output
            }),
        ]);
    }

    fn snapshot(running: &[&str], interrupted: &[&str]) -> String {
        let mut agents = vec![json!({"agent_name":"/root","agent_status":"running"})];
        for name in running {
            agents.push(json!({"agent_name":name,"agent_status":"running"}));
        }
        for name in interrupted {
            agents.push(json!({"agent_name":name,"agent_status":"interrupted"}));
        }
        json!({"agents":agents}).to_string()
    }

    #[test]
    fn root_without_history_and_generic_clients_keep_their_choice() {
        let body = as_root(root_request());
        assert_eq!(descendant_state(&body), None);
        let mut copied = body.clone();
        assert!(prepare(&mut copied, &HeaderMap::new()).is_ok());
        assert_eq!(copied["tool_choice"], "auto");

        let generic = json!({
            "input":[
                {"type":"additional_tools","tools":[{"type":"namespace","name":"utilities","tools":[{"type":"function","name":"lookup"}]}]},
                {"role":"user","content":"hi"}
            ]
        });
        assert!(!has_codex_evidence(&generic, &HeaderMap::new()));
    }

    #[test]
    fn lifted_image_replay_parts_are_turn_internal_context() {
        let authors = HashSet::new();
        for content in [
            json!([
                {"type":"input_text","text":"Tool result call_image, image 1."},
                {"type":"input_text","text":"[图片 IMG-001 已省略｜工具结果｜1 张｜第 2 轮]"}
            ]),
            json!([{
                "type":"input_text",
                "text":"Tool result call_image, image 1.\n[Image IMG-002 omitted | tool result | 1 image | turn 3]"
            }]),
            json!([
                {"type":"input_text","text":"Tool result call_image, image 1."},
                {"type":"input_text","text":"[图片 IMG-003 已提供｜工具结果｜1 张｜第 2 轮]"},
                {"type":"input_image","image_url":"data:image/png;base64,AAAA"}
            ]),
            json!([
                {"type":"input_text","text":"Tool result call_image, image 1."},
                {"type":"input_text","text":"[IMG-004 的原图：tool result]"}
            ]),
        ] {
            let item = json!({"role":"user","content":content});
            assert!(!user_message_starts_turn(&item, &authors));
        }

        let plain_placeholder = json!({
            "role":"user",
            "content":[{"type":"input_text","text":"[original of IMG-005: tool result]"}]
        });
        assert!(user_message_starts_turn(&plain_placeholder, &authors));
    }

    #[test]
    fn bridged_final_author_ids_are_synthetic_turn_context() {
        let request = json!({
            "litellm_metadata":{"agent_message_items_bridged":{"descendant_final_authors":{
                "msg_bridge_1":"/root/audit_child"
            }}},
            "input":[
                {"type":"message","role":"user","id":"msg_bridge_1","content":"Child final answer"}
            ]
        });
        let authors = descendant_final_authors(&request, request["input"].as_array().unwrap());
        assert!(authors.contains("msg_bridge_1"));
        assert!(!user_message_starts_turn(&request["input"][0], &authors));
    }

    #[test]
    fn bridged_final_author_user_message_ends_the_trailing_progress_tail() {
        let mut request = json!({
            "litellm_metadata":{"agent_message_items_bridged":{"descendant_final_authors":{
                "msg_bridge_1":"/root/audit_child"
            }}},
            "input":[
                {"role":"user","content":"Task"},
                {"role":"assistant","content":"progress one"},
                {"role":"assistant","content":"progress two"},
                {"type":"message","role":"user","id":"msg_bridge_1","content":"Child final answer"}
            ]
        });
        assert_eq!(required_tool_call_trailing_progress(&request), 0);
        request["input"].as_array_mut().unwrap().push(json!({
            "role":"assistant","content":"progress after child"
        }));
        assert_eq!(required_tool_call_trailing_progress(&request), 1);
    }

    #[test]
    fn rejected_agent_arguments_do_not_create_or_mutate_descendant_state() {
        let error = "failed to parse function arguments: unknown field 'input'";
        for name in LIFECYCLE_LOOP_TOOLS {
            let mut request = as_root(root_request());
            append_call(&mut request, "bad", name, r#"{"input":"test"}"#, error);
            assert_eq!(descendant_state(&request), None, "{name}");
            prepare(&mut request, &HeaderMap::new()).unwrap();
            assert_eq!(request["tool_choice"], "auto");
            assert_eq!(required_tool_call_choice(&request), None);
        }

        let mut request = as_root(root_request());
        append_call(
            &mut request,
            "spawn",
            "spawn_agent",
            "{}",
            r#"{"task_name":"/root/audit"}"#,
        );
        append_call(&mut request, "bad", "followup_task", "{}", error);
        assert_eq!(descendant_state(&request), Some("snapshot_invalidated"));
        append_call(
            &mut request,
            "list",
            "list_agents",
            "{}",
            &snapshot(&["/root/audit"], &[]),
        );
        for name in ["interrupt_agent", "followup_task", "wait_agent"] {
            append_call(
                &mut request,
                name,
                name,
                r#"{"target":"/root/audit","input":"test"}"#,
                error,
            );
            assert_eq!(descendant_state(&request), Some("active_descendants"));
        }
    }

    #[test]
    fn adapted_wire_choice_overrides_injected_descendant_choice() {
        let mut request = as_root(root_request());
        append_call(&mut request, "spawn", "spawn_agent", "{}", "{}");
        prepare(&mut request, &HeaderMap::new()).unwrap();
        assert_eq!(
            required_tool_call_choice(&request).as_deref(),
            Some("list_agents")
        );
        let (adapted, forced) = deepseek_pre_send_adaptation(&request, "openai/responses", true);
        assert!(forced);
        assert_eq!(required_tool_call_choice_on_wire(&adapted), None);
        assert_eq!(
            required_tool_call_choice_on_wire(&request).as_deref(),
            Some("list_agents")
        );
    }

    #[test]
    fn lifecycle_barrier_mirrors_the_wire_choice_into_litellm_params() {
        let mut request = as_root(root_request());
        append_call(
            &mut request,
            "call-stale-snapshot",
            "list_agents",
            r#"{"path_prefix":"/root"}"#,
            "",
        );
        request["litellm_params"] = json!({"model":"openai/test"});
        prepare(&mut request, &HeaderMap::new()).unwrap();
        assert_eq!(
            request["tool_choice"],
            json!({"type":"function","name":"list_agents"})
        );
        assert_eq!(
            request["litellm_params"]["tool_choice"],
            request["tool_choice"]
        );
    }

    #[test]
    fn new_user_turn_does_not_inherit_stale_interrupted_children() {
        for (current, expected_state, expected_choice) in [
            ("", None, None),
            (
                r#"{"agents":[{"agent_name":"/root","agent_status":"running"},{"agent_name":"/root/b7h4_class_deepening","agent_status":"running"}]}"#,
                Some("active_descendants"),
                Some(json!("required")),
            ),
        ] {
            let mut request = as_root(root_request());
            append_call(
                &mut request,
                "call-old-snapshot",
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                &snapshot(&["/root/b7h4_class_evidence"], &[]),
            );
            append_call(
                &mut request,
                "call-old-interrupt",
                "interrupt_agent",
                r#"{"target":"/root/b7h4_class_evidence"}"#,
                r#"{"previous_status":"running"}"#,
            );
            append_call(
                &mut request,
                "call-stale-snapshot",
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                &snapshot(&["/root/b7h4_class_evidence"], &[]),
            );
            request["input"]
                .as_array_mut()
                .unwrap()
                .push(json!({"role":"user","content":"Continue with the current task."}));
            append_call(
                &mut request,
                "call-current-snapshot",
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                if current.is_empty() {
                    r#"{"agents":[{"agent_name":"/root","agent_status":"running"}]}"#
                } else {
                    r#"{"agents":[{"agent_name":"/root","agent_status":"running"},{"agent_name":"/root/b7h4_class_deepening","agent_status":"running"}]}"#
                },
            );
            assert_eq!(descendant_state(&request), expected_state);
            assert!(prepare(&mut request, &HeaderMap::new()).is_ok());
            assert_eq!(
                request["tool_choice"],
                expected_choice.unwrap_or_else(|| json!("auto"))
            );
        }
    }

    #[test]
    fn followup_releases_interrupted_state_and_requires_wait_agent() {
        let mut request = as_root(root_request());
        request["input"][0]["tools"][0]["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"function","name":"wait_agent"}));
        append_call(
            &mut request,
            "call-previous-snapshot",
            "list_agents",
            r#"{"path_prefix":"/root"}"#,
            &snapshot(&["/root/old-audit", "/root/audit"], &[]),
        );
        append_call(
            &mut request,
            "call-stop-old-audit",
            "interrupt_agent",
            r#"{"target":"/root/old-audit"}"#,
            r#"{"previous_status":"running"}"#,
        );
        request["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":"Continue the current audit."}));
        append_call(
            &mut request,
            "call-current-interrupted-snapshot",
            "list_agents",
            r#"{"path_prefix":"/root"}"#,
            &snapshot(&[], &["/root/audit"]),
        );
        prepare(&mut request, &HeaderMap::new()).unwrap();
        assert_eq!(
            request["tool_choice"],
            json!({"type":"function","name":"followup_task"})
        );
        assert_eq!(
            required_tool_call_choice(&request).as_deref(),
            Some("followup_task")
        );

        append_call(
            &mut request,
            "call-resume-current-audit",
            "followup_task",
            r#"{"target":"/root/audit","message":"Continue the existing audit."}"#,
            r#"{"status":"running"}"#,
        );
        append_call(
            &mut request,
            "call-running-audit-snapshot",
            "list_agents",
            r#"{"path_prefix":"/root"}"#,
            &snapshot(&["/root/audit"], &[]),
        );
        assert_eq!(
            descendant_state(&request),
            Some("awaiting_descendant_result")
        );
        request["tool_choice"] = json!("auto");
        prepare(&mut request, &HeaderMap::new()).unwrap();
        assert_eq!(
            request["tool_choice"],
            json!({"type":"function","name":"wait_agent"})
        );
        assert_eq!(
            required_tool_call_choice(&request).as_deref(),
            Some("wait_agent")
        );
        assert_eq!(
            required_tool_call_choice_on_wire(&request).as_deref(),
            Some("wait_agent")
        );
        request["tool_choice"] = json!("auto");
        forget_injected_choice(&mut request);
        assert_eq!(required_tool_call_choice_on_wire(&request), None);
    }

    #[test]
    fn unchanged_active_snapshots_request_a_wait_even_after_checkpoint() {
        let mut body = as_root(root_request());
        body["tools"] = json!([{"type":"function","name":"wait_agent"}]);
        let snap = snapshot(&["/root/audit"], &[]);
        for i in 0..LOOP_THRESHOLD {
            append_call(
                &mut body,
                &format!("list-{i}"),
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                &snap,
            );
        }
        assert_eq!(
            required_tool_call_choice(&body).as_deref(),
            Some("wait_agent")
        );
        prepare(&mut body, &HeaderMap::new()).unwrap();
        assert_eq!(
            body["tool_choice"],
            json!({"type":"function","name":"wait_agent"})
        );
        assert_eq!(
            required_tool_call_choice(&body).as_deref(),
            Some("wait_agent")
        );
    }

    #[test]
    fn lifecycle_loop_gets_one_checkpoint_then_becomes_terminal() {
        let mut request = as_root(root_request());
        append_call(
            &mut request,
            "call-active",
            "spawn_agent",
            r#"{"message":"audit"}"#,
            r#"{"status":"running"}"#,
        );
        for index in 0..3 {
            append_call(
                &mut request,
                &format!("call-ordinary-{index}"),
                "inspect",
                &format!(r#"{{"step":{index}}}"#),
                r#"{"ok":true}"#,
            );
        }
        assert!(!descendant_tool_loop_exhausted(&request));
        prepare(&mut request, &HeaderMap::new()).unwrap();
        assert_eq!(
            request["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| {
                    item["role"] == "developer" && message_text(item) == LOOP_RECOVERY_MESSAGE
                })
                .count(),
            0
        );

        let mut looped = as_root(root_request());
        let snap = snapshot(&["/root/audit"], &[]);
        for index in 0..LOOP_THRESHOLD {
            append_call(
                &mut looped,
                &format!("call-loop-{index}"),
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                &snap,
            );
        }
        let before = looped["input"].clone();
        prepare(&mut looped, &HeaderMap::new()).unwrap();
        let original = before.as_array().unwrap();
        let current = looped["input"].as_array().unwrap();
        assert_eq!(&current[..original.len()], original.as_slice());
        assert_eq!(
            looped["input"].as_array().unwrap().last().unwrap()["role"],
            "developer"
        );
        assert!(!descendant_tool_loop_exhausted(&looped));

        let mut continued = as_root(root_request());
        for index in 0..LOOP_EXHAUSTED_THRESHOLD {
            append_call(
                &mut continued,
                &format!("call-continued-{index}"),
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                &snap,
            );
        }
        assert!(descendant_tool_loop_exhausted(&continued));
        assert!(
            prepare(&mut continued, &HeaderMap::new())
                .unwrap_err()
                .message
                .contains("repeated descendant")
        );

        let mut changed = as_root(root_request());
        for index in 0..LOOP_THRESHOLD {
            append_call(
                &mut changed,
                &format!("call-changed-{index}"),
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                &snap,
            );
        }
        append_call(
            &mut changed,
            "call-changed-last",
            "list_agents",
            r#"{"path_prefix":"/root"}"#,
            &snapshot(&[], &[]),
        );
        assert!(!descendant_tool_loop_exhausted(&changed));

        let mut alternating = as_root(root_request());
        for index in 0..6 {
            let (name, arguments, output) = if index % 2 == 0 {
                ("followup_task", r#"{"target":"/root/audit"}"#, "")
            } else {
                ("list_agents", r#"{"path_prefix":"/root"}"#, snap.as_str())
            };
            append_call(
                &mut alternating,
                &format!("call-alternating-{index}"),
                name,
                arguments,
                output,
            );
        }
        let evidence = loop_evidence(&alternating);
        assert_eq!(evidence.active_lifecycle_repeated_pairs, 6);
        prepare(&mut alternating, &HeaderMap::new()).unwrap();
        assert_eq!(
            alternating["input"].as_array().unwrap().last().unwrap()["role"],
            "developer"
        );
    }

    #[test]
    fn goal_context_message_starts_a_fresh_loop_evidence_segment() {
        let snap = snapshot(&["/root/audit"], &[]);
        let mut continued = as_root(root_request());
        for index in 0..LOOP_EXHAUSTED_THRESHOLD {
            append_call(
                &mut continued,
                &format!("call-goal-loop-{index}"),
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                &snap,
            );
        }
        assert!(descendant_tool_loop_exhausted(&continued));
        assert_eq!(descendant_state(&continued), Some("active_descendants"));
        assert!(
            prepare(&mut continued.clone(), &HeaderMap::new())
                .unwrap_err()
                .message
                .contains("repeated descendant")
        );

        for source in ["goal", "user_goal"] {
            let mut goal_turn = continued.clone();
            goal_turn["input"].as_array_mut().unwrap().push(json!({
                "type":"message",
                "role":"user",
                "content":[{
                    "type":"input_text",
                    "text":format!(
                        "<codex_internal_context source=\"{source}\">\nContinue working toward the active thread goal.\n</codex_internal_context>"
                    )
                }]
            }));
            assert!(!descendant_tool_loop_exhausted(&goal_turn), "{source}");
            // The goal continuation starts loop evidence afresh without
            // resetting the root's outstanding descendant-cleanup state.
            assert_eq!(
                descendant_state(&goal_turn),
                Some("active_descendants"),
                "{source}"
            );
            let input_before = goal_turn["input"].as_array().unwrap().len();
            prepare(&mut goal_turn, &HeaderMap::new()).unwrap();
            let input_after = goal_turn["input"].as_array().unwrap();
            assert_eq!(input_after.len(), input_before, "{source}");
            assert_eq!(
                required_tool_call_choice(&goal_turn).as_deref(),
                Some("required"),
                "{source}"
            );
        }
    }

    #[test]
    fn loop_evidence_goal_context_segment_detection_matches_the_original_scan() {
        let message = |text: &str| {
            json!({
                "role":"user",
                "content":[{"type":"input_text","text":text}]
            })
        };
        for accepted in [
            r#"<codex_internal_context source="goal">"#,
            r#"<codex_internal_context source='user_goal'>"#,
            "  \n<CODEX_INTERNAL_CONTEXT SOURCE = 'goal'>",
            r#"<codex_internal_context foo="x" source="user_goal" note="y">"#,
            r#"<codex_internal_context data-source="goal">"#,
            r#"<codex_internal_context source="GOAL"--> "#,
            "<codex_internal_context source\n=\n\"goal\">",
        ] {
            assert!(
                loop_evidence_starts_segment(&message(accepted)),
                "{accepted}"
            );
        }
        // A synthetic user-role item (an agent message) still reaches the
        // goal-context branch, while text outside the opening tag does not.
        for accepted in [
            r#"<codex_internal_context source="goal">"#,
            "  <codex_internal_context source=\"user_goal\">",
        ] {
            let mut item = message(accepted);
            item["id"] = json!("amsg_goal_1");
            assert!(loop_evidence_starts_segment(&item), "{accepted}");
        }
        let plain = json!({
            "role":"user",
            "content":"<codex_internal_context source=\"goal\">"
        });
        assert!(loop_evidence_starts_segment(&plain));
        let mut synthetic_prefix = message(r#"prefix <codex_internal_context source="goal">"#);
        synthetic_prefix["id"] = json!("amsg_goal_2");
        assert!(!loop_evidence_starts_segment(&synthetic_prefix));

        for rejected in [
            r#"<codex_internal_context source="environment">"#,
            r#"<codex_internal_context source="goals">"#,
            r#"<codex_internal_context source="goal_x">"#,
            r#"<codex_internal_context source="user_goal ">"#,
            r#"<codex_internal_context xsource="goal">"#,
            r#"<codex_internal_context _source="goal">"#,
            r#"<codex_internal_context source=goal>"#,
            r#"<codex_internal_context source="goal"#,
            r#"<codex_internal_context>"#,
            r#"<codex_internal_context><source="goal">"#,
        ] {
            assert!(
                !loop_evidence_starts_segment(&message(rejected)),
                "{rejected}"
            );
        }
        let assistant = json!({
            "role":"assistant",
            "content":"<codex_internal_context source=\"goal\">"
        });
        assert!(!loop_evidence_starts_segment(&assistant));
    }

    #[test]
    fn handoff_continuation_checkpoint_resets_loop_evidence() {
        let snap = snapshot(&["/root/audit"], &[]);
        let mut request = as_root(root_request());
        for index in 0..3 {
            append_call(
                &mut request,
                &format!("call-handoff-loop-{index}"),
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                &snap,
            );
        }
        let before = loop_evidence(&request);
        assert_eq!(before.repeated_pairs, 3);
        assert_eq!(before.active_repeated_pairs, 3);
        assert_eq!(before.active_lifecycle_repeated_pairs, 3);

        request["input"].as_array_mut().unwrap().push(json!({
            "type":"message",
            "role":"developer",
            "content":[{
                "type":"input_text",
                "text":super::super::codex_handoff::HANDOFF_CONTINUATION_MESSAGE
            }]
        }));
        let after = loop_evidence(&request);
        assert_eq!(after.repeated_pairs, 3);
        assert_eq!(after.active_repeated_pairs, 0);
        assert_eq!(after.active_lifecycle_repeated_pairs, 0);
        assert_eq!(after.tail_tool.as_deref(), Some("list_agents"));
    }

    #[test]
    fn prepare_with_trace_records_replayed_control_transcript_with_request_context() {
        let mut request = root_request();
        request["request_id"] = json!("req-transcript-trace");
        request["metadata"] = json!({"thread_id":"thread-transcript-trace"});
        let leaked = json!({
            "id":"msg_leak",
            "type":"message",
            "role":"assistant",
            "phase":"commentary",
            "content":[{
                "type":"output_text",
                "text":"User had Google tabs already. We can use their existing Google search tab."
            }]
        });
        let call = json!({
            "type":"function_call",
            "name":"check",
            "call_id":"call_check",
            "arguments":"{}"
        });
        let output = json!({
            "type":"function_call_output",
            "call_id":"call_check",
            "output":"ok"
        });
        request["input"].as_array_mut().unwrap().extend([
            leaked.clone(),
            call.clone(),
            output.clone(),
            leaked,
            call,
            output,
        ]);

        let traces = prepare_with_trace(&mut request, &HeaderMap::new()).unwrap();
        let trace = traces
            .iter()
            .find(|trace| trace["event"] == "codex_replayed_tool_control_transcript_removed")
            .unwrap();
        assert_eq!(trace["removed_items"], 2);
        assert_eq!(trace["request_id"], "req-transcript-trace");
        assert_eq!(trace["session"]["id"], "thread-transcript-trace");
        assert_eq!(trace["session"]["id_path"], "metadata.thread_id");
        assert_eq!(trace["model_group"], "default-chat");
        assert_eq!(request["input"].as_array().unwrap().len(), 6);
    }

    #[test]
    fn prepare_with_trace_records_handoff_checkpoint_with_request_context() {
        let mut request = root_request();
        request["request_id"] = json!("req-handoff-trace");
        request["metadata"] = json!({"thread_id":"thread-handoff-trace"});
        request["reasoning"] = json!({"effort":"max","summary":"auto"});
        let handoff = [
            "1. Primary Request and Intent:",
            "   The user asked to clean local leftover files to free disk space.",
            "2. Key Technical Concepts:",
            "   - macOS disk usage with df and du.",
            "3. Files and Code Sections:",
            "   - work/tmp-kill-list.txt records the deletion list.",
            "4. Errors and fixes:",
            "   - Three temp directories were owned by root.",
            "5. Problem Solving:",
            "   - Deleted 582 entries under /private/tmp.",
            "6. All user messages:",
            "   - Clean up local leftover files.",
            "7. Pending Tasks:",
            "   - Clear ~/.codex/.tmp, caches and logs next.",
            "8. Current Work:",
            "   - Just finished the /private/tmp deletion.",
            "9. Optional Next Step:",
            "   - Continue with stale ~/.codex/.tmp git-* directories.",
        ]
        .join("\n");
        request["input"].as_array_mut().unwrap().push(json!({
            "id":"msg_handoff",
            "type":"message",
            "role":"assistant",
            "content":[{"type":"output_text","text":handoff}]
        }));

        let traces = prepare_with_trace(&mut request, &HeaderMap::new()).unwrap();
        let trace = traces
            .iter()
            .find(|trace| trace["event"] == "codex_handoff_summary_checkpoint")
            .unwrap();
        assert_eq!(trace["trailing_handoff_summaries"], 1);
        assert_eq!(trace["request_id"], "req-handoff-trace");
        assert_eq!(trace["session"]["id"], "thread-handoff-trace");
        assert_eq!(trace["session"]["id_path"], "metadata.thread_id");
        assert_eq!(trace["model_group"], "default-chat");
        assert_eq!(
            request["input"].as_array().unwrap().last().unwrap()["content"][0]["text"],
            super::super::codex_handoff::HANDOFF_CONTINUATION_MESSAGE
        );
    }

    #[test]
    fn progress_tail_forces_a_call_and_names_an_exact_lifecycle_transcript() {
        let mut request = as_root(root_request());
        request["reasoning"] = json!({"effort":"max","summary":"auto"});
        request["input"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":[{"type":"output_text","text":"[{\"name\":\"list_agents\",\"parameters\":{}}]"}]}),
            json!({"role":"assistant","content":[{"type":"output_text","text":"[{\"name\":\"list_agents\",\"parameters\":{}}]"}]}),
        ]);
        assert_eq!(textual_lifecycle_call(&request).unwrap().0, "list_agents");
        prepare(&mut request, &HeaderMap::new()).unwrap();
        let expected = json!({"type":"function","name":"list_agents"});
        assert_eq!(request["tool_choice"], expected);
        assert_eq!(request["extra_body"]["tool_choice"], expected);
        assert_eq!(request["litellm_params"]["tool_choice"], expected);
        assert_eq!(
            required_tool_call_choice(&request).as_deref(),
            Some("list_agents")
        );
        assert_eq!(
            request["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| message_text(item) == PROGRESS_LOOP_RECOVERY_MESSAGE)
                .count(),
            1
        );
    }

    #[test]
    fn commentary_checkpoint_allows_a_final_answer_without_forcing_unrelated_work() {
        let mut request = as_root(root_request());
        request["reasoning"] = json!({"effort":"max"});
        for _ in 0..2 {
            request["input"].as_array_mut().unwrap().push(json!({
                "role":"assistant", "phase":"commentary", "content":"Checking."
            }));
        }
        prepare(&mut request, &HeaderMap::new()).unwrap();
        assert!(progress_loop_checkpoint_present(&request));
        assert_eq!(request["tool_choice"], "auto");
        assert_eq!(required_tool_call_choice(&request), None);
    }

    #[test]
    fn one_progress_message_waits_for_thinking_but_holds_a_non_thinking_turn() {
        let mut thinking = as_root(root_request());
        thinking["reasoning"] = json!({"effort":"max","summary":"auto"});
        thinking["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"assistant","content":[{"type":"output_text","text":"progress"}]}));
        prepare(&mut thinking, &HeaderMap::new()).unwrap();
        assert_eq!(thinking["tool_choice"], "auto");

        thinking["reasoning"] = json!({"effort":"none"});
        prepare(&mut thinking, &HeaderMap::new()).unwrap();
        assert_eq!(thinking["tool_choice"], "required");
    }

    #[test]
    fn one_deepseek_progress_message_stays_automatic_when_thinking() {
        let mut request = as_root(root_request());
        request["model"] = "deepseek-v4.1-flash".into();
        request["reasoning"] = json!({"effort":"max","summary":"auto"});
        request["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"assistant","content":[{"type":"output_text","text":"progress"}]}));
        prepare(&mut request, &HeaderMap::new()).unwrap();
        assert_eq!(request["tool_choice"], "auto");
        assert_eq!(required_tool_call_choice(&request), None);
    }

    #[test]
    fn only_actionable_first_person_commitments_count_as_tool_work() {
        for text in [
            "我会先检查日志，再运行测试。",
            "我会把这次修复收尾。先确认测试环境，再检查日志并同步到本地。",
            "我将查看真实的运行情况。",
            "我来读取这个文件。",
            "复现时发现窗口已铺满屏幕。我正在用隔离实例区分两种可能：没有触发，还是触发后没有执行还原；这决定修复位置。",
            "已定位到异常。\n我正在核对路由记录。",
            "I'll check the logs and run the test.",
            "I will inspect the running process.",
            "I'm going to fix the routing and verify the result.",
            "Let me read the configuration.",
        ] {
            assert!(message_promises_tool_work(&json!({"content":text})));
        }
        for text in [
            "我先解释原因，结论如下。",
            "我会介绍这种情况。",
            "我先检查了日志，错误来自上游。",
            "我会先检查日志。结果是配置缺失。",
            "我将说明如何运行测试。",
            "已经复现。我正在用隔离实例验证。结果是事件未触发。",
            "示例文案是“我正在检查日志。”",
            "我正在使用修复后的版本。",
            "我正在等待你的确认。",
            "I'll check the logs. The service is healthy.",
            "I will run the tests.\nAll checks passed.",
            "I'll checkmate next move.",
            "The answer is 42.",
            "I will explain how this works.",
            "This is a recommendation to inspect the logs.",
        ] {
            assert!(!message_promises_tool_work(&json!({"content":text})));
        }
    }

    #[test]
    fn printed_lifecycle_transcript_must_be_unique_exact_and_declared() {
        let mut request = as_root(root_request());
        let assistant =
            |text: &str| json!({"role":"assistant","content":[{"type":"output_text","text":text}]});
        request["input"]
            .as_array_mut()
            .unwrap()
            .push(assistant("[{\"name\":\"list_agents\",\"parameters\":{}},{\"name\":\"wait_agent\",\"parameters\":{}}]"));
        assert!(textual_lifecycle_call(&request).is_none());

        request["input"].as_array_mut().unwrap().pop();
        request["input"].as_array_mut().unwrap().push(assistant(
            "[{\"name\":\"list_agents\",\"parameters\":{},\"parameters\":{}}]",
        ));
        assert!(textual_lifecycle_call(&request).is_none());

        request["input"].as_array_mut().unwrap().pop();
        request["input"].as_array_mut().unwrap().push(assistant(
            "```json\n[{\"name\":\"followup_task\",\"parameters\":{\"target\":\"/root/audit\",\"message\":\"continue\"}}]\n```",
        ));
        assert_eq!(textual_lifecycle_call(&request).unwrap().0, "followup_task");
        request["tool_choice"] = json!("required");
        remember_progress_choice(&mut request, "required");
        assert_eq!(
            textual_lifecycle_recovery_choices(&request, "required"),
            HashSet::from(["list_agents".to_owned(), "followup_task".to_owned()])
        );
    }

    #[test]
    fn tool_search_declaration_covers_hosted_additional_and_bridged_shapes() {
        let mut request = root_request();
        assert!(!declares_tool_search(&request));

        request["tools"] = json!([{"type":"tool_search","execution":"client"}]);
        assert!(declares_tool_search(&request));

        request["tools"] =
            json!([{"type":"function","name":"tool_search","parameters":{"type":"object"}}]);
        assert!(declares_tool_search(&request));

        request["tools"] = json!([]);
        request["input"][0]["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"tool_search","execution":"client"}));
        assert!(declares_tool_search(&request));

        let mut nested_output = root_request();
        nested_output["input"].as_array_mut().unwrap().push(json!({
            "role":"user",
            "content":[{"type":"input_text","text":"loaded tools"}],
            "metadata":{
                "nested":{
                    "type":"tool_search_output",
                    "tools":[{"type":"tool_search","execution":"client"}]
                }
            }
        }));
        assert!(declares_tool_search(&nested_output));
    }

    #[test]
    fn active_descendant_turn_keeps_tool_search_under_required_barrier() {
        let mut request = as_root(root_request());
        request["reasoning"] = json!({"effort":"ultra","summary":"detailed"});
        append_call(
            &mut request,
            "call-active-list",
            "list_agents",
            "{}",
            r#"{"agents":[{"agent_name":"/root/audit","agent_status":"running"}]}"#,
        );
        request["tools"] = json!([{"type":"tool_search","execution":"client"}]);
        prepare(&mut request, &HeaderMap::new()).unwrap();
        assert_eq!(request["tool_choice"], "required");
        assert_eq!(
            required_tool_call_choice(&request).as_deref(),
            Some("required")
        );
        assert!(declares_tool_search(&request));
    }

    fn script_edit_pair(index: usize, old: &str, new: &str) -> (Value, Value) {
        let cmd = format!(
            "python3 - <<'PY'\nfrom pathlib import Path\np = Path('draft.txt')\nt = p.read_text()\nt = t.replace({old:?}, {new:?})\np.write_text(t)\nPY"
        );
        (
            json!({
                "type": "function_call",
                "name": "exec_command",
                "namespace": "functions",
                "call_id": format!("call-script-{index}"),
                "status": "completed",
                "arguments": json!({"cmd": cmd, "workdir": "/repo"}).to_string(),
            }),
            json!({
                "type": "function_call_output",
                "call_id": format!("call-script-{index}"),
                "output": "Process exited with code 0",
                "status": "completed",
            }),
        )
    }

    #[test]
    fn repeated_tool_loop_evidence_and_recovery_note() {
        let mut request = as_root(root_request());
        for index in 0..3 {
            append_call(
                &mut request,
                &format!("call-repeat-{index}"),
                "exec_command",
                "{}",
                "same",
            );
        }
        let evidence = loop_evidence(&request);
        assert_eq!(evidence.repeated_pairs, 3);
        assert_eq!(evidence.active_repeated_pairs, 3);
        assert!(evidence.confirmed());
        let traces = prepare_with_trace(&mut request, &HeaderMap::new()).unwrap();
        let trace = traces
            .iter()
            .find(|trace| trace["event"] == "codex_tool_loop_recovery")
            .unwrap();
        assert_eq!(trace["recovery_reason"], "repeated_tool_loop");
        assert_eq!(trace["repeated_tool_pairs"], 3);
        assert_eq!(trace["edit_revisits"], 0);
        assert_eq!(
            message_text(request["input"].as_array().unwrap().last().unwrap()),
            LOOP_RECOVERY_MESSAGE
        );
        let again = prepare_with_trace(&mut request, &HeaderMap::new()).unwrap();
        assert!(
            again
                .iter()
                .all(|trace| trace["event"] != "codex_tool_loop_recovery")
        );
    }

    #[test]
    fn repeated_tool_loop_requires_the_same_result() {
        let mut request = as_root(root_request());
        for index in 0..3 {
            append_call(
                &mut request,
                &format!("call-diff-{index}"),
                "exec_command",
                "{}",
                &format!("result-{index}"),
            );
        }
        assert_eq!(loop_evidence(&request).repeated_pairs, 1);
        let traces = prepare_with_trace(&mut request, &HeaderMap::new()).unwrap();
        assert!(
            traces
                .iter()
                .all(|trace| trace["event"] != "codex_tool_loop_recovery")
        );
    }

    #[test]
    fn alternating_tool_loop_hint_is_detected_once() {
        let mut request = as_root(root_request());
        for index in 0..6 {
            let cmd = format!("read {}", if index % 2 == 0 { "A" } else { "B" });
            append_call(
                &mut request,
                &format!("call-alt-{index}"),
                "exec_command",
                &json!({"cmd": cmd}).to_string(),
                if index % 2 == 0 { "A" } else { "B" },
            );
        }
        assert!(!loop_evidence(&request).new_alternating_loop);
        assert!(loop_evidence_with(&request, true, true).new_alternating_loop);
        let traces = prepare_with_trace(&mut request, &HeaderMap::new()).unwrap();
        let trace = traces
            .iter()
            .find(|trace| trace["event"] == "codex_tool_loop_recovery")
            .unwrap();
        assert_eq!(trace["recovery_reason"], "alternating_tool_loop");
        assert_eq!(
            message_text(request["input"].as_array().unwrap().last().unwrap()),
            ALTERNATING_TOOL_LOOP_HINT
        );
        let again = prepare_with_trace(&mut request, &HeaderMap::new()).unwrap();
        assert!(
            again
                .iter()
                .all(|trace| trace["event"] != "codex_tool_loop_recovery")
        );
    }

    #[test]
    fn edit_revisits_and_noop_streaks_trigger_repeated_tool_loop_recovery() {
        let mut request = as_root(root_request());
        for (index, (old, new)) in [
            ("A", "B"),
            ("B", "C"),
            ("C", "A"),
            ("A", "D"),
            ("D", "A"),
            ("A", "E"),
            ("E", "A"),
        ]
        .iter()
        .enumerate()
        {
            let (call, output) = script_edit_pair(index, old, new);
            request["input"]
                .as_array_mut()
                .unwrap()
                .extend([call, output]);
        }
        let evidence = loop_evidence(&request);
        assert_eq!(evidence.edit_revisits, 3);
        assert!(evidence.confirmed());
        let traces = prepare_with_trace(&mut request, &HeaderMap::new()).unwrap();
        let trace = traces
            .iter()
            .find(|trace| trace["event"] == "codex_tool_loop_recovery")
            .unwrap();
        assert_eq!(trace["recovery_reason"], "repeated_tool_loop");
        assert_eq!(trace["edit_revisits"], 3);

        let mut noops = as_root(root_request());
        for (index, value) in ["A", "B", "C"].iter().enumerate() {
            let (call, output) = script_edit_pair(index, value, value);
            noops["input"]
                .as_array_mut()
                .unwrap()
                .extend([call, output]);
        }
        assert_eq!(loop_evidence(&noops).edit_revisits, 3);
    }

    #[test]
    fn apply_patch_context_failure_requests_one_batch_rebuild() {
        let mut request = as_root(root_request());
        request["input"].as_array_mut().unwrap().extend([
            json!({
                "type": "custom_tool_call",
                "namespace": "functions",
                "name": "apply_patch",
                "call_id": "patch-1",
                "input": "*** Begin Patch\n*** Update File: draft.txt\n@@\n-old\n+new\n*** End Patch",
                "status": "completed",
            }),
            json!({
                "type": "custom_tool_call_output",
                "call_id": "patch-1",
                "output": "Failed to find expected context in draft.txt; patch failed.",
                "status": "completed",
            }),
        ]);
        let traces = prepare_with_trace(&mut request, &HeaderMap::new()).unwrap();
        let trace = traces
            .iter()
            .find(|trace| trace["event"] == "codex_tool_loop_recovery")
            .unwrap();
        assert_eq!(trace["recovery_reason"], "apply_patch_context_failure");
        assert_eq!(request["tool_choice"], "auto");
        assert_eq!(
            message_text(request["input"].as_array().unwrap().last().unwrap()),
            LOOP_RECOVERY_MESSAGE
        );
        request["input"].as_array_mut().unwrap().extend([
            json!({
                "type": "custom_tool_call",
                "namespace": "functions",
                "name": "apply_patch",
                "call_id": "patch-2",
                "input": "*** Begin Patch\n*** Update File: draft.txt\n@@\n-old\n+new\n*** End Patch",
                "status": "completed",
            }),
            json!({
                "type": "custom_tool_call_output",
                "call_id": "patch-2",
                "output": "Applied patch successfully.",
                "status": "completed",
            }),
        ]);
        let again = prepare_with_trace(&mut request, &HeaderMap::new()).unwrap();
        assert!(
            again
                .iter()
                .all(|trace| trace["event"] != "codex_tool_loop_recovery")
        );
    }

    #[test]
    fn explicit_choices_block_repeated_tool_loop_recovery() {
        let mut base = as_root(root_request());
        for index in 0..3 {
            append_call(
                &mut base,
                &format!("call-choice-{index}"),
                "exec_command",
                "{}",
                "same",
            );
        }
        let mut required = base.clone();
        required["tool_choice"] = json!("required");
        let mut extra = base.clone();
        extra["extra_body"] = json!({"tool_choice": "required"});
        let mut params = base.clone();
        params["litellm_params"] = json!({"tool_choice": "required"});
        for request in [&mut required, &mut extra, &mut params] {
            let traces = prepare_with_trace(request, &HeaderMap::new()).unwrap();
            assert!(
                traces
                    .iter()
                    .all(|trace| trace["event"] != "codex_tool_loop_recovery")
            );
        }
    }

    #[test]
    fn injected_cleanup_choice_allows_lifecycle_loop_recovery() {
        let mut request = as_root(root_request());
        let snap = snapshot(&["/root/audit"], &[]);
        for index in 0..5 {
            append_call(
                &mut request,
                &format!("call-life-{index}"),
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                &snap,
            );
        }
        request["tool_choice"] = json!({"type":"function","name":"list_agents"});
        request["litellm_metadata"] = json!({
            "codex_descendant_cleanup": {
                "state":"snapshot_invalidated",
                "tool_call_required":true,
                "injected_choice":"list_agents"
            }
        });
        let trace =
            repeated_tool_loop_contract(&mut request, &HeaderMap::new(), true, true).unwrap();
        assert_eq!(trace["recovery_reason"], "descendant_lifecycle_tool_loop");
        let mut plain = as_root(root_request());
        for index in 0..5 {
            append_call(
                &mut plain,
                &format!("call-life-{index}"),
                "list_agents",
                r#"{"path_prefix":"/root"}"#,
                &snap,
            );
        }
        plain["tool_choice"] = json!({"type":"function","name":"list_agents"});
        assert!(repeated_tool_loop_contract(&mut plain, &HeaderMap::new(), true, true).is_none());
    }

    #[test]
    fn chat_repeated_tool_loop_checkpoint_is_written_once() {
        let mut messages = vec![
            json!({"role": "system", "content": "You are an editing agent."}),
            json!({"role": "user", "content": "Fix the article."}),
        ];
        for index in 0..3 {
            messages.push(json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": format!("edit-{index}"),
                    "type": "function",
                    "function": {"name": "edit_file", "arguments": "{}"},
                }],
            }));
            messages.push(json!({
                "role": "tool",
                "tool_call_id": format!("edit-{index}"),
                "content": "no edits were applied; target content not found",
            }));
        }
        let mut body = json!({
            "messages": messages,
            "tools": [{"type": "function", "function": {"name": "edit_file"}}],
            "tool_choice": "auto",
        });
        for key in chat_loop_recovery_keys(&body) {
            chat_loop_memory().lock().unwrap().remove(&key);
        }
        let trace = chat_repeated_tool_loop_contract(&mut body, true).unwrap();
        assert_eq!(trace["event"], "chat_tool_loop_recovery");
        assert_eq!(trace["recovery_reason"], "chat_patch_context_failure");
        assert!(
            body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .starts_with(LOOP_RECOVERY_MESSAGE)
        );
        assert_eq!(body["messages"].as_array().unwrap().len(), 8);
        assert_eq!(
            body["litellm_metadata"]["codex_chat_tool_loop_recovery"],
            true
        );
        assert!(chat_repeated_tool_loop_contract(&mut body, true).is_none());
    }

    #[test]
    fn official_deepseek_target_detection_uses_api_base_then_provider() {
        assert!(request_targets_official_deepseek(
            &json!({"api_base": "https://api.deepseek.com/v1"})
        ));
        assert!(request_targets_official_deepseek(
            &json!({"litellm_params": {"api_base": "https://api.deepseek.com/v1"}})
        ));
        assert!(request_targets_official_deepseek(
            &json!({"litellm_params": {"litellm_metadata": {"api_base": "https://api.deepseek.com"}}})
        ));
        assert!(!request_targets_official_deepseek(
            &json!({"api_base": "https://relay.example/v1"})
        ));
        assert!(request_targets_official_deepseek(
            &json!({"model": "deepseek/deepseek-v3"})
        ));
        assert!(request_targets_official_deepseek(
            &json!({"custom_llm_provider": "deepseek"})
        ));
        assert!(!request_targets_official_deepseek(
            &json!({"model": "gpt-4"})
        ));
        for api_base in [
            "https://hanbao.party/v1",
            "https://api.deepseek.com.proxy.invalid/v1",
            "http://127.0.0.1:12390/v1",
        ] {
            assert!(
                !targets_official_deepseek(api_base),
                "{api_base} is a compatible route, not official DeepSeek"
            );
        }
        assert!(targets_official_deepseek("https://api.deepseek.com/v1"));
    }

    #[test]
    fn deepseek_forced_tool_choice_finds_the_choice_across_containers() {
        assert_eq!(
            deepseek_forced_tool_choice(&json!({"tool_choice": "required"})),
            Some(json!("required"))
        );
        assert_eq!(
            deepseek_forced_tool_choice(&json!({
                "tool_choice": "auto",
                "extra_body": {"tool_choice": "required"}
            })),
            Some(json!("required"))
        );
        assert_eq!(
            deepseek_forced_tool_choice(&json!({
                "tool_choice": {"type": "function", "name": "bash"}
            })),
            Some(json!({"type": "function", "name": "bash"}))
        );
        assert_eq!(
            deepseek_forced_tool_choice(&json!({"tool_choice": "auto"})),
            None
        );
        assert_eq!(
            deepseek_forced_tool_choice(&json!({"tool_choice": "none"})),
            None
        );
        assert_eq!(
            deepseek_forced_tool_choice(&json!({"tool_choice": {"type": "auto"}})),
            None
        );
    }

    #[test]
    fn deepseek_thinking_rejects_forced_choice_defaults_on_and_honors_disabled() {
        let official = json!({"api_base": "https://api.deepseek.com/v1"});
        assert!(deepseek_thinking_rejects_forced_choice(
            &official,
            "openai/chat"
        ));
        assert!(!deepseek_thinking_rejects_forced_choice(
            &json!({"api_base": "https://relay.example/v1"}),
            "openai/chat"
        ));
        assert!(!deepseek_thinking_rejects_forced_choice(
            &json!({"api_base": "https://api.deepseek.com/v1", "thinking": {"type": "disabled"}}),
            "openai/chat"
        ));
        assert!(deepseek_thinking_rejects_forced_choice(
            &json!({"api_base": "https://api.deepseek.com/v1", "extra_body": {"thinking": {"type": "enabled"}}}),
            "openai/chat"
        ));
        assert!(!deepseek_thinking_rejects_forced_choice(
            &json!({"api_base": "https://api.deepseek.com/v1", "reasoning": {"effort": "none"}}),
            "openai/responses"
        ));
        // A Responses effort of none does not disable a Chat call.
        assert!(deepseek_thinking_rejects_forced_choice(
            &json!({"api_base": "https://api.deepseek.com/v1", "reasoning": {"effort": "none"}}),
            "openai/chat"
        ));
    }

    #[test]
    fn deepseek_automatic_tool_choice_keeps_thinking_and_scrubs_nested_choices() {
        let request = json!({
            "api_base": "https://api.deepseek.com/v1",
            "call_type": "acompletion",
            "tool_choice": "required",
            "thinking": {"type": "enabled"},
            "extra_body": {"temperature": 0.5},
            "reasoning": {"effort": "high"}
        });
        let adapted = with_deepseek_automatic_tool_choice(&request, "openai/chat");
        assert_eq!(adapted["tool_choice"], "auto");
        assert_eq!(adapted["thinking"], json!({"type": "enabled"}));
        assert_eq!(
            adapted["extra_body"],
            json!({"thinking": {"type": "enabled"}, "temperature": 0.5})
        );
        assert_eq!(adapted["reasoning"], request["reasoning"]);
        assert_eq!(request["extra_body"], json!({"temperature": 0.5}));

        let nested = json!({
            "api_base": "https://api.deepseek.com/v1",
            "tool_choice": "required",
            "extra_body": {
                "tool_choice": "required",
                "function_call": {"name": "bash"},
                "temperature": 0.5
            }
        });
        let adapted = with_deepseek_automatic_tool_choice(&nested, "openai/chat");
        assert_eq!(adapted["tool_choice"], "auto");
        assert_eq!(adapted["extra_body"], json!({"temperature": 0.5}));
    }

    #[test]
    fn deepseek_messages_surface_uses_the_typed_auto_shape() {
        let request = json!({
            "api_base": "https://api.deepseek.com/anthropic",
            "call_type": "anthropic_messages",
            "messages": [{"role": "user", "content": "check"}],
            "tool_choice": {"type": "tool", "name": "inspect"},
            "thinking": {"type": "enabled", "budget_tokens": 1024}
        });
        let adapted = with_deepseek_automatic_tool_choice(&request, "anthropic");
        assert_eq!(adapted["tool_choice"], json!({"type": "auto"}));
        assert_eq!(adapted["thinking"], request["thinking"]);
    }

    #[test]
    fn deepseek_tool_choice_retry_repairs_a_specific_refusal() {
        let request = json!({
            "model": "fixture",
            "messages": [{"role": "user", "content": "check"}],
            "tool_choice": "required",
            "thinking": {"type": "enabled"}
        });
        let text = "litellm.BadRequestError: OpenAIException - thinking mode does not support this tool_choice";
        let retry = deepseek_tool_choice_retry_kwargs(
            400,
            text,
            &request,
            "openai/chat",
            Some("api.deepseek.com"),
            Some("/v1/chat/completions"),
        )
        .unwrap();
        assert_eq!(retry["tool_choice"], "auto");
        assert_eq!(retry["thinking"], json!({"type": "enabled"}));

        assert!(
            deepseek_tool_choice_retry_kwargs(
                400,
                text,
                &request,
                "openai/chat",
                Some("relay.example"),
                Some("/v1/chat/completions")
            )
            .is_none()
        );
        assert!(
            deepseek_tool_choice_retry_kwargs(
                400,
                "tool_choice references a tool that does not exist",
                &request,
                "openai/chat",
                Some("api.deepseek.com"),
                Some("/v1/chat/completions")
            )
            .is_none()
        );
        assert!(
            deepseek_tool_choice_retry_kwargs(
                500,
                text,
                &request,
                "openai/chat",
                Some("api.deepseek.com"),
                Some("/v1/chat/completions")
            )
            .is_none()
        );
    }

    #[test]
    fn deepseek_tool_choice_retry_uses_the_endpoint_surface() {
        let request = json!({
            "api_base": "https://api.deepseek.com/anthropic",
            "tool_choice": {"type": "tool", "name": "inspect"},
            "messages": [{"role": "user", "content": "check"}]
        });
        let retry = deepseek_tool_choice_retry_kwargs(
            400,
            "thinking mode does not support this tool_choice",
            &request,
            "openai/chat",
            Some("api.deepseek.com"),
            Some("/anthropic/v1/messages"),
        )
        .unwrap();
        assert_eq!(retry["tool_choice"], json!({"type": "auto"}));
        assert_eq!(retry["_young_router_upstream_url_surface"], "anthropic");
    }

    #[test]
    fn deepseek_pre_send_adaptation_only_touches_official_targets() {
        let request = json!({
            "model": "deepseek-v4.1-flash",
            "input": [{"role": "user", "content": "hello"}],
            "tool_choice": "required",
            "reasoning": {"effort": "high"}
        });
        let (adapted, forced) = deepseek_pre_send_adaptation(&request, "openai/chat", true);
        assert!(forced);
        assert_eq!(adapted["tool_choice"], "auto");

        let (same, forced) = deepseek_pre_send_adaptation(&request, "openai/chat", false);
        assert!(!forced);
        assert_eq!(same, request);

        let explicit_disable = json!({
            "model": "deepseek-v4.1-flash",
            "input": [],
            "tool_choice": "required",
            "thinking": {"type": "disabled"}
        });
        let (same, forced) = deepseek_pre_send_adaptation(&explicit_disable, "openai/chat", true);
        assert!(!forced);
        assert_eq!(same["tool_choice"], "required");
    }

    #[test]
    fn restore_unsupported_injected_tool_choice_restores_the_original() {
        let request = json!({
            "api_base": "https://api.deepseek.com/v1",
            "tool_choice": "required",
            "litellm_metadata": {
                "codex_contract_injected_tool_choice": {
                    "present": true,
                    "original": "auto",
                    "injected": "required"
                }
            }
        });
        let restored = restore_unsupported_injected_tool_choice(&request, "openai/chat").unwrap();
        assert_eq!(restored["tool_choice"], "auto");
        assert!(
            restored["litellm_metadata"]
                .get("codex_contract_injected_tool_choice")
                .is_none()
        );

        let absent = json!({
            "api_base": "https://api.deepseek.com/v1",
            "tool_choice": "required",
            "litellm_metadata": {
                "codex_contract_injected_tool_choice": {
                    "present": false,
                    "original": null,
                    "injected": "required"
                }
            }
        });
        let restored = restore_unsupported_injected_tool_choice(&absent, "openai/chat").unwrap();
        assert!(restored.get("tool_choice").is_none());

        // Not an official DeepSeek target: the injected choice is left alone.
        let mut other = request.clone();
        other["api_base"] = json!("https://relay.example/v1");
        assert!(restore_unsupported_injected_tool_choice(&other, "openai/chat").is_none());
    }

    fn descendant_final(name: &str) -> Value {
        json!({
            "type":"agent_message",
            "id":format!("amsg_{name}_final"),
            "author":format!("/root/{name}"),
            "recipient":"/root",
            "content":[{
                "type":"input_text",
                "text":format!("Message Type: FINAL_ANSWER\nTask name: /root\nSender: /root/{name}\nPayload:\nAudit complete.")
            }]
        })
    }

    fn root_request_with_descendant_final() -> Value {
        let mut request = as_root(root_request());
        append_call(
            &mut request,
            "call-list-active",
            "list_agents",
            "{}",
            &snapshot(&["/root/audit"], &[]),
        );
        request["input"]
            .as_array_mut()
            .unwrap()
            .push(descendant_final("audit"));
        request
    }

    #[test]
    fn parallel_spawns_settle_without_an_initial_snapshot() {
        let mut request = as_root(root_request());
        for name in ["audit", "review"] {
            append_call(
                &mut request,
                name,
                "spawn_agent",
                "{}",
                &json!({"task_name":format!("/root/{name}")}).to_string(),
            );
        }
        let items = request["input"].as_array_mut().unwrap();
        let len = items.len();
        items.swap(len - 3, len - 2);
        items.push(descendant_final("review"));
        assert_eq!(descendant_state(&request), Some("snapshot_invalidated"));
        request["input"]
            .as_array_mut()
            .unwrap()
            .push(descendant_final("audit"));
        let bridged =
            crate::gateway::reasoning_replay::with_agent_message_items_as_user_messages(&request)
                .unwrap()
                .body;
        for mut body in [request, bridged] {
            assert_eq!(descendant_state(&body), None);
            prepare(&mut body, &HeaderMap::new()).unwrap();
            assert_eq!(body["tool_choice"], "auto");
            assert_eq!(required_tool_call_choice(&body), None);
        }
    }

    #[test]
    fn descendant_final_settles_a_later_lifecycle_call() {
        for (name, arguments, output) in [
            (
                "spawn_agent",
                r#"{"task_name":"audit","message":"verify"}"#,
                r#"{"task_name":"/root/audit"}"#,
            ),
            (
                "followup_task",
                r#"{"target":"/root/audit","message":"verify"}"#,
                "",
            ),
        ] {
            for final_before_result in [false, true] {
                for wire in ["native", "portable"] {
                    let mut request = root_request_with_descendant_final();
                    let completion = request["input"].as_array_mut().unwrap().pop().unwrap();
                    append_call(&mut request, "call-verify", name, arguments, output);
                    assert_eq!(
                        descendant_state(&request),
                        Some("snapshot_invalidated"),
                        "{name} {final_before_result} {wire}"
                    );
                    if final_before_result {
                        let len = request["input"].as_array().unwrap().len();
                        request["input"]
                            .as_array_mut()
                            .unwrap()
                            .insert(len - 1, completion);
                    } else {
                        request["input"].as_array_mut().unwrap().push(completion);
                    }
                    let bridged = (wire == "portable").then(|| {
                        crate::gateway::reasoning_replay::with_agent_message_items_as_user_messages(
                            &request,
                        )
                        .unwrap()
                        .body
                    });
                    let request = bridged.as_ref().unwrap_or(&request);
                    assert_eq!(
                        descendant_state(request),
                        None,
                        "{name} {final_before_result} {wire}"
                    );
                    let mut check = request.clone();
                    assert_eq!(with_descendant_cleanup_barrier(&mut check, true), None);
                    assert_eq!(required_tool_call_choice(request), None);
                    assert_eq!(request["tool_choice"], "auto");
                }
            }
        }
    }

    #[test]
    fn async_question_answer_preserves_descendant_observations() {
        let answer = json!({
            "type": "message",
            "role": "user",
            "content": [{"type":"input_text","text":
                "<send_user_message_question_reply>\n\
                 [{\"questionItemId\":\"question-1\",\"question\":\"Continue?\",\"answer\":\"Yes\"}]\n\
                 </send_user_message_question_reply>\n"
            }]
        });
        for wire in ["native", "portable"] {
            for completed in [false, true] {
                for answer_before_final in [false, true] {
                    let mut request = root_request_with_descendant_final();
                    let completion = request["input"].as_array_mut().unwrap().pop().unwrap();
                    if answer_before_final {
                        request["input"]
                            .as_array_mut()
                            .unwrap()
                            .push(answer.clone());
                    }
                    if completed {
                        request["input"].as_array_mut().unwrap().push(completion);
                    }
                    if !answer_before_final {
                        request["input"]
                            .as_array_mut()
                            .unwrap()
                            .push(answer.clone());
                    }
                    let bridged = if wire == "portable" {
                        crate::gateway::reasoning_replay::with_agent_message_items_as_user_messages(
                            &request,
                        )
                        .map(|bridged| bridged.body)
                    } else {
                        None
                    };
                    let mut request = bridged.as_ref().unwrap_or(&request).clone();
                    assert_eq!(
                        descendant_state(&request),
                        (!completed).then_some("active_descendants"),
                        "{wire} {completed} {answer_before_final}"
                    );
                    let mut check = request.clone();
                    let chosen = with_descendant_cleanup_barrier(&mut check, true);
                    if completed {
                        assert_eq!(chosen, None, "{wire} {answer_before_final}");
                    } else {
                        assert_eq!(
                            check["tool_choice"], "required",
                            "{wire} {answer_before_final}"
                        );
                        assert_eq!(chosen.as_deref(), Some("required"));
                    }
                    request["input"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"role":"user","content":"Start a new task."}));
                    assert_eq!(descendant_state(&request), Some("snapshot_missing"));
                }
            }
        }
    }

    #[test]
    fn descendant_final_keeps_other_lifecycle_calls_unresolved() {
        for (target, output) in [
            ("/root/other", r#"{"task_name":"/root/other"}"#),
            ("/root/audit/child", r#"{"task_name":"/root/audit/child"}"#),
            ("unknown", r#"{"error":"spawn failed"}"#),
        ] {
            let mut request = root_request_with_descendant_final();
            let completion = request["input"].as_array_mut().unwrap().pop().unwrap();
            append_call(
                &mut request,
                "call-other",
                "spawn_agent",
                &json!({"task_name": target, "message": "verify"}).to_string(),
                output,
            );
            request["input"].as_array_mut().unwrap().push(completion);
            assert_eq!(
                descendant_state(&request),
                Some("snapshot_invalidated"),
                "{target}"
            );
        }

        let mut request = root_request_with_descendant_final();
        let completion = request["input"].as_array_mut().unwrap().pop().unwrap();
        let snapshot_index = request["input"].as_array().unwrap().len() - 1;
        request["input"][snapshot_index]["output"] = json!({
            "agents":[
                {"agent_name":"/root/audit","agent_status":"running"},
                {"agent_name":"/root/other","agent_status":"running"}
            ]
        })
        .to_string()
        .into();
        append_call(
            &mut request,
            "call-audit",
            "spawn_agent",
            r#"{"task_name":"audit","message":"verify"}"#,
            r#"{"task_name":"/root/audit"}"#,
        );
        request["input"].as_array_mut().unwrap().push(completion);
        assert_eq!(descendant_state(&request), Some("active_descendants"));
    }
}
