use axum::http::StatusCode;
use axum::{
    Json,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
pub mod pages;

pub fn error(status: StatusCode, message: &str) -> axum::response::Response {
    (
        status,
        Json(json!({"error":{"message":message,"code":status.as_u16()}})),
    )
        .into_response()
}

use crate::config::{Config, Route};
use futures_util::future::FutureExt;
use futures_util::future::join_all;
use reqwest::Client;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

pub(crate) fn browser_client() -> reqwest::Result<Client> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        reqwest::header::ACCEPT_LANGUAGE,
        reqwest::header::HeaderValue::from_static("zh-CN,zh;q=0.9,en;q=0.8"),
    );
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(crate::gateway::browser_user_agent()),
    );
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .default_headers(headers)
        .build()
}

fn is_gemini(name: &str) -> bool {
    let leaf = name
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .rsplit(']')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    leaf.strip_prefix("gemini-").is_some_and(|s| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    })
}
fn count(body: &Value) -> usize {
    match body["commands"]["response_length"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "short" => 5,
        "long" => 20,
        _ => 10,
    }
}
fn field<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default().trim()
}
fn render(groups: Vec<(&str, Vec<Value>)>, unique: bool) -> Option<Value> {
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for (q, group) in groups {
        for row in group {
            let url = field(&row, "url");
            if !url.is_empty() && (!unique || seen.insert(url.to_owned())) {
                rows.push((q, row));
            }
            if rows.len() == 20 {
                break;
            }
        }
        if rows.len() == 20 {
            break;
        }
    }
    if rows.is_empty() {
        return None;
    }
    let input = rows
        .iter()
        .map(|(q, row)| format!("{q} {}", field(row, "url")))
        .collect::<Vec<_>>()
        .join("\n");
    let turn = Sha256::digest(input)[..5]
        .iter()
        .fold(0u64, |n, b| n * 256 + *b as u64);
    let mut results = vec![];
    let mut lines = vec![];
    let mut last = None;
    let mut group = 0;
    for (i, (q, row)) in rows.iter().enumerate() {
        if i > 0 {
            lines.push("-".repeat(80));
        }
        if last != Some(q) {
            group += 1;
            lines.push(format!("查询 {group}：{q}"));
            last = Some(q);
        }
        let url = field(row, "url");
        let domain = url
            .split_once("://")
            .map_or(url, |(_, s)| s)
            .split('/')
            .next()
            .unwrap_or_default();
        let title = match field(row, "title") {
            "" => url,
            t => t,
        };
        let snippet = field(row, "snippet");
        let summary = match field(row, "summary") {
            "" => snippet,
            s => s,
        };
        let date = field(row, "date")
            .get(..10)
            .filter(|s| s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-')
            .map(|s| format!(" Published: {s};"))
            .unwrap_or_default();
        let id = format!("turn{turn}search{i}");
        lines.push(format!("{title} ({url})\n cite {id}{date}"));
        if !summary.is_empty() {
            lines.push(summary.into());
        }
        let snippet = if snippet.is_empty() { summary } else { snippet };
        results.push(json!({"type":"text_result","domain":domain,"ref_id":id,"title":title,"url":url,"snippet":snippet.chars().take(400).collect::<String>()}));
    }
    Some(json!({"output":lines.join("\n"),"results":results,"encrypted_output":null}))
}

fn relevant(q: &str, rows: &[Value]) -> bool {
    let hay = rows
        .iter()
        .map(|v| format!("{} {}", field(v, "title"), field(v, "url")))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let cjk = |c: char| ('一'..='鿿').contains(&c);
    if q.contains(cjk) {
        return q
            .chars()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|w| cjk(w[0]) && cjk(w[1]) && hay.contains(&w.iter().collect::<String>()));
    }
    q.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|t| t.chars().count() >= 3 && hay.contains(t))
}
async fn post(req: reqwest::RequestBuilder) -> Option<Value> {
    let response = req.send().await.ok()?;
    if response.status() != StatusCode::OK {
        return None;
    }
    response.json().await.ok()
}
async fn route_key(auth: &crate::provider_auth::Runtime, route: &Route) -> Option<String> {
    if let Some(account) = route.key.strip_prefix(crate::provider_auth::MARKER) {
        if !crate::provider_auth::trusted_endpoint(&route.base) {
            return None;
        }
        auth.core_credential(account)
            .await
            .ok()
            .map(|(token, _)| token)
    } else {
        Some(route.key.clone())
    }
}
async fn native(
    client: &Client,
    r: &Route,
    key: &str,
    body: &Value,
    deepseek: bool,
) -> Option<Value> {
    if key.is_empty() || (!deepseek && !r.probe_model().to_ascii_lowercase().starts_with("claude"))
    {
        return None;
    }
    let qs = queries(body);
    let groups = join_all(
        qs.iter()
            .map(|q| native_query(client, r, key, body, deepseek, q)),
    )
    .await
    .into_iter()
    .collect::<Option<Vec<_>>>()?;
    render(groups, true)
}
// Acquire one slot per HTTP request, not one for the entire group.
async fn search_slot(r: &Route) -> Option<crate::concurrency::Permit> {
    tokio::time::timeout(Duration::from_secs(60), r.slots.acquire_owned())
        .await
        .ok()?
        .ok()
}
async fn native_query<'a>(
    client: &Client,
    r: &Route,
    key: &str,
    body: &Value,
    deepseek: bool,
    q: &'a str,
) -> Option<(&'a str, Vec<Value>)> {
    let _permit = search_slot(r).await?;
    if deepseek {
        let mut data = json!({"query":q,"count":count(body)});
        if let Some(input) = body["input"].as_str().filter(|s| !s.is_empty()) {
            data["ori_question"] = input.chars().take(128).collect::<String>().into();
        }
        let v = post(
            client
                .post(format!("{}/tools/search", r.base))
                .bearer_auth(key)
                .json(&data),
        )
        .await?;
        return Some((q, v["results"].as_array().cloned().unwrap_or_default()));
    }
    let data = json!({"model":r.probe_model(),"max_tokens":1024,"tools":[{"type":"web_search_20250305","name":"web_search","max_uses":5}],"messages":[{"role":"user","content":format!("Search the web for: {q}\n\nReply with one line per page the search returned: the page title, then its URL. Do not summarise and do not add anything else.")} ]});
    let v = post(
        client
            .post(crate::wire::endpoint_for(&r.base, "messages"))
            .bearer_auth(key)
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .json(&data),
    )
    .await?;
    let mut rows = vec![];
    for block in v["content"].as_array()? {
        if block["type"] != "web_search_tool_result" {
            continue;
        }
        for item in block["content"].as_array().into_iter().flatten() {
            let url = field(item, "url");
            if item["type"] == "web_search_result" && !url.is_empty() {
                let title = match field(item, "title") {
                    "" => url.rsplit("://").next()?.split('/').next()?,
                    t => t,
                };
                rows.push(json!({"title":title,"url":url,"date":item["page_age"]}));
            }
        }
    }
    relevant(q, &rows).then_some((q, rows))
}

