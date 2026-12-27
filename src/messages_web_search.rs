//! Serve Claude Code's web search side request on the Messages wire.
//!
//! Port of `young_router/proxy/messages_web_search.py`.  Claude Code's
//! `WebSearch` tool spawns a second Messages request whose whole body is one
//! stated query plus Anthropic's dated `web_search_YYYYMMDD` declaration.  A
//! Claude deployment answers that declaration itself; every other route can
//! not, so the proxy runs the search through the same backends Codex's search
//! endpoint uses, rewrites the request with the returned pages as evidence,
//! and publishes the `server_tool_use` / `web_search_tool_result` pair on the
//! answer the client reads back.

use crate::config::Config;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::LazyLock;

/// The query bound the search backend enforces (`/v1/tools/search` refuses a
/// longer query with HTTP 400).
pub(crate) const MAX_QUERY_CHARS: usize = 128;

/// Internal marker key carrying the blocks a later pass publishes.  It is
/// removed before anything is sent upstream.
pub(crate) const MARKER_KEY: &str = "_young_router_messages_web_search";

/// How many result pages a Messages search reads before the model answers.
pub(crate) const MESSAGES_PAGE_READS: usize = 2;

/// How much of one page is handed to the model.
pub(crate) const MESSAGES_PAGE_TEXT_CHARS: usize = 1500;

/// `local_page` answers with this text when a page draws its body in scripts.
pub(crate) const SCRIPT_RENDERED_PAGE_MARKER: &str = "用脚本渲染正文";

/// The sentence Claude Code builds around the query it is searching for.
///
/// `web_search_YYYYMMDD` declarations on the OpenAI-hosted wire share the
/// prefix but are a different declaration; only the exact dated shape is read.
static SIDE_QUERY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)web search for the query:\s*(.+)").expect("valid side-query regex")
});

