use kuchikiki::traits::TendrilSink;
use reqwest::Url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type Refs = VecDeque<(String, String)>;
static SESSIONS: LazyLock<Mutex<VecDeque<(String, Refs)>>> = LazyLock::new(Mutex::default);
static STATE_PATH: OnceLock<PathBuf> = OnceLock::new();
const MAX_SHARED_REFERENCES: usize = 4096;
const SHARED_REFERENCE_TTL_SECONDS: f64 = 7.0 * 24.0 * 60.0 * 60.0;

pub(crate) fn configure(runtime: &Path) {
    let configured = std::env::var_os("YOUNG_ROUTER_SEARCH_STATE_FILE")
        .map(|value| value.to_string_lossy().trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let recovery = std::env::var_os("YOUNG_ROUTER_ROUTE_RECOVERY_STATE_FILE")
        .map(|value| value.to_string_lossy().trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let path = configured
        .or_else(|| {
            recovery.map(|path| {
                path.parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join("web-search-references.json")
            })
        })
        .unwrap_or_else(|| runtime.join("web-search-references.json"));
    let _ = STATE_PATH.set(path);
}

fn shared_path() -> Option<&'static Path> {
    STATE_PATH.get().map(PathBuf::as_path)
}

fn clean_url(value: &str) -> Option<String> {
    let value = value.trim();
    (value.starts_with("http://") || value.starts_with("https://")).then(|| value.to_owned())
}

fn epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
fn valid_ref(reference: &str) -> bool {
    let lower = reference.to_ascii_lowercase();
    let Some(tail) = lower.strip_prefix("turn") else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    ["search", "view"].into_iter().any(|sep| {
        tail.split_once(sep)
            .is_some_and(|(a, b)| digits(a) && digits(b))
    })
}
fn remember_local(session: &str, id: &str, url: &str) {
    if !valid_ref(id) || !(url.starts_with("http://") || url.starts_with("https://")) {
        return;
    }
    let mut all = SESSIONS.lock().unwrap();
    let mut group = all
        .iter()
        .position(|(key, _)| key == session)
        .and_then(|i| all.remove(i))
        .unwrap_or_else(|| (session.to_owned(), Refs::new()));
    group.1.retain(|(k, _)| k != id);
    group.1.push_back((id.into(), url.into()));
    if group.1.len() > 200 {
        group.1.pop_front();
    }
    all.push_back(group);
    if all.len() > 256 {
        all.pop_front();
    }
}

fn remember_shared(references: impl IntoIterator<Item = (String, String)>) {
    let Some(path) = shared_path() else {
        return;
    };
    let remembered: Vec<(String, String)> = references
        .into_iter()
        .filter(|(id, _)| valid_ref(id))
        .filter_map(|(id, url)| clean_url(&url).map(|url| (id, url)))
        .collect();
    if remembered.is_empty() {
        return;
    }
    let now = epoch().trunc() as i64;
    let cutoff = now - SHARED_REFERENCE_TTL_SECONDS as i64;
    let _ = crate::runtime_store::update_document(path, |document| {
        let existing = document
            .get("references")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut clean: Vec<(String, String, i64)> = existing
            .into_iter()
            .filter_map(|(key, entry)| {
                if !valid_ref(&key) {
                    return None;
                }
                let url = entry
                    .get("url")
                    .and_then(Value::as_str)
                    .or_else(|| entry.as_str())?;
                let url = clean_url(url)?;
                let updated = entry
                    .get("updated_at")
                    .and_then(Value::as_i64)
                    .or_else(|| {
                        entry
                            .get("updated_at")
                            .and_then(Value::as_u64)
                            .map(|v| v as i64)
                    })
                    .unwrap_or(now);
                (updated >= cutoff).then_some((key, url, updated))
            })
            .collect();
        clean.retain(|(key, _, _)| !remembered.iter().any(|(id, _)| id == key));
        clean.extend(remembered.iter().cloned().map(|(id, url)| (id, url, now)));
        clean.sort_by(|left, right| right.2.cmp(&left.2));
        clean.truncate(MAX_SHARED_REFERENCES);
        document.clear();
        document.insert("schema_version".into(), 1.into());
        document.insert(
            "references".into(),
            Value::Object(
                clean
                    .into_iter()
                    .map(|(key, url, updated_at)| (key, json!({"url":url,"updated_at":updated_at})))
                    .collect(),
            ),
        );
    });
}

fn remember(session: &str, id: &str, url: &str) {
    remember_local(session, id, url);
    remember_shared([(id.to_owned(), url.to_owned())]);
}

fn remember_many<'a>(session: &str, references: impl IntoIterator<Item = (&'a str, &'a str)>) {
    let references: Vec<_> = references.into_iter().collect();
    for (id, url) in &references {
        remember_local(session, id, url);
    }
    remember_shared(
        references
            .into_iter()
            .map(|(id, url)| (id.to_owned(), url.to_owned())),
    );
}