async fn google(client: &Client, r: &Route, key: &str, q: &str) -> Option<Vec<Value>> {
    let probe = r.probe_model();
    let model = probe.strip_prefix("models/").unwrap_or(probe);
    if !is_gemini(model) || model.contains(['/', ']']) || key.is_empty() {
        return None;
    }
    let base = reqwest::Url::parse(&r.base).ok()?;
    let root = if base.scheme() == "https"
        && base.host_str() == Some("generativelanguage.googleapis.com")
    {
        base.origin().ascii_serialization()
    } else if r.native_gemini {
        r.base
            .strip_suffix("/v1beta")
            .or_else(|| r.base.strip_suffix("/v1"))
            .unwrap_or(&r.base)
            .into()
    } else {
        return None;
    };
    let _permit = search_slot(r).await?;
    let data = json!({"contents":[{"role":"user","parts":[{"text":format!("Use Google Search to find sources for: {q}")}]}],"tools":[{"google_search":{}}],"generationConfig":{"maxOutputTokens":1024}});
    let v = post(
        client
            .post(format!("{root}/v1beta/models/{model}:generateContent"))
            .header("x-goog-api-key", key)
            .timeout(Duration::from_secs(20))
            .json(&data),
    )
    .await?;
    for c in v["candidates"].as_array()? {
        let mut rows = vec![];
        for chunk in c["groundingMetadata"]["groundingChunks"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let w = &chunk["web"];
            let url = field(w, "uri");
            if reqwest::Url::parse(url).is_ok_and(|u| {
                matches!(u.scheme(), "http" | "https")
                    && u.has_host()
                    && u.username().is_empty()
                    && u.password().is_none()
            }) {
                rows.push(json!({"url":url,"title":w["title"]}));
            }
        }
        if !rows.is_empty() {
            return Some(rows);
        }
    }
    None
}
async fn gemini(
    client: &Client,
    auth: &crate::provider_auth::Runtime,
    routes: &[&Route],
    body: &Value,
) -> Option<Value> {
    let settings = &body["settings"];
    let access = &settings["external_web_access"];
    let present = |v: &Value| {
        v.as_array().is_some_and(|a| !a.is_empty()) || v.as_str().is_some_and(|s| !s.is_empty())
    };
    if (access != true && access != "live")
        || ["allowed_domains", "blocked_domains"]
            .iter()
            .any(|k| present(&settings["filters"][k]))
    {
        return None;
    }
    let mut qs = vec![];
    for row in body["commands"]["search_query"]
        .as_array()?
        .iter()
        .filter(|r| !field(r, "q").is_empty())
        .take(4)
    {
        if present(&row["domains"]) || !row["recency"].is_null() {
            return None;
        }
        qs.push(field(row, "q").chars().take(128).collect::<String>());
    }
    let groups = join_all(qs.iter().map(|q| async move {
        for r in routes {
            let Some(key) = route_key(auth, r).await else {
                continue;
            };
            if let Some(mut rows) = google(client, r, &key, q).await {
                rows.truncate(count(body));
                return (q.as_str(), rows);
            }
        }
        (q.as_str(), vec![])
    }))
    .await;
    let missing = groups
        .iter()
        .filter(|(_, v)| v.is_empty())
        .map(|(q, _)| *q)
        .collect::<Vec<_>>();
    let mut answer = render(groups, false)?;
    if !missing.is_empty() {
        answer["output"] = format!(
            "{}\n\nGemini 没有为以下查询返回来源：{}",
            field(&answer, "output"),
            missing.join("；")
        )
        .into();
    }
    Some(answer)
}