fn is_native_declaration(tool: &Value) -> bool {
    let Some(scheme) = tool
        .as_object()
        .and_then(|object| object.get("type"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let Some(rest) = scheme.strip_prefix("web_search_") else {
        return false;
    };
    rest.len() == 8 && rest.bytes().all(|byte| byte.is_ascii_digit())
}

/// The Anthropic-native web-search declarations a Messages body carries.
pub(crate) fn native_declarations(tools: Option<&Value>) -> Vec<Value> {
    let Some(tools) = tools.and_then(Value::as_array) else {
        return Vec::new();
    };
    tools
        .iter()
        .filter(|tool| is_native_declaration(tool))
        .cloned()
        .collect()
}

fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => {
            let mut pieces: Vec<String> = Vec::new();
            for block in blocks {
                match block {
                    Value::String(text) => pieces.push(text.clone()),
                    Value::Object(map)
                        if map.get("type").and_then(Value::as_str) == Some("text") =>
                    {
                        if let Some(text) = map.get("text").and_then(Value::as_str) {
                            pieces.push(text.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            pieces.join("\n")
        }
        _ => String::new(),
    }
}

/// Every text piece of one message body, used as the search `input`.
pub(crate) fn latest_user_text(messages: Option<&Value>) -> String {
    let Some(messages) = messages.and_then(Value::as_array) else {
        return String::new();
    };
    for message in messages.iter().rev() {
        if message.get("role").and_then(Value::as_str) == Some("user") {
            return content_text(message.get("content"));
        }
    }
    String::new()
}

/// The query the client stated, taken only when it stated one.
pub(crate) fn query_from_messages(messages: Option<&Value>) -> Option<String> {
    let text = latest_user_text(messages);
    if text.is_empty() {
        return None;
    }
    let capture = SIDE_QUERY_RE.captures(&text)?;
    let raw = capture.get(1)?.as_str();
    let query = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if query.is_empty() {
        return None;
    }
    Some(query.chars().take(MAX_QUERY_CHARS).collect())
}

fn text_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => {
            if *flag {
                "True".into()
            } else {
                "False".into()
            }
        }
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

fn url_host(url: Option<&Value>) -> String {
    let Some(raw) = url
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return String::new();
    };
    reqwest::Url::parse(raw)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|host| host.to_lowercase()))
        .unwrap_or_default()
}

fn matches_domain(host: &str, domains: &[String]) -> bool {
    if host.is_empty() {
        return false;
    }
    for domain in domains {
        let wanted = domain.trim().trim_start_matches('.').to_lowercase();
        if wanted.is_empty() {
            continue;
        }
        if host == wanted || host.ends_with(&format!(".{wanted}")) {
            return true;
        }
    }
    false
}

fn declared_domains(declaration: &Value, key: &str) -> Vec<String> {
    let Some(values) = declaration.get(key).and_then(Value::as_array) else {
        return Vec::new();
    };
    values
        .iter()
        .filter_map(Value::as_str)
        .filter(|domain| !domain.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

/// The rows this declaration's domain filter allows.
pub(crate) fn filtered_rows(rows: &[Value], declaration: &Value) -> Vec<Value> {
    let allowed = declared_domains(declaration, "allowed_domains");
    let blocked = declared_domains(declaration, "blocked_domains");
    let mut kept = Vec::new();
    for row in rows {
        if !row.is_object() {
            continue;
        }
        let host = url_host(row.get("url"));
        if !blocked.is_empty() && matches_domain(&host, &blocked) {
            continue;
        }
        if !allowed.is_empty() && !matches_domain(&host, &allowed) {
            continue;
        }
        kept.push(row.clone());
    }
    kept
}

fn row_title(row: &Value) -> String {
    let title = text_value(row.get("title")).trim().to_owned();
    if !title.is_empty() {
        title
    } else {
        text_value(row.get("url")).trim().to_owned()
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn py_or_empty(value: Option<&Value>) -> String {
    if truthy(value) {
        text_value(value)
    } else {
        String::new()
    }
}

/// What the model is told before it answers the search side request.
pub(crate) fn evidence_text(query: &str, rows: &[Value], declaration: &Value) -> String {
    let mut lines = vec![format!(
        "The web search for \"{query}\" already ran before this turn."
    )];
    if rows.is_empty() {
        let allowed = declared_domains(declaration, "allowed_domains");
        let blocked = declared_domains(declaration, "blocked_domains");
        let restriction = if !allowed.is_empty() {
            format!(" (only these domains were allowed: {})", allowed.join(", "))
        } else if !blocked.is_empty() {
            format!(" (these domains were excluded: {})", blocked.join(", "))
        } else {
            String::new()
        };
        lines.push(format!("It returned no usable page{restriction}."));
        lines.push(
            "Answer the request above without inventing links, and say plainly that the search found nothing usable."
                .into(),
        );
        return lines.join("\n");
    }
    lines.push("These are the pages it returned:".into());
    lines.push(String::new());
    for (index, row) in rows.iter().enumerate() {
        lines.push(format!("{}. {}", index + 1, row_title(row)));
        lines.push(format!("   {}", text_value(row.get("url"))));
        let snippet = text_value(row.get("snippet"))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !snippet.is_empty() {
            lines.push(format!("   {snippet}"));
        }
        if let Some(content) = row.get("content").and_then(Value::as_str) {
            let content = content.trim();
            if !content.is_empty() {
                lines.push("   Page text (excerpt):".into());
                for line in content.lines() {
                    lines.push(format!("   {line}"));
                }
            }
        }
    }
    lines.push(String::new());
    lines.push(
        "Answer the request above from these pages. Cite a page as a markdown link next to the claim it supports, and end the answer with a \"Sources:\" section listing the pages you used. Do not search again."
            .into(),
    );
    lines.join("\n")
}

/// The pair a client reads its sources from.
pub(crate) fn result_blocks(query: &str, rows: &[Value]) -> Vec<Value> {
    let id = format!("srvtoolu_{}", uuid::Uuid::new_v4().simple());
    let results: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "type": "web_search_result",
                "title": row_title(row),
                "url": py_or_empty(row.get("url")),
                "encrypted_content": "",
                "page_age": Value::Null,
            })
        })
        .collect();
    vec![
        json!({
            "type": "server_tool_use",
            "id": id,
            "name": "web_search",
            "input": {"query": query},
        }),
        json!({
            "type": "web_search_tool_result",
            "tool_use_id": id,
            "content": results,
        }),
    ]
}

fn with_appended_text(content: Option<&Value>, text: &str) -> Vec<Value> {
    let mut blocks: Vec<Value> = Vec::new();
    match content {
        Some(Value::String(existing)) => {
            if !existing.trim().is_empty() {
                blocks.push(json!({"type": "text", "text": existing}));
            }
        }
        Some(Value::Array(items)) => {
            for block in items {
                match block {
                    Value::String(existing) => {
                        blocks.push(json!({"type": "text", "text": existing}));
                    }
                    Value::Object(_) => blocks.push(block.clone()),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    for index in (0..blocks.len()).rev() {
        if blocks[index].get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let existing = blocks[index]
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let next = match existing {
            Some(existing) if !existing.trim().is_empty() => format!("{existing}\n\n{text}"),
            _ => text.to_owned(),
        };
        blocks[index]["text"] = Value::String(next);
        return blocks;
    }
    blocks.push(json!({"type": "text", "text": text}));
    blocks
}

fn strip_declarations(request: &Value, declarations: &[Value]) -> (Option<Vec<Value>>, bool) {
    let Some(tools) = request.get("tools").and_then(Value::as_array) else {
        return (None, false);
    };
    let removed: HashSet<String> = declarations
        .iter()
        .map(|declaration| text_value(declaration.get("type")))
        .collect();
    let kept: Vec<Value> = tools
        .iter()
        .filter(|tool| {
            let Some(object) = tool.as_object() else {
                return true;
            };
            let Some(scheme) = object.get("type").and_then(Value::as_str) else {
                return true;
            };
            !removed.contains(scheme)
        })
        .cloned()
        .collect();
    let changed = kept.len() != tools.len();
    (Some(kept), changed)
}

/// The same turn with the search already done.
pub(crate) fn rewritten_request(
    request: &Value,
    query: &str,
    rows: &[Value],
    declarations: &[Value],
) -> Value {
    let declaration = declarations.first().cloned().unwrap_or_else(|| json!({}));
    let messages = request.get("messages").and_then(Value::as_array);
    let mut updated_messages: Vec<Value> = Vec::new();
    let mut appended = false;
    if let Some(messages) = messages {
        updated_messages = messages.clone();
        for message in updated_messages.iter_mut().rev() {
            if message.get("role").and_then(Value::as_str) != Some("user") {
                continue;
            }
            let content = message.get("content").cloned();
            let next =
                with_appended_text(content.as_ref(), &evidence_text(query, rows, &declaration));
            if let Some(object) = message.as_object_mut() {
                object.insert("content".into(), Value::Array(next));
            }
            appended = true;
            break;
        }
    }
    let mut rewritten = request.clone();
    let Some(object) = rewritten.as_object_mut() else {
        return rewritten;
    };
    if appended {
        object.insert("messages".into(), Value::Array(updated_messages));
    }
    let (kept_tools, tools_changed) = strip_declarations(request, declarations);
    if tools_changed {
        match kept_tools {
            Some(tools) if !tools.is_empty() => {
                object.insert("tools".into(), Value::Array(tools));
            }
            _ => {
                object.remove("tools");
            }
        }
    }
    if let Some(choice) = object.get("tool_choice").and_then(Value::as_object) {
        let chosen = py_or_empty(choice.get("name"));
        let removes = declarations
            .iter()
            .any(|declaration| py_or_empty(declaration.get("name")) == chosen);
        if removes {
            object.remove("tool_choice");
        }
    }
    let blocks = result_blocks(query, rows);
    object.insert(MARKER_KEY.into(), json!({"query": query, "blocks": blocks}));
    rewritten
}

/// The blocks a request's marker carries, when it carries any.
pub(crate) fn marked_blocks(request: &Value) -> Vec<Value> {
    let Some(marker) = request.get(MARKER_KEY).and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(blocks) = marker.get("blocks").and_then(Value::as_array) else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|block| block.is_object())
        .cloned()
        .collect()
}

/// Put the search blocks in front of a whole-body Messages answer.
pub(crate) fn with_result_blocks(message: &mut Value, blocks: &[Value]) -> bool {
    if blocks.is_empty() {
        return false;
    }
    let Some(object) = message.as_object_mut() else {
        return false;
    };
    let existing = match object.get("content") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let mut content = blocks.to_vec();
    content.extend(existing);
    object.insert("content".into(), Value::Array(content));
    if let Some(usage) = object.get_mut("usage").and_then(Value::as_object_mut)
        && !usage.contains_key("server_tool_use")
    {
        let count = blocks
            .iter()
            .filter(|block| {
                block.get("type").and_then(Value::as_str) == Some("web_search_tool_result")
            })
            .count();
        usage.insert(
            "server_tool_use".into(),
            json!({"web_search_requests": count}),
        );
    }
    true
}

fn served_by_a_claude_route(cfg: &Config, model: &str) -> bool {
    let route = cfg.routes.iter().find(|route| route.name == model);
    route.is_some_and(|route| {
        route
            .probe_model()
            .to_ascii_lowercase()
            .starts_with("claude")
    })
}

/// Answer a Messages request's search declaration before it is sent.
///
/// Returns the rewritten body (carrying [`MARKER_KEY`]), or `None` when this
/// request is not one this pass can serve -- no declaration, no stated query, a
/// Claude route that runs the search itself, or a search backend that returned
/// nothing.
pub(crate) async fn prepare(app: &crate::Shared, cfg: &Config, request: &Value) -> Option<Value> {
    if !request.is_object() {
        return None;
    }
    let declarations = native_declarations(request.get("tools"));
    if declarations.is_empty() {
        return None;
    }
    let query = query_from_messages(request.get("messages"))?;
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())?;
    let group = cfg.resolve(model).unwrap_or(model).to_owned();
    if served_by_a_claude_route(cfg, &group) {
        return None;
    }
    let question = latest_user_text(request.get("messages"));
    let rows = match crate::search::search_pages(
        &app.search_client,
        cfg,
        &app.provider_auth,
        app.settings.search_unsupported_ttl(),
        &group,
        &query,
        Some(question.as_str()),
    )
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            // A search that could not run is not a failed turn: the request goes
            // on with the declaration the client sent, and the route answers it
            // or refuses it exactly as it did before this pass existed.
            app.activity
                .record("route-trace", search_failed_trace(&group, error.name()));
            return None;
        }
    };
    if rows.is_empty() {
        return None;
    }
    let allowed = filtered_rows(&rows, &declarations[0]);
    let read_pages = crate::search::read_result_pages(
        &app.search_client,
        cfg,
        &app.provider_auth,
        &group,
        &allowed,
    )
    .await;
    let (allowed, requested, read) = match read_pages {
        Ok(pages) => pages,
        Err(error) => {
            app.activity
                .record("route-trace", page_read_failed_trace(&group, error.name()));
            (allowed, 0, 0)
        }
    };
    if requested > 0 {
        app.activity.record(
            "route-trace",
            json!({
                "event": "messages_web_search_pages",
                "model": group,
                "requested": requested,
                "read": read,
            }),
        );
    }
    app.activity
        .record("route-trace", served_trace(&group, &query, allowed.len()));
    Some(rewritten_request(request, &query, &allowed, &declarations))
}

fn search_failed_trace(model: &str, error: &str) -> Value {
    json!({
        "event": "messages_web_search_failed",
        "model": model,
        "error": error,
    })
}

fn page_read_failed_trace(model: &str, error: &str) -> Value {
    json!({
        "event": "messages_web_search_page_read_failed",
        "model": model,
        "error": error,
    })
}

fn served_trace(model: &str, query: &str, rows: usize) -> Value {
    json!({
        "event": "messages_web_search_served",
        "model": model,
        "query_chars": query.chars().count(),
        "rows": rows,
    })
}

// -- streaming lead-block publication -------------------------------------

pub(crate) fn event_json(block: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(block).ok()?;
    let mut payloads: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(rest) = line.strip_prefix("data:") {
            payloads.push(
                rest.strip_prefix(' ')
                    .or_else(|| rest.strip_prefix('\t'))
                    .unwrap_or(rest),
            );
        }
    }
    if payloads.len() != 1 {
        return None;
    }
    let parsed: Value = serde_json::from_str(payloads[0].trim()).ok()?;
    parsed.is_object().then_some(parsed)
}

pub(crate) fn sse_block(payload: &Value) -> Vec<u8> {
    let kind = payload
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty())
        .unwrap_or("message");
    let data = serde_json::to_string(payload).unwrap_or_else(|_| "{}".into());
    format!("event: {kind}\ndata: {data}\n\n").into_bytes()
}