fn shared_url(id: &str) -> Option<String> {
    let path = shared_path()?;
    let document = crate::runtime_store::read_document(path).ok()?;
    let entry = document.get("references")?.as_object()?.get(id)?;
    let url = entry
        .get("url")
        .and_then(Value::as_str)
        .or_else(|| entry.as_str())?;
    clean_url(url)
}

fn resolve(session: &str, id: &str) -> Option<String> {
    if let Some(url) = clean_url(id) {
        return Some(url);
    }
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let local = SESSIONS
        .lock()
        .unwrap()
        .iter()
        .find(|(s, _)| s == session)
        .and_then(|(_, refs)| refs.iter().find(|(k, _)| k == id))
        .map(|(_, url)| url.clone());
    if local.is_some() {
        return local;
    }
    let url = shared_url(id)?;
    remember_local(session, id, &url);
    Some(url)
}
pub(crate) struct Page {
    pub(crate) title: String,
    pub(crate) text: String,
}
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_documentation()
                && a > 0
                && a < 224
                && !(a == 100 && (64..128).contains(&b))
                && !(a == 198 && matches!(b, 18 | 19))
                && !(a == 192 && matches!((b, c), (0, 0) | (88, 99)))
        }
        IpAddr::V6(v) => {
            let [a, b, ..] = v.segments();
            (0x2000..0x4000).contains(&a)
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
                && !(0x3fff == a && b < 0x1000)
        }
    }
}
// Resolve once per hop and pin the checked addresses through the connection.
pub(crate) async fn read(url: &str) -> Option<Page> {
    let mut url = Url::parse(url).ok()?;
    let mut seen = HashSet::new();
    for _ in 0..10 {
        url.set_fragment(None);
        if !seen.insert(url.clone())
            || !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
        {
            return None;
        }
        let host = url.host_str()?.trim_matches(['[', ']']);
        let addresses: Vec<_> = tokio::net::lookup_host((host, url.port_or_known_default()?))
            .await
            .ok()?
            .collect();
        if addresses.is_empty() || !addresses.iter().all(|a| is_public_ip(a.ip())) {
            return None;
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(crate::gateway::browser_user_agent())
            .resolve_to_addrs(host, &addresses)
            .build()
            .ok()?;
        let mut r = client
            .get(url.clone())
            .header("Accept", "text/html,application/xhtml+xml,text/plain;q=0.9")
            .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
            .send()
            .await
            .ok()?;
        if r.status().is_redirection() {
            url = url.join(r.headers().get("location")?.to_str().ok()?).ok()?;
            continue;
        }
        if r.status() != 200 {
            return None;
        }
        let mime = r
            .headers()
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mut bytes = Vec::new();
        const MAX: usize = 2 * 1024 * 1024;
        while let Some(chunk) = r.chunk().await.ok()? {
            bytes.extend_from_slice(&chunk[..chunk.len().min(MAX - bytes.len())]);
            if bytes.len() == MAX {
                break;
            }
        }
        let encoding = mime
            .split(';')
            .skip(1)
            .filter_map(|s| s.trim().strip_prefix("charset="))
            .find_map(|s| encoding_rs::Encoding::for_label(s.trim_matches(['\'', '"']).as_bytes()))
            .unwrap_or(encoding_rs::UTF_8);
        let (text, _, _) = encoding.decode(&bytes);
        if mime.contains("html") || text.trim_start().starts_with('<') {
            let (page, next) = html(&text, url.as_str());
            if let Some(next) = next.and_then(|s| url.join(&s).ok())
                && !seen.contains(&next)
            {
                url = next;
                continue;
            }
            return Some(page);
        }
        return Some(Page {
            title: url.to_string(),
            text: text.into_owned(),
        });
    }
    None
}

#[derive(Default)]
struct Prose {
    lines: Vec<String>,
    links: Vec<String>,
    text: String,
    linked: usize,
    visible: usize,
}
impl Prose {
    fn flush(&mut self) {
        let line = self.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let menu = self.linked * 5 > self.visible * 4 && line.chars().count() < 200;
        self.text.clear();
        self.linked = 0;
        self.visible = 0;
        if line.is_empty() {
            return;
        }
        if menu {
            self.links.push(line);
        } else {
            self.release();
            self.lines.push(line);
        }
    }
    fn release(&mut self) {
        if self.links.len() < 3 {
            self.lines.append(&mut self.links);
        } else {
            self.links.clear();
        }
    }
    fn walk(&mut self, node: &kuchikiki::NodeRef, heading: bool, link: bool, depth: usize) {
        if depth > 256 {
            return;
        }
        if let Some(cell) = node.as_text() {
            let text = cell.borrow();
            self.text.push_str(&text);
            let n = text.trim().chars().count();
            self.visible += n;
            if link && !heading {
                self.linked += n;
            }
            return;
        }
        let tag = node.as_element().map_or("", |e| e.name.local.as_ref());
        if matches!(
            tag,
            "head"
                | "title"
                | "script"
                | "style"
                | "noscript"
                | "template"
                | "svg"
                | "iframe"
                | "nav"
                | "header"
                | "footer"
                | "aside"
                | "menu"
                | "form"
                | "button"
                | "select"
                | "dialog"
                | "canvas"
                | "video"
                | "audio"
                | "object"
        ) {
            return;
        }
        let heading = heading || matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
        let block = matches!(
            tag,
            "p" | "div"
                | "br"
                | "li"
                | "tr"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "section"
                | "article"
                | "main"
                | "pre"
                | "table"
                | "blockquote"
                | "ul"
                | "ol"
                | "dd"
                | "dt"
                | "figcaption"
                | "hr"
        );
        if block {
            self.flush();
        } else if matches!(tag, "a" | "td" | "th") {
            self.text.push(' ');
        }
        for child in node.children() {
            self.walk(&child, heading, link || tag == "a", depth + 1);
        }
        if block {
            self.flush();
        } else if matches!(tag, "td" | "th") {
            self.text.push(' ');
        }
    }
    fn finish(mut self) -> String {
        self.flush();
        self.release();
        self.lines.dedup();
        let n = self.lines.len();
        for len in (5..=(n / 2).min(60)).rev() {
            if self.lines[..n - 1]
                .windows(len)
                .any(|w| w == &self.lines[n - len..])
            {
                self.lines.truncate(n - len);
                break;
            }
        }
        self.lines.join("\n")
    }
}
fn html(text: &str, url: &str) -> (Page, Option<String>) {
    let root = kuchikiki::parse_html().one(text);
    let next = root
        .document_node
        .select("meta[http-equiv]")
        .unwrap()
        .find_map(|m| {
            let a = m.attributes.borrow();
            if !a.get("http-equiv")?.eq_ignore_ascii_case("refresh") {
                return None;
            }
            let (k, v) = a.get("content")?.split_once(';')?.1.split_once('=')?;
            (k.trim().eq_ignore_ascii_case("url"))
                .then(|| v.trim().trim_matches(['\'', '"']).to_owned())
        });
    let title = root
        .document_node
        .select_first("title")
        .ok()
        .map(|n| n.text_contents().trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| url.into());
    let scope = root
        .document_node
        .select_first("article, main")
        .map(|n| n.as_node().clone())
        .unwrap_or(root.document_node);
    let mut p = Prose::default();
    p.walk(&scope, false, false, 0);
    let mut text = p.finish();
    if text.is_empty() {
        text = "（这个页面用脚本渲染正文，纯文本读取拿不到内容。）".into();
    }
    (Page { title, text }, next)
}

fn excerpt(text: &str, line: usize) -> String {
    let n = text.lines().count();
    let start = line.min(n.saturating_sub(1));
    let mut result = Vec::new();
    let mut budget: usize = 8000;
    for (i, s) in text.lines().enumerate().skip(start) {
        let item = format!("L{i}: {s}");
        let size = item.chars().count() + 1;
        if size > budget && !result.is_empty() {
            break;
        }
        result.push(item.chars().take(budget).collect());
        budget = budget.saturating_sub(size);
    }
    let end = start + result.len();
    if end < n {
        result.push(format!("（本页共 {n} 行，本次到 L{} 结束，还剩 {} 行；需要后面的内容请带 lineno={end} 再 open。）",end-1,n-end));
    }
    result.join("\n")
}
#[derive(PartialEq)]
enum Command {
    Open(usize),
    Find(String),
}
impl Command {
    fn new(k: &str, v: &Value) -> Self {
        if k == "open" {
            Self::Open(v["lineno"].as_u64().unwrap_or_default() as usize)
        } else {
            Self::Find(v["pattern"].as_str().unwrap_or_default().into())
        }
    }
    fn served(&self, output: &str) -> bool {
        let text = output
            .lines()
            .filter(|line| {
                !(line.contains("Source:")
                    && (line.contains("Total lines:") || line.contains("Crawled:")))
            })
            .collect::<Vec<_>>()
            .join("\n")
            .replace('\\', "");
        if text.contains("Total lines: 0") {
            return false;
        }
        match self {
            Command::Open(n) => text
                .lines()
                .filter_map(|line| {
                    line.strip_prefix('L')?
                        .split_once(':')?
                        .0
                        .parse::<usize>()
                        .ok()
                })
                .any(|l| *n == 0 || *n == l),
            Command::Find(pattern) => text.to_lowercase().contains(&pattern.to_lowercase()),
        }
    }
    fn render(&self, session: &str, url: &str, page: &Page, rows: &mut Vec<Value>) -> String {
        let digest = Sha256::digest(format!("{url}\n{}", page.text.chars().count()));
        let turn = digest[..5]
            .iter()
            .fold(0u64, |x, n| (x << 8) + u64::from(*n));
        let id = format!("turn{turn}view0");
        remember(session, &id, url);
        let header = format!("{} ({url})\n cite {id}\n", page.title);
        let domain = url.split_once("://").unwrap().1.split('/').next().unwrap();
        let mut row =
            json!({"type":"text_result","domain":domain,"ref_id":id,"title":page.title,"url":url});
        let (body, snippet) = match self {
            Self::Open(n) => (excerpt(&page.text, *n), page.text.as_str().into()),
            Self::Find(pattern) => {
                if page.text.trim().is_empty() {
                    return format!("{header}页面没有可读文本，无法 find。");
                }
                let lower = pattern.to_lowercase();
                let hits: Vec<_> = page
                    .text
                    .lines()
                    .enumerate()
                    .filter(|(_, s)| !lower.is_empty() && s.to_lowercase().contains(&lower))
                    .take(20)
                    .map(|(i, s)| format!("L{i}: {}", s.trim()))
                    .collect();
                if hits.is_empty() {
                    return format!("{header}没有匹配 “{pattern}” 的行。");
                }
                row["match_count"] = hits.len().into();
                let matches = hits.join("\n");
                (format!("匹配 “{pattern}” 的行：\n{matches}"), matches)
            }
        };
        row["snippet"] = snippet
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(400)
            .collect::<String>()
            .into();
        rows.push(row);
        format!("{header}{body}")
    }
}

fn source(session: &str, segment: &str) -> Option<(String, Command)> {
    let (k, raw) = segment
        .split_once("Source:")?
        .1
        .trim_start()
        .split_once('(')?;
    if !matches!(k, "open" | "find") {
        return None;
    }
    let v = serde_json::Deserializer::from_str(raw)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    Some((
        resolve(session, v["ref_id"].as_str()?.trim())?,
        Command::new(k, &v),
    ))
}

pub async fn finish(session: &str, body: &Value, answer: Option<Value>) -> Option<Value> {
    let output = answer
        .as_ref()
        .and_then(|v| v["output"].as_str())
        .unwrap_or_default();
    if let Some(rows) = answer.as_ref().and_then(|v| v["results"].as_array()) {
        remember_many(
            session,
            rows.iter().filter_map(|row| {
                Some((row["ref_id"].as_str()?.trim(), row["url"].as_str()?.trim()))
            }),
        );
    }
    let mut cache = HashMap::new();
    let mut replaced = Vec::new();
    let mut pages = Vec::new();
    let mut rows = Vec::new();
    for key in ["open", "find"] {
        for item in body["commands"][key].as_array().into_iter().flatten() {
            let Some(id) = item["ref_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let cmd = Command::new(key, item);
            let Some(url) = resolve(session, id) else {
                if answer.is_none() {
                    pages.push(format!("引用 {id} 已失效，请改用 URL 重新 {key}。"));
                }
                continue;
            };
            if answer.is_some() && cmd.served(output) {
                continue;
            }
            let page = match cache.entry(url.clone()) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => e.insert(
                    tokio::time::timeout(Duration::from_secs(60), read(&url))
                        .await
                        .ok()
                        .flatten(),
                ),
            };
            pages.push(match page {
                Some(p) => cmd.render(session, &url, p, &mut rows),
                None if key == "open" => format!("打开失败：{url}（目标站点不可用或被策略拒绝）。"),
                None => format!("查找失败：{url}（目标站点不可用）。"),
            });
            replaced.push((url, cmd));
        }
    }
    if super::pages(body) && (answer.is_none() || !replaced.is_empty()) {
        pages.extend(super::unsupported_commands(body).map(|(_, note)| note.to_owned()));
    }
    if pages.is_empty() {
        return answer;
    }
    let sep = format!("\n{}\n", "-".repeat(80));
    let kept = output
        .split(&sep)
        .filter(|s| !source(session, s).is_some_and(|pair| replaced.contains(&pair)))
        .collect::<Vec<_>>()
        .join(&sep);
    if !kept.trim().is_empty() {
        pages.insert(0, kept.trim().into());
    }
    let mut result = answer.unwrap_or_else(|| json!({"encrypted_output":null}));
    result["output"] = pages.join("\n\n").into();
    if let Some(existing) = result["results"].as_array_mut() {
        existing.extend(rows);
    } else {
        result["results"] = rows.into();
    }
    Some(result)
}