async fn backend(
    client: &Client,
    auth: &crate::provider_auth::Runtime,
    cfg: &Config,
    ttl: Duration,
    name: &str,
    body: &Value,
) -> Option<Value> {
    let mut routes: Vec<_> = cfg
        .routes
        .iter()
        .filter(|r| r.name == name && !r.realtime())
        .collect();
    let selected = is_gemini(name)
        || is_gemini(field(body, "model"))
        || routes.iter().all(|r| is_gemini(r.probe_model()));
    if selected {
        routes.retain(|r| is_gemini(r.probe_model()));
        if let Some(answer) = gemini(client, auth, &routes, body).await {
            return Some(answer);
        }
    }
    for r in routes {
        let Some(key) = route_key(auth, r).await else {
            continue;
        };
        let deepseek = !selected
            && reqwest::Url::parse(&r.base).is_ok_and(|u| u.host_str() == Some("api.deepseek.com"));
        if let Some(answer) = native(client, r, &key, body, deepseek).await {
            return Some(answer);
        }
        if deepseek
            || r.search_rejected_at
                .lock()
                .unwrap()
                .is_some_and(|t| t.elapsed() < ttl)
        {
            continue;
        }
        let Some(_permit) = r.slots.try_acquire_owned() else {
            continue;
        };
        let mut forwarded = body.clone();
        request_id(&mut forwarded);
        forwarded["model"] = r.probe_model().to_owned().into();
        let mut req = client.post(crate::wire::endpoint_for(&r.base, "alpha/search"));
        if !key.is_empty() {
            req = req.bearer_auth(&key);
        }
        let Ok(response) = req.json(&forwarded).send().await else {
            continue;
        };
        if matches!(response.status().as_u16(), 404 | 501) && !ttl.is_zero() {
            *r.search_rejected_at.lock().unwrap() = Some(Instant::now());
        }
        if response.status() == StatusCode::OK
            && let Ok(answer) = response.json::<Value>().await
            && !field(&answer, "output").is_empty()
        {
            return Some(answer);
        }
    }
    None
}
pub fn request_id(body: &mut Value) {
    if body.get("id").is_none() {
        body["id"] = format!("search-{}", uuid::Uuid::new_v4()).into();
    }
}