pub(crate) fn lead_block_events(index: usize, block: &Value) -> Vec<Vec<u8>> {
    let block_type = block
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if block_type == "server_tool_use" {
        let id = block.get("id").cloned().unwrap_or(Value::Null);
        let name = block.get("name").cloned().unwrap_or(Value::Null);
        let input = match block.get("input") {
            Some(value) if truthy(Some(value)) => value.clone(),
            _ => json!({}),
        };
        let partial = serde_json::to_string(&input).unwrap_or_else(|_| "{}".into());
        vec![
            sse_block(&json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {
                    "type": block_type,
                    "id": id,
                    "name": name,
                    "input": {},
                },
            })),
            sse_block(&json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {
                    "type": "input_json_delta",
                    "partial_json": partial,
                },
            })),
            sse_block(&json!({"type": "content_block_stop", "index": index})),
        ]
    } else {
        vec![
            sse_block(&json!({
                "type": "content_block_start",
                "index": index,
                "content_block": block,
            })),
            sse_block(&json!({"type": "content_block_stop", "index": index})),
        ]
    }
}

pub(crate) fn next_separator(bytes: &[u8]) -> Option<(usize, usize)> {
    for index in 0..bytes.len() {
        let rest = &bytes[index..];
        if rest.starts_with(b"\r\n\r\n") {
            return Some((index, 4));
        }
        if rest.starts_with(b"\n\n") {
            return Some((index, 2));
        }
        if rest.starts_with(b"\r\r") {
            return Some((index, 2));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<Value> {
        vec![
            json!({
                "type": "text_result",
                "domain": "ruby-lang.org",
                "ref_id": "turn1search0",
                "title": "Ruby 3.4 Released",
                "url": "https://www.ruby-lang.org/en/news/2024/12/25/ruby-3-4-0-released/",
                "snippet": "Ruby 3.4.0 has been released.",
            }),
            json!({
                "type": "text_result",
                "domain": "github.com",
                "ref_id": "turn1search1",
                "title": "ruby/ruby",
                "url": "https://github.com/ruby/ruby",
                "snippet": "Ruby's source.",
            }),
        ]
    }

    fn declaration() -> Value {
        json!({
            "type": "web_search_20250305",
            "name": "web_search",
            "max_uses": 8,
        })
    }

    fn side_query_request() -> Value {
        json!({
            "model": "deepseek-v4-pro",
            "max_tokens": 32000,
            "stream": true,
            "system": "You are an assistant for performing a web search tool use",
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "Perform a web search for the query: ruby 3.4 release"}],
            }],
            "tools": [declaration()],
        })
    }

    #[test]
    fn only_anthropic_dated_declarations_are_taken() {
        let tools = json!([
            declaration(),
            {"type": "web_search_20260209", "name": "web_search"},
            {"type": "web_search_preview"},
            {"type": "openrouter:web_search"},
            {"type": "custom", "name": "web_search", "input_schema": {"type": "object"}},
        ]);
        let native = native_declarations(Some(&tools));
        assert_eq!(
            native
                .iter()
                .map(|tool| tool["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["web_search_20250305", "web_search_20260209"]
        );
    }

    #[test]
    fn a_function_named_web_search_is_not_a_declaration() {
        let tools = json!([{"name": "WebSearch", "input_schema": {"type": "object"}}]);
        assert!(native_declarations(Some(&tools)).is_empty());
    }

    #[test]
    fn query_comes_from_the_clients_own_sentence() {
        assert_eq!(
            query_from_messages(side_query_request().get("messages")).as_deref(),
            Some("ruby 3.4 release")
        );
        let plain =
            json!([{"role": "user", "content": "Perform a web search for the query: 苏州 天气"}]);
        assert_eq!(
            query_from_messages(Some(&plain)).as_deref(),
            Some("苏州 天气")
        );
        let main_loop = json!([{"role": "user", "content": "What changed in Ruby 3.4?"}]);
        assert_eq!(query_from_messages(Some(&main_loop)), None);
    }

    #[test]
    fn query_stops_at_the_backends_own_bound() {
        let text = format!("Perform a web search for the query: {}", "长".repeat(400));
        let messages = json!([{"role": "user", "content": text}]);
        let query = query_from_messages(Some(&messages)).unwrap();
        assert_eq!(query.chars().count(), MAX_QUERY_CHARS);
    }

    #[test]
    fn domain_filters_match_subdomains_and_reject_lookalikes() {
        let rows = rows();
        let allowed = json!({"allowed_domains": ["ruby-lang.org"]});
        assert_eq!(
            filtered_rows(&rows, &allowed)
                .iter()
                .map(row_title)
                .collect::<Vec<_>>(),
            ["Ruby 3.4 Released"]
        );
        let blocked = json!({"blocked_domains": ["github.com"]});
        assert_eq!(
            filtered_rows(&rows, &blocked)
                .iter()
                .map(row_title)
                .collect::<Vec<_>>(),
            ["Ruby 3.4 Released"]
        );
        let fake = vec![json!({"title": "fake", "url": "https://ruby-lang.org.example.test/a"})];
        let allowed = json!({"allowed_domains": ["ruby-lang.org"]});
        assert!(filtered_rows(&fake, &allowed).is_empty());
    }

    #[test]
    fn result_blocks_name_one_search() {
        let rows = rows();
        let blocks = result_blocks("ruby 3.4", &rows);
        let (call, result) = (&blocks[0], &blocks[1]);
        assert_eq!(call["type"], "server_tool_use");
        assert_eq!(call["input"], json!({"query": "ruby 3.4"}));
        assert!(call["id"].as_str().unwrap().starts_with("srvtoolu_"));
        assert_eq!(call["id"], result["tool_use_id"]);
        assert_eq!(
            result["content"],
            json!([
                {
                    "type": "web_search_result",
                    "title": "Ruby 3.4 Released",
                    "url": "https://www.ruby-lang.org/en/news/2024/12/25/ruby-3-4-0-released/",
                    "encrypted_content": "",
                    "page_age": null,
                },
                {
                    "type": "web_search_result",
                    "title": "ruby/ruby",
                    "url": "https://github.com/ruby/ruby",
                    "encrypted_content": "",
                    "page_age": null,
                },
            ])
        );
    }

    #[test]
    fn rewritten_request_states_pages_and_removes_declaration() {
        let request = side_query_request();
        let rows = rows();
        let declarations = vec![declaration()];
        let rewritten = rewritten_request(&request, "ruby 3.4 release", &rows, &declarations);
        assert!(rewritten.get("tools").is_none());
        let content = rewritten["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        let text = content[0]["text"].as_str().unwrap();
        assert!(text.starts_with("Perform a web search for the query: ruby 3.4 release"));
        assert!(text.contains("Ruby 3.4 Released"));
        assert!(text.contains("https://github.com/ruby/ruby"));
        assert!(text.contains("Sources:"));
        // The client's own body is not mutated.
        assert_eq!(request["tools"], json!([declaration()]));
    }

    #[test]
    fn other_client_tools_stay() {
        let mut request = side_query_request();
        request["tools"] = json!([
            declaration(),
            {"name": "Bash", "input_schema": {"type": "object"}},
        ]);
        let rewritten = rewritten_request(&request, "q", &rows(), &[declaration()]);
        assert_eq!(
            rewritten["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["Bash"]
        );
    }

    #[test]
    fn string_message_keeps_one_block() {
        let mut request = side_query_request();
        request["messages"] =
            json!([{"role": "user", "content": "Perform a web search for the query: ruby 3.4"}]);
        let rewritten = rewritten_request(&request, "ruby 3.4", &rows(), &[declaration()]);
        let content = rewritten["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
        assert!(
            content[0]["text"]
                .as_str()
                .unwrap()
                .contains("Ruby 3.4 Released")
        );
    }

    #[test]
    fn message_ending_in_a_picture_gets_its_own_text_block() {
        let mut request = side_query_request();
        request["messages"] = json!([{
            "role": "user",
            "content": [{
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}
            }],
        }]);
        let rewritten = rewritten_request(&request, "ruby 3.4", &rows(), &[declaration()]);
        let content = rewritten["messages"][0]["content"].as_array().unwrap();
        assert_eq!(
            content
                .iter()
                .map(|b| b["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["image", "text"]
        );
        assert!(
            content[1]["text"]
                .as_str()
                .unwrap()
                .contains("Ruby 3.4 Released")
        );
    }

    #[test]
    fn forced_choice_of_removed_tool_goes_with_it() {
        let mut request = side_query_request();
        request["tool_choice"] = json!({"type": "tool", "name": "web_search"});
        let rewritten = rewritten_request(&request, "q", &rows(), &[declaration()]);
        assert!(rewritten.get("tool_choice").is_none());
    }

    #[test]
    fn filtered_empty_answer_still_tells_the_model_why() {
        let mut declaration = declaration();
        declaration["allowed_domains"] = json!(["example.test"]);
        let request = side_query_request();
        let rewritten = rewritten_request(&request, "q", &[], &[declaration]);
        let text = rewritten["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("no usable page"));
        assert_eq!(rewritten[MARKER_KEY]["blocks"][1]["content"], json!([]));
    }

    #[test]
    fn whole_body_blocks_open_the_answer_and_state_search_count() {
        let rows = rows();
        let blocks = result_blocks("q", &rows);
        let mut message = json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "hi"}],
            "usage": {"input_tokens": 3, "output_tokens": 4},
        });
        assert!(with_result_blocks(&mut message, &blocks));
        assert_eq!(message["content"].as_array().unwrap().len(), 3);
        assert_eq!(message["content"][1]["type"], "web_search_tool_result");
        assert_eq!(
            message["usage"]["server_tool_use"],
            json!({"web_search_requests": 1})
        );
        assert_eq!(message["usage"]["input_tokens"], 3);
    }

    #[test]
    fn reported_search_count_is_kept() {
        let blocks = result_blocks("q", &rows());
        let mut message = json!({
            "type": "message",
            "content": [],
            "usage": {"server_tool_use": {"web_search_requests": 2}},
        });
        with_result_blocks(&mut message, &blocks);
        assert_eq!(
            message["usage"]["server_tool_use"],
            json!({"web_search_requests": 2})
        );
    }

    #[test]
    fn only_the_first_deployment_decides_whether_claude_keeps_its_search() {
        let cfg = Config::parse(
            "general_settings: {master_key: client}\nmodel_list:\n  - model_name: group\n    litellm_params: {model: openai/gpt-test, api_key: k}\n  - model_name: group\n    litellm_params: {model: anthropic/claude-test, api_key: k}\n",
        )
        .unwrap();
        assert!(!served_by_a_claude_route(&cfg, "group"));
        let cfg = Config::parse(
            "general_settings: {master_key: client}\nmodel_list:\n  - model_name: group\n    litellm_params: {model: anthropic/claude-test, api_key: k}\n  - model_name: group\n    litellm_params: {model: openai/gpt-test, api_key: k}\n",
        )
        .unwrap();
        assert!(served_by_a_claude_route(&cfg, "group"));
    }

    #[test]
    fn only_this_pass_marker_is_read() {
        assert!(marked_blocks(&json!(null)).is_empty());
        assert!(marked_blocks(&json!({"metadata": {"blocks": [{"type": "x"}]}})).is_empty());
        assert!(marked_blocks(&json!({MARKER_KEY: {"blocks": "no"}})).is_empty());
    }

    fn lead_blocks() -> Vec<Value> {
        vec![
            json!({
                "type": "server_tool_use",
                "id": "srvtoolu_abc",
                "name": "web_search",
                "input": {"query": "ruby 3.4"},
            }),
            json!({
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_abc",
                "content": [{
                    "type": "web_search_result",
                    "title": "Ruby 3.4 Released",
                    "url": "https://www.ruby-lang.org/en/news/2024/12/25/ruby-3-4-0-released/",
                    "encrypted_content": "",
                }],
            }),
        ]
    }

    fn sse(payload: &Value) -> Vec<u8> {
        format!(
            "event: {}\ndata: {}\n\n",
            payload["type"].as_str().unwrap_or("message"),
            serde_json::to_string(payload).unwrap()
        )
        .into_bytes()
    }

    fn parsed(frames: Vec<Vec<u8>>) -> Vec<Value> {
        let bytes = frames.concat();
        let text = String::from_utf8(bytes).unwrap();
        text.split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .filter_map(|block| {
                block
                    .lines()
                    .find_map(|line| line.strip_prefix("data:"))
                    .and_then(|data| serde_json::from_str::<Value>(data.trim()).ok())
            })
            .collect()
    }

    fn run_with_lead(body: &[u8], lead: Vec<Value>) -> Vec<Vec<u8>> {
        let mut rewriter = crate::anthropic_dsml::MessagesSseRewriter::new(lead);
        let mut out = rewriter.feed(body);
        out.extend(rewriter.finish());
        out
    }

    #[test]
    fn lead_blocks_open_before_answer_and_move_indexes() {
        let mut body = Vec::new();
        body.extend(sse(
            &json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[]}}),
        ));
        body.extend(sse(&json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})));
        body.extend(sse(&json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"plain prose"}})));
        body.extend(sse(&json!({"type":"content_block_stop","index":0})));
        body.extend(sse(&json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":3,"output_tokens":4}})));
        body.extend(sse(&json!({"type":"message_stop"})));
        let events = parsed(run_with_lead(&body, lead_blocks()));
        let starts: Vec<i64> = events
            .iter()
            .filter(|e| e["type"] == "content_block_start")
            .map(|e| e["index"].as_i64().unwrap())
            .collect();
        assert_eq!(starts, [0, 1, 2]);
        assert_eq!(
            events
                .iter()
                .find(|e| e["type"] == "content_block_start")
                .unwrap()["content_block"]["type"],
            "server_tool_use"
        );
        let deltas = events
            .iter()
            .filter(|e| e["type"] == "content_block_delta")
            .collect::<Vec<_>>();
        assert_eq!(deltas[0]["index"], 0);
        assert_eq!(deltas[1]["index"], 2);
        assert_eq!(deltas[1]["delta"]["text"], "plain prose");
        let stops: Vec<i64> = events
            .iter()
            .filter(|e| e["type"] == "content_block_stop")
            .map(|e| e["index"].as_i64().unwrap())
            .collect();
        assert_eq!(stops, [0, 1, 2]);
        let partial = deltas
            .iter()
            .find(|e| e["delta"]["type"] == "input_json_delta" && e["index"] == 0)
            .unwrap();
        let input: Value =
            serde_json::from_str(partial["delta"]["partial_json"].as_str().unwrap()).unwrap();
        assert_eq!(input, json!({"query": "ruby 3.4"}));
        let delta = events
            .iter()
            .find(|e| e["type"] == "message_delta")
            .unwrap();
        assert_eq!(
            delta["usage"]["server_tool_use"],
            json!({"web_search_requests": 1})
        );
        assert_eq!(delta["usage"]["input_tokens"], 3);
    }

    #[test]
    fn message_already_opened_keeps_its_blocks() {
        let mut body = Vec::new();
        body.extend(sse(&json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[{"type":"text","text":"hi"}]}})));
        body.extend(sse(
            &json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        ));
        body.extend(sse(&json!({"type":"message_stop"})));
        let out = run_with_lead(&body, lead_blocks()).concat();
        assert_eq!(out, body);
    }

    #[test]
    fn upstream_usage_is_not_restated() {
        let mut body = Vec::new();
        body.extend(sse(
            &json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[]}}),
        ));
        body.extend(sse(&json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":3,"server_tool_use":{"web_search_requests":2}}})));
        body.extend(sse(&json!({"type":"message_stop"})));
        let events = parsed(run_with_lead(&body, lead_blocks()));
        let delta = events
            .iter()
            .rfind(|e| e["type"] == "message_delta")
            .unwrap();
        assert_eq!(
            delta["usage"]["server_tool_use"],
            json!({"web_search_requests": 2})
        );
    }

    #[test]
    fn lead_rewriter_handles_split_chunks() {
        let mut body = Vec::new();
        body.extend(sse(
            &json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[]}}),
        ));
        body.extend(sse(&json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"x"}})));
        let mut rewriter = crate::anthropic_dsml::MessagesSseRewriter::new(lead_blocks());
        let mut out = Vec::new();
        for chunk in body.chunks(7) {
            out.extend(rewriter.feed(chunk));
        }
        out.extend(rewriter.finish());
        let events = parsed(out);
        assert!(events.iter().any(|e| e["type"] == "content_block_start"
            && e["index"] == 0
            && e["content_block"]["type"] == "server_tool_use"));
        assert!(events.iter().any(|e| e["type"] == "content_block_delta"
            && e["index"] == 2
            && e["delta"]["text"] == "x"));
    }

    #[test]
    fn failure_traces_name_the_model_and_exception_like_the_original() {
        assert_eq!(
            search_failed_trace("deepseek-v4-pro", "RuntimeError"),
            json!({
                "event": "messages_web_search_failed",
                "model": "deepseek-v4-pro",
                "error": "RuntimeError",
            })
        );
        assert_eq!(
            page_read_failed_trace("deepseek-v4-pro", "ValueError"),
            json!({
                "event": "messages_web_search_page_read_failed",
                "model": "deepseek-v4-pro",
                "error": "ValueError",
            })
        );
        assert_eq!(
            served_trace("deepseek-v4-pro", "网页搜索", 1),
            json!({
                "event": "messages_web_search_served",
                "model": "deepseek-v4-pro",
                "query_chars": 4,
                "rows": 1,
            })
        );
    }
}