/// A failure that escaped the whole search pass.
///
/// Every per-deployment failure is answered inside the backend loop and reads
/// as "this route found nothing", exactly like the original's `try` blocks.
/// Only a fault that would have left that loop as an exception lands here, and
/// the caller keeps the client's own declaration instead of failing the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchFailure {
    name: String,
}

impl SearchFailure {
    pub(crate) fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    /// The exception name a caller reports, in the original's
    /// `type(exc).__name__` shape.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

/// Run one pass, turning an escaped fault into a named failure.
async fn guarded<T>(pass: impl std::future::Future<Output = T>) -> Result<T, SearchFailure> {
    std::panic::AssertUnwindSafe(pass)
        .catch_unwind()
        .await
        .map_err(|_| SearchFailure::new("RuntimeError"))
}

/// Run one Messages search side-request through the same backend table the
/// Codex search endpoint uses, returning only the structured result rows.
pub(crate) async fn search_pages(
    client: &Client,
    cfg: &Config,
    auth: &crate::provider_auth::Runtime,
    ttl: Duration,
    name: &str,
    query: &str,
    question: Option<&str>,
) -> Result<Vec<Value>, SearchFailure> {
    let mut body = json!({
        "id": "messages-web-search",
        "commands": {"search_query": [{"q": query}]},
    });
    if let Some(question) = question.map(str::trim).filter(|q| !q.is_empty()) {
        body["input"] = question.into();
    }
    let payload = guarded(backend(client, auth, cfg, ttl, name, &body)).await?;
    Ok(payload
        .and_then(|payload| payload["results"].as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(Value::is_object)
        .collect())
}

/// Give the top Messages search results the text `open` would have read.
///
/// Best-effort: a page that cannot be read keeps its row without `content`.
pub(crate) async fn read_result_pages(
    client: &Client,
    cfg: &Config,
    auth: &crate::provider_auth::Runtime,
    name: &str,
    rows: &[Value],
) -> Result<(Vec<Value>, usize, usize), SearchFailure> {
    guarded(read_result_pages_inner(client, cfg, auth, name, rows)).await
}

async fn read_result_pages_inner(
    client: &Client,
    cfg: &Config,
    auth: &crate::provider_auth::Runtime,
    name: &str,
    rows: &[Value],
) -> (Vec<Value>, usize, usize) {
    let deepseek = cfg
        .routes
        .iter()
        .filter(|route| {
            !route.realtime() && route.name == name && route.base.contains("api.deepseek.com")
        })
        .find_map(|route| Some(route));
    let mut base = String::new();
    let mut key = String::new();
    if let Some(route) = deepseek
        && let Some(value) = route_key(auth, route).await
    {
        base = route.base.trim_end_matches('/').to_owned();
        key = value;
    }
    let client = client.clone();
    read_pages_with(
        rows,
        crate::messages_web_search::MESSAGES_PAGE_READS,
        |url| {
            let client = client.clone();
            let base = base.clone();
            let key = key.clone();
            async move { fetch_result_page(&client, &base, &key, url).await }
        },
    )
    .await
}

async fn read_pages_with<F, Fut>(
    rows: &[Value],
    limit: usize,
    fetch: F,
) -> (Vec<Value>, usize, usize)
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Option<(String, String)>>,
{
    if rows.is_empty() || limit == 0 {
        return (rows.to_vec(), 0, 0);
    }
    let wanted: Vec<String> = rows
        .iter()
        .take(limit)
        .filter_map(|row| {
            row.get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
        })
        .collect();
    if wanted.is_empty() {
        return (rows.to_vec(), 0, 0);
    }
    // The original gathers every page read at once; a page that fails keeps its
    // row without text instead of shortening the pass.
    let reads = join_all(wanted.iter().cloned().map(fetch)).await;
    let mut texts = std::collections::HashMap::new();
    for (url, read) in wanted.iter().zip(reads) {
        let Some((_, content)) = read else {
            continue;
        };
        let text = content.trim();
        if text.is_empty() || text.contains(crate::messages_web_search::SCRIPT_RENDERED_PAGE_MARKER)
        {
            continue;
        }
        texts.insert(
            url.clone(),
            content
                .chars()
                .take(crate::messages_web_search::MESSAGES_PAGE_TEXT_CHARS)
                .collect::<String>(),
        );
    }
    let requested = wanted.len();
    let read = texts.len();
    if texts.is_empty() {
        return (rows.to_vec(), requested, read);
    }
    let enriched = rows
        .iter()
        .map(|row| {
            let mut updated = row.clone();
            if let Some(url) = row.get("url").and_then(Value::as_str).map(str::trim)
                && let Some(text) = texts.get(url)
                && let Some(object) = updated.as_object_mut()
            {
                object.insert("content".into(), Value::String(text.clone()));
            }
            updated
        })
        .collect();
    (enriched, requested, read)
}

async fn fetch_result_page(
    client: &Client,
    base: &str,
    key: &str,
    url: String,
) -> Option<(String, String)> {
    if let Some(page) = pages::read(&url).await {
        return Some((page.title, page.text));
    }
    if base.is_empty() || key.is_empty() {
        return None;
    }
    let payload = post(
        client
            .post(format!("{base}/tools/fetch"))
            .bearer_auth(key)
            .json(&json!({"url": url})),
    )
    .await?;
    let title = payload["title"]
        .as_str()
        .filter(|title| !title.is_empty())
        .unwrap_or(&url)
        .to_owned();
    let content = payload["content"].as_str().unwrap_or_default().to_owned();
    Some((title, content))
}
pub async fn serve(
    client: &Client,
    cfg: &Config,
    auth: &crate::provider_auth::Runtime,
    ttl: Duration,
    name: &str,
    body: &Value,
) -> Response {
    if queries(body).is_empty() && !pages(body) {
        return tips(name, body, "这次调用没有可执行的指令");
    }
    let session = ["id", "session_id", "thread_id"]
        .into_iter()
        .map(|k| field(body, k))
        .find(|s| !s.is_empty())
        .unwrap_or("codex-default");
    let route = cfg.resolve(name);
    let answer = match route {
        Some(model) => backend(client, auth, cfg, ttl, model, body).await,
        None => None,
    };
    let answer = pages::finish(session, body, answer).await;
    if let Some(mut answer) = answer {
        notes(body, &mut answer);
        return Json(answer).into_response();
    }
    tips(
        name,
        body,
        if route.is_none() {
            "这个公开模型没有任何可路由的部署"
        } else {
            "这条路线没有可用的搜索后端"
        },
    )
}

pub fn queries(body: &Value) -> Vec<String> {
    let commands = &body["commands"];
    let mut queries: Vec<String> = commands["search_query"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["q"].as_str())
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .take(4)
        .map(|q| q.chars().take(128).collect())
        .collect();
    if queries.is_empty()
        && !pages(body)
        && let Some(input) = body["input"]
            .as_str()
            .map(str::trim)
            .filter(|q| !q.is_empty())
    {
        queries.push(input.chars().take(128).collect());
    }
    queries
}
pub fn pages(body: &Value) -> bool {
    ["open", "find"].into_iter().any(|key| {
        body["commands"][key]
            .as_array()
            .is_some_and(|v| !v.is_empty())
    })
}

pub fn tips(model: &str, body: &Value, reason: &str) -> Response {
    let mut output = format!(
        "这次搜索没有执行：{reason}（模型 {model}）。\n这个结论只针对搜索本身，不代表你不能继续查证或用其他工具。\n下一步用本机已有的浏览器把页面读回来，再基于真实页面作答：\n  1) 内置浏览器：调用 cua_repl 的 js，执行 await cua.createBrowserTab(\"iab\", \"<下面的地址>\"); 然后读取页面文本。\n  2) 终端 Playwright：npx playwright-cli open \"<下面的地址>\"。\n不要用 curl / requests 直接抓搜索结果页——这些站点会返回反爬页面，白白消耗上下文。\n在拿到真实页面内容之前，不要凭空给出链接或细节。"
    );
    if let Some(first) = queries(body).first() {
        use std::fmt::Write;
        let mut encoded = String::new();
        for byte in first.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
                encoded.push(byte as char);
            } else {
                write!(encoded, "%{byte:02X}").unwrap();
            }
        }
        output.push_str(&format!("\n  入口：https://www.bing.com/search?q={encoded}\n  入口：https://www.baidu.com/s?wd={encoded}"));
    }
    Json(json!({"output":output,"encrypted_output":null,"results":[]})).into_response()
}

fn unsupported_commands(body: &Value) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
    [
        ("image_query", "图片搜索没有执行，请改用文本搜索。"),
        (
            "click",
            "click 没有执行（本端点不维护页面内的编号链接），请直接 open 目标 URL。",
        ),
        (
            "screenshot",
            "screenshot 没有执行（本端点不渲染 PDF），请直接 open 该页面读取文本。",
        ),
        ("finance", "finance 没有执行（本端点没有行情数据）。"),
        ("weather", "weather 没有执行（本端点没有天气数据）。"),
        ("sports", "sports 没有执行（本端点没有赛程数据）。"),
        ("time", "time 没有执行（本端点不换算时间）。"),
    ]
    .into_iter()
    .filter(move |(name, _)| match &body["commands"][*name] {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(v) => v.as_f64() != Some(0.0),
        Value::String(v) => !v.is_empty(),
        Value::Array(v) => !v.is_empty(),
        Value::Object(v) => !v.is_empty(),
    })
}

fn notes(body: &Value, answer: &mut Value) {
    let output = answer["output"].as_str().unwrap_or_default();
    let mut parts = vec![output];
    for (command, _) in unsupported_commands(body) {
        if !output.contains(command) {
            parts.push(command);
        }
    }
    if parts.len() > 1 {
        answer["output"] = parts
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
            .into();
    }
}

#[cfg(test)]
mod messages_search_tests {
    use super::*;

    #[tokio::test]
    async fn only_the_top_result_pages_are_read_and_rows_are_not_mutated() {
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rows = vec![
            json!({"title": "a", "url": "https://a.test/1"}),
            json!({"title": "b", "url": "https://a.test/2"}),
            json!({"title": "c", "url": "https://a.test/3"}),
        ];
        let original = rows.clone();
        let seen = asked.clone();
        let (enriched, requested, read) = read_pages_with(&rows, 2, move |url| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(url.clone());
                Some((url.clone(), format!("page text for {url}")))
            }
        })
        .await;
        assert_eq!(
            *asked.lock().unwrap(),
            ["https://a.test/1", "https://a.test/2"]
        );
        assert_eq!(requested, 2);
        assert_eq!(read, 2);
        assert_eq!(enriched[0]["content"], "page text for https://a.test/1");
        assert!(enriched[2].get("content").is_none());
        assert!(rows[0].get("content").is_none());
        assert_eq!(rows, original);
    }

    #[tokio::test]
    async fn unreadable_pages_keep_their_rows() {
        let rows = vec![
            json!({"url": "https://a.test/1"}),
            json!({"url": "https://a.test/2"}),
        ];
        let (enriched, requested, read) = read_pages_with(&rows, 2, |url| async move {
            if url.ends_with("/2") {
                return None;
            }
            None
        })
        .await;
        assert_eq!(enriched, rows);
        assert_eq!(requested, 2);
        assert_eq!(read, 0);
    }

    #[tokio::test]
    async fn script_rendered_pages_are_not_evidence() {
        let rows = vec![json!({"url": "https://a.test/1"})];
        let (enriched, requested, read) = read_pages_with(&rows, 2, |_url| async move {
            Some((
                "t".into(),
                "（这个页面用脚本渲染正文，纯文本读取拿不到内容。）".into(),
            ))
        })
        .await;
        assert!(enriched[0].get("content").is_none());
        assert_eq!(requested, 1);
        assert_eq!(read, 0);
    }

    #[tokio::test]
    async fn deepseek_fetch_fallback_supplies_page_text_for_unreadable_hosts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = axum::Router::new().route(
            "/v1/tools/fetch",
            axum::routing::post(
                |headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer k")
                    );
                    assert_eq!(body["url"], "http://127.0.0.1:9/blocked");
                    Json(json!({"title": "Page", "content": "page body"}))
                },
            ),
        );
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::new();
        let fetched = fetch_result_page(
            &client,
            &format!("http://{addr}/v1"),
            "k",
            "http://127.0.0.1:9/blocked".into(),
        )
        .await;
        assert_eq!(fetched, Some(("Page".into(), "page body".into())));
        task.abort();
    }

    #[tokio::test]
    async fn a_failed_fetch_fallback_leaves_the_page_unread() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = axum::Router::new().fallback(|| async { StatusCode::BAD_GATEWAY });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::new();
        let fetched = fetch_result_page(
            &client,
            &format!("http://{addr}/v1"),
            "k",
            "http://127.0.0.1:9/blocked".into(),
        )
        .await;
        assert!(fetched.is_none());
        task.abort();
    }

    #[tokio::test]
    async fn page_text_is_bounded() {
        let rows = vec![json!({"url": "https://a.test/1"})];
        let (enriched, _, read) = read_pages_with(&rows, 2, |_url| async move {
            Some(("t".into(), "长".repeat(4000)))
        })
        .await;
        assert_eq!(read, 1);
        assert_eq!(
            enriched[0]["content"].as_str().unwrap().chars().count(),
            crate::messages_web_search::MESSAGES_PAGE_TEXT_CHARS
        );
    }

    #[tokio::test]
    async fn result_pages_are_read_concurrently() {
        // Two reads that only finish once both have started: a sequential pass
        // would deadlock on the barrier and time out.
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let rows = vec![
            json!({"url": "https://a.test/1"}),
            json!({"url": "https://a.test/2"}),
        ];
        let (enriched, requested, read) = read_pages_with(&rows, 2, |url| {
            let barrier = barrier.clone();
            async move {
                barrier.wait().await;
                Some((url.clone(), format!("page text for {url}")))
            }
        })
        .await;
        assert_eq!(requested, 2);
        assert_eq!(read, 2);
        assert_eq!(enriched[1]["content"], "page text for https://a.test/2");
    }

    #[tokio::test]
    async fn an_escaped_fault_names_the_failure_and_leaves_other_passes_alone() {
        let failed = guarded(async { panic!("search pass blew up") })
            .await
            .unwrap_err();
        assert_eq!(failed.name(), "RuntimeError");
        assert_eq!(guarded(async { 7 }).await, Ok(7));
    }
}
