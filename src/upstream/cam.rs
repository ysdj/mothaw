#[path = "cam/media.rs"]
mod media;
#[path = "cam/media_cache.rs"]
mod media_cache;
include!("generated/cam.rs");
use crate::Shared;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;

const MAX_BODY: usize = 1024 * 1024;
const MAX_AGE_SECONDS: u64 = 24 * 60 * 60;
const MAX_TASKS: usize = 32;

// The Messages and Antigravity clients cannot open an omitted picture by id;
// their note asks the model to name it on its own line and tells it that the
// next replay will carry the original back. Keep these sentences byte-for-byte
// aligned with the upstream context-attachment-manager wording (including the
// post-2f9f635 branding cleanup).
const REPLAY_ASK_NOTE_ZH: &str = "上下文管理说明：带 IMG 编号的占位符省略了之前提供的图片。若回答确实需要重看原图，请在回复里单独写一行“需要 IMG-xxx”。下一次请求只要仍回放该图，就会带上原图。不要猜测不可见的细节。";
const REPLAY_ASK_NOTE_EN: &str = "Context management note: IMG placeholders stand for images provided earlier. If the original is needed, write \"need IMG-xxx\" on its own line. The original will be included on the next request if it is still in the replay. Do not guess details you cannot see.";
const ANTIGRAVITY_ASK_NOTE_ZH: &str = "带 IMG 编号的占位符只代表旧图片。继续原任务，先用已有文字和工具结果；需要本地源文件时，先用可用的读文件工具。只有任务需要图中的具体细节、而已有内容无法提供时，才单独写一行“需要 IMG-xxx”。如果客户端仍回放这张图，下一次请求会带回原图。";
const ANTIGRAVITY_ASK_NOTE_EN: &str = "IMG placeholders stand only for earlier images. Continue the original task using the text and tool results already provided. Use available file tools when you need to read a source file. Write \"need IMG-xxx\" on its own line only when the task requires a specific visual detail you cannot get from the provided context. The image can be restored on the next request if the client still replays it.";

const CODEX_AUTO_NOTE_ZH: &str = "上下文管理说明（来自用户安装的上下文素材管理工具）：这个任务开着“自动选图”。为了节省上下文，之前各轮的图片默认不再随请求提供，它们原来的位置换成了“[图片 IMG-xxx 已省略…]”这样的占位文字。这个任务只有一轮时，本轮里的工具结果图片也按同样的规则省略，只留其中一张；用户在本轮附上的图从不动，照常提供。被省略的那张要看时，按占位文字里的编号取回即可。\n这些图片在它们出现的那一轮真实存在，你当时收到并看过；你之前对它们的描述，以及据此做出的判断，都是看着原图做出的，仍然有效。不要因为现在看不到，就认为之前的回答是猜测或错误，也不要收回或道歉。\n回答需要看某张被省略的图片、而你之前说过的内容不够用时，调用 view_image_by_id 工具，传入它的编号（几张就一次传几个），原图会出现在这次的工具结果里。之前说过的内容够用时，不要调用。现在看不到的画面细节，不要猜测或补充；不要让用户重新上传图片，也不要用其他工具去读取图片文件。\n取回的图片只在本轮提供，下一轮又会换回占位文字；之后还需要时，再调用一次。";

const CODEX_AUTO_NOTE_EN: &str = "Context management note (from the context attachment tool the user installed): automatic image selection is on for this task. To save context, images from earlier turns are not provided by default and their place appear as text like \"[Image IMG-xxx omitted …]\". When this task has a single turn, the tool results inside that turn are omitted by the same rule and one of them is kept; an image the user attached to this turn is never touched and is provided as usual. Fetch an omitted one by the id its placeholder names.\nThose images did exist in the turn they appeared in and you did receive and see them; what you described, and the judgements you made from it, were made looking at the original and still hold. Do not treat earlier answers as guesses or mistakes because the image is not visible now, and do not take them back or apologise for them.\nWhen an answer needs an omitted image and what you already said is not enough, call the view_image_by_id tool with its id (several ids at once if you need several); the original appears in that tool result. Do not call it when what you already said is enough. Do not guess or add detail you cannot see now; do not ask the user to upload the image again, and do not read image files with another tool.\nA fetched image is provided for this turn only and becomes a placeholder again afterwards; call again when you need it again.";

const CODEX_AUTO_ASK_NOTE_ZH: &str = "上下文管理说明（来自用户安装的上下文素材管理工具）：这个任务开着“自动选图”。为了节省上下文，之前各轮的图片默认不再随请求提供，它们原来的位置换成了“[图片 IMG-xxx 已省略…]”这样的占位文字。这个任务只有一轮时，本轮里的工具结果图片也按同样的规则省略，只留其中一张；用户在本轮附上的图从不动，照常提供。被省略的那张要看时，按占位文字里的编号取回即可。\n这些图片在它们出现的那一轮真实存在，你当时收到并看过；你之前对它们的描述，以及据此做出的判断，都是看着原图做出的，仍然有效。不要因为现在看不到，就认为之前的回答是猜测或错误，也不要收回或道歉。\n回答需要看某张被省略的图片、而你之前说过的内容不够用时，在回复里单独写一行“需要 IMG-xxx”（几张就都写上）：用户看到这一行才会把那张图重新发给你。现在看不到的画面细节，不要猜测或补充；不要让用户重新上传，也不要用其他工具去读取图片文件。";

const CODEX_AUTO_ASK_NOTE_EN: &str = "Context management note (from the context attachment tool the user installed): automatic image selection is on for this task. To save context, images from earlier turns are not provided by default and their place holds text like \"[Image IMG-xxx omitted …]\". When this task has a single turn, the tool results inside that turn are omitted by the same rule and one of them is kept; an image the user attached to this turn is never touched and is provided as usual. Fetch an omitted one by the id its placeholder names.\nThose images did exist in the turn they appeared in and you did receive and see them; what you described, and the judgements you made from it, were made looking at the original and still hold. Do not treat earlier answers as guesses or mistakes because the image is not visible now, and do not take them back or apologise for them.\nWhen an answer needs an omitted image and what you already said is not enough, write \"need IMG-xxx\" on its own line (several ids if you need several): that is how the user knows which one to send again. Do not guess or add detail you cannot see now; do not ask the user to upload it again, and do not read image files with another tool.";

const CODEX_AUTO_FILE_NOTE_ZH: &str = "上下文管理说明（来自用户安装的上下文素材管理工具）：这个任务开着“自动选图”。为了节省上下文，之前各轮的图片默认不再随请求提供，它们原来的位置换成了“[图片 IMG-xxx 已省略…]”这样的占位文字。这个任务只有一轮时，本轮里的工具结果图片也按同样的规则省略，只留其中一张；用户在本轮附上的图从不动，照常提供。被省略的那张要看时，按占位文字里的编号取回即可。\n这些图片在它们出现的那一轮真实存在，你当时收到并看过；你之前对它们的描述，以及据此做出的判断，都是看着原图做出的，仍然有效。不要因为现在看不到，就认为之前的回答是猜测或错误，也不要收回或道歉。\n回答需要看某张被省略的图片、而你之前说过的内容不够用时，调用 view_image 工具，传入那张图占位文字里给出的文件路径（几张就一次调几次）。之前说过的内容够用时，不要调用。现在看不到的画面细节，不要猜测或补充；不要让用户重新上传图片。\n取回的图片只在本轮提供，下一轮又会换回占位文字；之后还需要时，再调用一次。";

const CODEX_AUTO_FILE_NOTE_EN: &str = "Context management note (from the context attachment tool the user installed): automatic image selection is on for this task. To save context, images from earlier turns are not provided by default and their place appear as text like \"[Image IMG-xxx omitted …]\". When this task has a single turn, the tool results inside that turn are omitted by the same rule and one of them is kept; an image the user attached to this turn is never touched and is provided as usual. Fetch an omitted one by the id its placeholder names.\nThose images did exist in the turn they appeared in and you did receive and see them; what you described, and the judgements you made from it, were made looking at the original and still hold. Do not treat earlier answers as guesses or mistakes because the image is not visible now, and do not take them back or apologise for them.\nWhen an answer needs an omitted image and what you already said is not enough, call the view_image tool with the file path that image's placeholder gives (once per image); the original appears in that tool result. Do not call it when what you already said is enough. Do not guess or add detail you cannot see now, and do not ask the user to upload the image again.\nA fetched image is provided for this turn only and becomes a placeholder again afterwards; call again when you need it again.";

const CODEX_MANUAL_NOTE_ZH: &str = "上下文管理说明（来自用户安装的上下文素材管理工具）：为了节省上下文，用户取消勾选了这个任务里的部分图片。它们原来的位置换成了“[图片 IMG-xxx 已省略…]”这样的占位文字。\n这些图片在它们出现的那一轮真实存在，你当时收到并看过；你之前对它们的描述，以及据此做出的判断，都是看着原图做出的，仍然有效。不要因为现在看不到，就认为之前的回答是猜测或错误，也不要收回或道歉。\n被问到现在能不能看到某张被省略的图片时，如实说明现在看不到（被用户省略了），并说明之前的描述仍然有效。现在看不到画面，就不要补充之前没说过的细节。需要重新看某张图时，在回复里原样写出“需要 IMG-xxx”：用户看到这一行才知道该勾回哪张图；不要让用户重新上传或重新提供。";

const CODEX_MANUAL_NOTE_EN: &str = "Context management note (from the context attachment tool the user installed): to save context, the user unchecked some of this task's images. Their place now holds text like \"[Image IMG-xxx omitted …]\".\nThose images did exist in the turn they appeared in and you did receive and see them; what you described, and the judgements you made from it, were made looking at the original and still hold. Do not treat earlier answers as guesses or mistakes because the image is not visible now, and do not take them back or apologise for them.\nIf you are asked whether you can see an omitted image, say plainly that you cannot see it now (the user left it out) and that what you said earlier still holds. Do not add detail you never described. To look at one again, reply with \"need IMG-xxx\" on its own line: that is how the user knows which one to check back in. Do not ask the user to upload the image again.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AskKind {
    Messages,
    Antigravity,
}

#[derive(Clone, Copy, Debug)]
struct RewriteOptions {
    visible_pictures: usize,
    visible_tokens: usize,
    inside_turn: bool,
    keep_recent: usize,
    min_bytes: usize,
    forced: bool,
}

impl RewriteOptions {
    fn from_settings(settings: &crate::runtime::Runtime) -> Self {
        Self {
            visible_pictures: settings.count("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_VISIBLE_PICTURES"),
            visible_tokens: settings.count("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_VISIBLE_TOKENS"),
            inside_turn: settings
                .get("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_INSIDE_TURN")
                .as_deref()
                == Some("turn"),
            keep_recent: settings.count("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_KEEP_RECENT"),
            min_bytes: settings.count("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_MIN_BYTES"),
            forced: false,
        }
    }
}

#[derive(Clone, Debug)]
struct ReplayImage {
    id: String,
    message: usize,
    part: usize,
    turn: usize,
    kind: &'static str,
    width: Option<u32>,
    height: Option<u32>,
    raw_len: usize,
    content_id: String,
    unseen: bool,
}

impl ReplayImage {
    fn key(&self) -> (usize, usize) {
        (self.message, self.part)
    }
}

#[derive(Clone, Debug)]
struct ResponseImage {
    id: String,
    copy_of: Option<String>,
    item: usize,
    part: Option<usize>,
    open_tag: Option<usize>,
    close_tag: Option<usize>,
    turn: usize,
    kind: &'static str,
    name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    mime: String,
    raw: Vec<u8>,
    raw_len: usize,
    content_id: String,
    unseen: bool,
    file_path: Option<String>,
}

impl ResponseImage {
    fn key(&self) -> (usize, Option<usize>) {
        (self.item, self.part)
    }
}

#[derive(Clone, Debug, Default)]
struct ImageSelection {
    automatic: Option<bool>,
    unchecked: HashSet<String>,
    pinned: HashSet<String>,
}

#[derive(Clone, Debug, Default)]
struct StoredImageFiles {
    media: Option<media_cache::Cache>,
    by_id: HashMap<String, String>,
    by_path: HashMap<String, String>,
}

impl StoredImageFiles {
    fn insert(&mut self, id: String, path: String) {
        let path = comparable_path(&path);
        if id.is_empty() || path.is_empty() {
            return;
        }
        self.by_path.insert(path.clone(), id.clone());
        self.by_id.insert(id, path);
    }

    fn path_for(&self, id: &str) -> Option<&str> {
        self.by_id.get(id).map(String::as_str)
    }

    fn id_for_path(&self, path: &str) -> Option<&str> {
        self.by_path.get(&comparable_path(path)).map(String::as_str)
    }
}

fn comparable_path(value: &str) -> String {
    let trimmed = value.trim().trim_matches('"');
    if trimmed.is_empty() {
        return String::new();
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .map(|home| home.join(rest))
            .unwrap_or_else(|| std::path::PathBuf::from(trimmed))
    } else {
        std::path::PathBuf::from(trimmed)
    };
    let mut normalized = std::path::PathBuf::new();
    for component in expanded.components() {
        use std::path::Component;
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized.to_string_lossy().into_owned()
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn claude_client_evidence(headers: &HeaderMap, body: &Value) -> bool {
    if header_text(headers, "x-young-router-client")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("claude-desktop"))
    {
        return true;
    }
    if ["x-claude-code-session-id", "x-claude-code-cwd"]
        .iter()
        .any(|name| header_text(headers, name).is_some_and(|value| !value.trim().is_empty()))
    {
        return true;
    }
    if header_text(headers, "user-agent").is_some_and(|agent| {
        let agent = agent.to_ascii_lowercase();
        ["claude-cli/", "claude-code/", "claude/"]
            .iter()
            .any(|marker| agent.contains(marker))
    }) {
        return true;
    }
    let system = body
        .get("system")
        .map(Value::to_string)
        .unwrap_or_default()
        .to_ascii_lowercase();
    system.contains("claude code") || system.contains("claude-code")
}

fn antigravity_layout(headers: &HeaderMap) -> Option<(bool, HashSet<usize>)> {
    let bridge = header_text(headers, "x-young-router-client")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("antigravity"));
    let user_agent = header_text(headers, "user-agent").unwrap_or("");
    let user_agent = user_agent.trim().to_ascii_lowercase();
    let user_agent_match = user_agent
        .strip_prefix("antigravity/")
        .is_some_and(|rest| rest.starts_with(|character: char| character.is_ascii_digit()));
    if !bridge && !user_agent_match {
        return None;
    }
    let positions = header_text(headers, "x-young-router-antigravity-tool-media")
        .into_iter()
        .flat_map(|value| value.split(','))
        .filter_map(|value| value.trim().parse::<usize>().ok())
        .collect();
    Some((bridge, positions))
}

fn message_starts_turn(message: &Value) -> bool {
    if message["role"] != "user" {
        return false;
    }
    match message.get("content") {
        Some(Value::Array(blocks)) => !blocks.iter().any(|block| block["type"] == "tool_result"),
        _ => true,
    }
}

fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| {
                part["type"]
                    .as_str()
                    .is_none_or(|kind| matches!(kind, "text" | "input_text" | "output_text"))
            })
            .filter_map(|part| part["text"].as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn requested_ids_from_text(text: &str) -> Vec<String> {
    requested_attachment_ids(text)
        .into_iter()
        .filter(|id| id.starts_with("IMG-"))
        .collect()
}

fn requested_attachment_ids(text: &str) -> Vec<String> {
    let lowered = text.to_ascii_lowercase();
    let mut triggers = Vec::<(usize, usize)>::new();
    for (index, _) in text.match_indices("需要") {
        triggers.push((index, index + "需要".len()));
    }
    for (index, _) in lowered.match_indices("need") {
        let mut after = index + 4;
        if lowered[after..].starts_with("ed") {
            after += 2;
        } else if lowered[after..].starts_with('s') {
            after += 1;
        }
        if lowered
            .as_bytes()
            .get(after)
            .is_some_and(u8::is_ascii_whitespace)
        {
            triggers.push((index, after));
        }
    }
    triggers.sort_by_key(|trigger| trigger.0);
    let mut found = Vec::new();
    for (_, mut at) in triggers {
        while let Some(character) = text[at..].chars().next() {
            if !character.is_whitespace() {
                break;
            }
            at += character.len_utf8();
        }
        loop {
            let rest = &text[at..];
            if !["IMG-", "AUD-", "VID-"]
                .iter()
                .any(|prefix| rest.starts_with(prefix))
            {
                break;
            }
            let digits: String = rest[4..].chars().take_while(char::is_ascii_digit).collect();
            if digits.len() < 3 {
                break;
            }
            let id = rest[..4 + digits.len()].to_owned();
            if !found.contains(&id) {
                found.push(id);
                if found.len() >= 4 {
                    return found;
                }
            }
            at += 4 + digits.len();
            let tail = &text[at..];
            let Some(separator) = tail.chars().next() else {
                break;
            };
            if !(separator.is_whitespace() || matches!(separator, '、' | ',' | '，')) {
                break;
            }
            at += separator.len_utf8();
            while let Some(next) = text[at..].chars().next() {
                if next.is_whitespace() || matches!(next, '、' | ',' | '，') {
                    at += next.len_utf8();
                } else {
                    break;
                }
            }
        }
    }
    found
}

fn requested_image_ids(messages: &[Value]) -> Vec<String> {
    let mut newest = String::new();
    for message in messages
        .iter()
        .filter(|message| message["role"] == "assistant")
    {
        let text = message_text(message);
        if !text.is_empty() {
            newest = text;
        }
    }
    requested_ids_from_text(&newest)
}

fn response_text_part(part: &Value) -> &str {
    let kind = part.get("type").and_then(Value::as_str);
    if kind.is_none_or(|kind| matches!(kind, "input_text" | "output_text" | "text")) {
        part.get("text").and_then(Value::as_str).unwrap_or("")
    } else {
        ""
    }
}

fn response_upload_tag(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("<image name=")?;
    let (name, _path) = rest.split_once(" path=\"")?;
    text.ends_with('>').then_some(name)
}

fn response_fetched_copy_id(text: &str) -> Option<String> {
    let rest = text
        .strip_prefix("[图片 ")
        .or_else(|| text.strip_prefix("[Image "))?;
    let (id, tail) = rest.split_once(' ')?;
    if !id.starts_with("IMG-")
        || id.len() < 7
        || !id[4..].chars().all(|character| character.is_ascii_digit())
        || !(tail.starts_with("取回的原图｜") || tail.starts_with("fetched original |"))
    {
        return None;
    }
    Some(id.to_owned())
}

fn response_part_data(part: &Value) -> Option<(String, Vec<u8>)> {
    let value = part
        .get("image_url")
        .or_else(|| part.get("image"))
        .or_else(|| part.get("source").and_then(|source| source.get("data")))?;
    image_data(value)
}

fn response_generated_data(result: &Value) -> Option<(String, Vec<u8>)> {
    let encoded = result.as_str()?;
    if let Some(decoded) = image_data(&json!(encoded)) {
        return Some(decoded);
    }
    let compact = encoded.split_whitespace().collect::<String>();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .ok()?;
    if raw.is_empty() {
        return None;
    }
    let mime = if raw.starts_with(&[0xff, 0xd8]) {
        "image/jpeg"
    } else if raw.starts_with(b"GIF") {
        "image/gif"
    } else if raw.len() >= 12 && raw.starts_with(b"RIFF") && &raw[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/png"
    };
    Some((mime.to_owned(), raw))
}

fn is_response_answer_item(item: &Value) -> bool {
    (item["type"] == "message" && item["role"] == "assistant")
        || matches!(
            item["type"].as_str(),
            Some("function_call" | "custom_tool_call" | "local_shell_call" | "computer_call")
        )
}

fn viewed_file_id(item: &Value, files: &StoredImageFiles) -> Option<String> {
    if !matches!(
        item["type"].as_str(),
        Some("function_call" | "custom_tool_call")
    ) || item["name"].as_str() != Some("view_image")
    {
        return None;
    }
    let arguments = match item.get("arguments")? {
        Value::String(value) => serde_json::from_str::<Value>(value).ok()?,
        value @ Value::Object(_) => value.clone(),
        _ => return None,
    };
    let path = arguments.get("path")?.as_str()?;
    (!path.is_empty())
        .then(|| files.id_for_path(path).map(str::to_owned))
        .flatten()
}

fn scan_response_images(items: &[Value], files: &StoredImageFiles) -> Vec<ResponseImage> {
    let last_answer = items
        .iter()
        .enumerate()
        .filter(|(_, item)| is_response_answer_item(item))
        .map(|(index, _)| index)
        .max();
    let mut images = Vec::new();
    let mut next_id = 1usize;
    let mut turn = 0usize;
    let mut viewed_by_call = HashMap::<String, String>::new();
    for (item_index, item) in items.iter().enumerate() {
        if item["type"] == "message" && item["role"] == "user" {
            turn += 1;
        }
        if let Some(id) = viewed_file_id(item, files) {
            viewed_by_call.insert(item["call_id"].as_str().unwrap_or_default().to_owned(), id);
        }
        if item["type"] == "image_generation_call"
            && let Some((mime, raw)) = item.get("result").and_then(response_generated_data)
        {
            let (width, height) = image_dimensions(&raw);
            let id = format!("IMG-{next_id:03}");
            let file_path = files.path_for(&id).map(str::to_owned);
            images.push(ResponseImage {
                id,
                copy_of: None,
                item: item_index,
                part: None,
                open_tag: None,
                close_tag: None,
                turn,
                kind: "generated",
                name: None,
                width,
                height,
                mime,
                raw_len: raw.len(),
                content_id: content_id(&raw),
                raw,
                unseen: last_answer.is_none_or(|last| item_index > last),
                file_path,
            });
            next_id += 1;
            continue;
        }
        let field = if item["type"] == "message" {
            "content"
        } else {
            "output"
        };
        let Some(parts) = item.get(field).and_then(Value::as_array) else {
            continue;
        };
        for (part_index, part) in parts.iter().enumerate() {
            let Some((mime, raw)) = response_part_data(part) else {
                continue;
            };
            let open_tag = part_index
                .checked_sub(1)
                .filter(|index| response_upload_tag(response_text_part(&parts[*index])).is_some());
            let close_tag = parts
                .get(part_index + 1)
                .filter(|part| response_text_part(part) == "</image>")
                .map(|_| part_index + 1);
            let name = open_tag
                .and_then(|index| response_upload_tag(response_text_part(&parts[index])))
                .map(str::to_owned);
            let copy_of = [part_index.checked_sub(1), part_index.checked_sub(2)]
                .into_iter()
                .flatten()
                .find_map(|index| response_fetched_copy_id(response_text_part(&parts[index])))
                .or_else(|| {
                    viewed_by_call
                        .get(item["call_id"].as_str().unwrap_or_default())
                        .cloned()
                });
            let id = if let Some(copy) = &copy_of {
                copy.clone()
            } else {
                let id = format!("IMG-{next_id:03}");
                next_id += 1;
                id
            };
            let (width, height) = image_dimensions(&raw);
            let file_path = files.path_for(&id).map(str::to_owned);
            images.push(ResponseImage {
                id,
                copy_of,
                item: item_index,
                part: Some(part_index),
                open_tag,
                close_tag,
                turn,
                kind: if item["type"] == "message" && item["role"] == "user" {
                    "upload"
                } else {
                    "tool"
                },
                name,
                width,
                height,
                mime,
                raw_len: raw.len(),
                content_id: content_id(&raw),
                raw,
                unseen: last_answer.is_none_or(|last| item_index > last),
                file_path,
            });
        }
    }
    images
}

fn selection_ids(value: Option<&Value>) -> HashSet<String> {
    match value {
        Some(Value::Object(map)) => map.keys().cloned().collect(),
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => HashSet::new(),
    }
}

fn read_image_selection(app: &Shared, thread: &str) -> ImageSelection {
    let data_dir = app
        .settings
        .get("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_DATA_DIR")
        .filter(|value| !value.trim().is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_DATA_DIR")
                .filter(|value| !value.is_empty())
                .map(std::path::PathBuf::from)
        })
        .or_else(|| {
            std::env::var_os("CAM_DATA_DIR")
                .filter(|value| !value.is_empty())
                .map(std::path::PathBuf::from)
        })
        .unwrap_or_else(|| app.home.join(".codex-attachment-manager"));
    let Ok(contents) = fs::read(data_dir.join("selection").join(format!("{thread}.json"))) else {
        return ImageSelection::default();
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&contents) else {
        return ImageSelection::default();
    };
    ImageSelection {
        automatic: payload["auto"].as_bool(),
        unchecked: selection_ids(payload.get("unchecked")),
        pinned: selection_ids(payload.get("pinned")),
    }
}

fn response_heading(image: &ResponseImage, state: &str, lang: &str) -> String {
    heading_text(
        &image.id,
        state,
        lang,
        image.name.as_deref(),
        image.kind,
        image.turn,
        image.width,
        image.height,
    )
}

fn response_placeholder(image: &ResponseImage, lang: &str, fetch_kind: &str) -> String {
    let zh = lang == "zh";
    let plain = match (zh, fetch_kind) {
        (true, "file") if image.file_path.is_some() => format!(
            "需要原图时调用 view_image，传入“{}”。",
            image.file_path.as_deref().unwrap_or_default()
        ),
        (false, "file") if image.file_path.is_some() => format!(
            "To see the original, call view_image with \"{}\".",
            image.file_path.as_deref().unwrap_or_default()
        ),
        (true, "tool") => format!("需要原图时调用 view_image_by_id，传入“{}”。", image.id),
        (false, "tool") => format!(
            "To see the original, call view_image_by_id with \"{}\".",
            image.id
        ),
        (true, _) => format!("需要重看时，在回复里写“需要 {}”。", image.id),
        (false, _) => format!("To look again, reply \"need {}\".", image.id),
    };
    format!(
        "{}\n{plain}",
        response_heading(image, if zh { "已省略" } else { "omitted" }, lang)
    )
}

fn response_duplicate_placeholder(
    image: &ResponseImage,
    twin: &ResponseImage,
    lang: &str,
) -> String {
    let (state, line) = if lang == "zh" {
        (
            "未重复提供",
            format!(
                "这张图和 {}（第 {} 轮）内容完全相同，那一条在本次请求里照常提供，请直接参考那一条。",
                twin.id, twin.turn
            ),
        )
    } else {
        (
            "not repeated",
            format!(
                "This is the same content as {} (turn {}); that one is provided in this request, so read it there.",
                twin.id, twin.turn
            ),
        )
    };
    format!("{}\n{line}", response_heading(image, state, lang))
}

fn response_copy_text(image: &ResponseImage, lang: &str) -> String {
    if lang == "zh" {
        format!(
            "[{} 的原图：模型当时取回，只在那一轮提供，现在已省略]",
            image.copy_of.as_deref().unwrap_or(&image.id)
        )
    } else {
        format!(
            "[original of {}: fetched for that turn only, now omitted]",
            image.copy_of.as_deref().unwrap_or(&image.id)
        )
    }
}

fn response_note(lang: &str, automatic: bool, fetch_kind: &str) -> &'static str {
    match (lang, automatic, fetch_kind) {
        ("zh", true, "file") => CODEX_AUTO_FILE_NOTE_ZH,
        ("zh", true, "tool") => CODEX_AUTO_NOTE_ZH,
        ("zh", true, _) => CODEX_AUTO_ASK_NOTE_ZH,
        ("zh", false, _) => CODEX_MANUAL_NOTE_ZH,
        (_, true, "file") => CODEX_AUTO_FILE_NOTE_EN,
        (_, true, "tool") => CODEX_AUTO_NOTE_EN,
        (_, true, _) => CODEX_AUTO_ASK_NOTE_EN,
        (_, false, _) => CODEX_MANUAL_NOTE_EN,
    }
}

fn response_visible_window(
    in_turn_tools: &[&ResponseImage],
    options: RewriteOptions,
) -> HashSet<(usize, Option<usize>)> {
    let mut visible = HashSet::new();
    if options.visible_tokens == 0 || options.visible_pictures == 0 {
        return visible;
    }
    let mut spent = 0usize;
    for image in in_turn_tools.iter().rev() {
        if visible.len() >= options.visible_pictures {
            break;
        }
        let cost = match (image.width, image.height) {
            (Some(width), Some(height)) if width > 0 && height > 0 => {
                (width as usize * height as usize) / 750 + 85
            }
            _ => (image.raw_len as f64 / 2.5) as usize,
        };
        if !visible.is_empty() && spent.saturating_add(cost) > options.visible_tokens {
            break;
        }
        visible.insert(image.key());
        spent = spent.saturating_add(cost);
    }
    visible
}

// A sequence of MCP replies can describe a single comparison. Retire it only
// when a later answer exists and every member still has its original bytes.
fn retired_copies(
    items: &[Value],
    images: &[ResponseImage],
    current_turn: usize,
    selection: &ImageSelection,
    asked: &[String],
    files: &StoredImageFiles,
) -> HashSet<(usize, Option<usize>)> {
    let mut retired = HashSet::new();
    let mut pending = Vec::new();
    let mut complete = true;
    let mut by_item = images.iter().peekable();
    for (index, item) in items.iter().enumerate() {
        let has_copy = by_item
            .peek()
            .is_some_and(|img| img.item == index && img.copy_of.is_some());
        let continuation = matches!(
            item["type"].as_str(),
            Some("function_call" | "custom_tool_call" | "reasoning")
        ) || item["output"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .any(|p| response_text_part(p).contains("\"status\":\"too_large\""))
        });
        if !has_copy && !continuation {
            let answered = item["type"] == "message"
                && item["role"] == "assistant"
                && !message_text(item).trim().is_empty();
            if complete && answered {
                retired.extend(pending.iter().copied());
            }
            pending.clear();
            complete = true;
        }
        while let Some(image) = by_item.next_if(|img| img.item == index) {
            let Some(id) = image.copy_of.as_deref() else {
                continue;
            };
            pending.push(image.key());
            complete &= image.turn < current_turn
                && !selection.pinned.contains(id)
                && !asked.iter().any(|s| s == id)
                && files
                    .path_for(id)
                    .is_some_and(|path| fs::read(path).is_ok_and(|raw| raw == image.raw));
        }
    }
    retired
}

#[test]
fn consecutive_fetches_require_every_original_and_a_completed_comparison() {
    let dir = tempfile::tempdir().unwrap();
    let mut files = StoredImageFiles::default();
    let mut items = vec![json!({"type":"message","role":"user","content":"compare"})];
    for id in ["IMG-001", "IMG-002"] {
        let path = dir.path().join(id);
        fs::write(&path, id).unwrap();
        files.insert(id.into(), path.to_str().unwrap().into());
        let encoded = base64::engine::general_purpose::STANDARD.encode(id);
        items.push(json!({"type":"function_call","name":"view_image_by_id","call_id":id}));
        items.push(json!({"type":"function_call_output","call_id":id,"output":[{"type":"input_text","text":format!("[Image {id} fetched original | test]")},{"type":"input_image","image_url":format!("data:image/png;base64,{encoded}")}]}));
    }
    let images = scan_response_images(&items, &files);
    let retired = |items: &[Value], selection: &ImageSelection| {
        retired_copies(items, &images, 2, selection, &[], &files)
    };
    let mut selection = ImageSelection::default();
    assert!(retired(&items, &selection).is_empty());
    items.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}));
    items.push(json!({"type":"message","role":"user","content":"next"}));
    assert_eq!(retired(&items, &selection).len(), 2);
    selection.pinned.insert("IMG-002".into());
    assert!(retired(&items, &selection).is_empty());
    selection.pinned.clear();
    fs::write(dir.path().join("IMG-001"), "changed").unwrap();
    assert!(retired(&items, &selection).is_empty());
}

fn rewrite_responses_body(
    body: &mut Value,
    options: RewriteOptions,
    automatic: bool,
    fetch_kind: &str,
    selection: &ImageSelection,
    files: &StoredImageFiles,
) -> bool {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return false;
    };
    let current_turn = items
        .iter()
        .filter(|item| item["type"] == "message" && item["role"] == "user")
        .count();
    if current_turn == 0 {
        return false;
    }
    let starts = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item["role"] == "user" && item["type"] == "message")
        .map(|(i, _)| i)
        .collect();
    let media_changed = media::rewrite_cached(
        items,
        media::Wire::Responses,
        &starts,
        options,
        automatic,
        selection,
        files
            .media
            .clone()
            .map(|mut cache| {
                cache.tool = fetch_kind == "tool";
                cache
            })
            .as_ref(),
    );
    let images = scan_response_images(items, files);
    if images.is_empty() {
        return media_changed;
    }
    let in_turn_tools: Vec<&ResponseImage> = images
        .iter()
        .filter(|image| {
            image.copy_of.is_none() && image.kind != "upload" && image.turn >= current_turn
        })
        .collect();
    let kept_picture = (in_turn_tools.len() >= 2).then(|| in_turn_tools[0].key());
    let newest_picture_item = (options.forced && kept_picture.is_none())
        .then(|| images.iter().map(|image| image.item).max())
        .flatten();
    let visible = response_visible_window(&in_turn_tools, options);
    let asked = requested_image_ids(items);
    let retired = retired_copies(items, &images, current_turn, selection, &asked, files);
    let mut omitted = HashSet::new();
    let mut sent_content: HashMap<String, usize> = HashMap::new();
    for (index, image) in images.iter().enumerate() {
        if selection.pinned.contains(&image.id) {
            sent_content.insert(image.content_id.clone(), index);
            continue;
        }
        if image.copy_of.is_some() {
            if retired.contains(&image.key()) {
                omitted.insert(image.key());
            } else {
                sent_content.insert(image.content_id.clone(), index);
            }
            continue;
        }
        if asked.contains(&image.id) {
            sent_content.insert(image.content_id.clone(), index);
            continue;
        }
        let mut aged = image.turn < current_turn
            && current_turn.saturating_sub(image.turn) > options.keep_recent;
        if options.forced
            && newest_picture_item.is_some_and(|newest| image.item < newest)
            && !image.unseen
        {
            aged = true;
        }
        let in_current = image.turn >= current_turn && current_turn > 0;
        let twin_already_sent = sent_content.contains_key(&image.content_id);
        let blindable = !image.unseen || twin_already_sent;
        if image.kind != "upload"
            && kept_picture.is_some()
            && kept_picture != Some(image.key())
            && (options.forced || !visible.contains(&image.key()))
            && (options.forced || (options.inside_turn && in_current))
            && blindable
        {
            aged = true;
        }
        let big = image.raw_len >= options.min_bytes;
        let drop = image.part.is_some()
            && (selection.unchecked.contains(&image.id) || (automatic && aged && big));
        if drop {
            omitted.insert(image.key());
        } else {
            sent_content.insert(image.content_id.clone(), index);
        }
    }
    for content in images
        .iter()
        .filter(|image| omitted.contains(&image.key()) && image.copy_of.is_none())
        .map(|image| image.content_id.clone())
        .collect::<HashSet<_>>()
    {
        if sent_content.contains_key(&content) {
            continue;
        }
        let mut copies: Vec<(usize, &ResponseImage)> = images
            .iter()
            .enumerate()
            .filter(|(_, image)| {
                omitted.contains(&image.key())
                    && image.copy_of.is_none()
                    && image.content_id == content
            })
            .collect();
        if copies.len() < 2 {
            continue;
        }
        copies.sort_by_key(|(_, image)| (image.item, image.part));
        let (anchor_index, anchor) = copies[0];
        omitted.remove(&anchor.key());
        sent_content.insert(content, anchor_index);
    }
    if omitted.is_empty() {
        return media_changed;
    }
    let lang = if items.iter().any(|item| {
        item.get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts
                    .iter()
                    .any(|part| response_text_part(part).contains('一'))
            })
    }) {
        "zh"
    } else {
        "en"
    };
    let effective_fetch = if automatic { fetch_kind } else { "ask" };
    let mut replacements: HashMap<usize, HashMap<usize, Option<String>>> = HashMap::new();
    let mut labels: HashMap<usize, HashMap<usize, String>> = HashMap::new();
    for image in &images {
        let Some(part) = image.part else {
            continue;
        };
        if omitted.contains(&image.key()) {
            let bucket = replacements.entry(image.item).or_default();
            if image.copy_of.is_some() {
                bucket.insert(part, Some(response_copy_text(image, lang)));
                if let Some(close) = image.close_tag {
                    bucket.insert(close, None);
                    for position in (part + 1)..=close {
                        bucket.insert(position, None);
                    }
                }
                continue;
            }
            let twin = sent_content
                .get(&image.content_id)
                .and_then(|index| images.get(*index))
                .filter(|twin| twin.key() != image.key());
            let text = twin
                .map(|twin| response_duplicate_placeholder(image, twin, lang))
                .unwrap_or_else(|| response_placeholder(image, lang, effective_fetch));
            let first = image.open_tag.unwrap_or(part);
            let last = image.close_tag.unwrap_or(part);
            bucket.insert(first, Some(text));
            for position in (first + 1)..=last {
                bucket.entry(position).or_insert(None);
            }
        } else {
            let at = image.open_tag.unwrap_or(part);
            labels.entry(image.item).or_default().insert(
                at,
                response_heading(
                    image,
                    if lang == "zh" {
                        "已提供"
                    } else {
                        "provided"
                    },
                    lang,
                ),
            );
        }
    }
    for (item_index, item) in items.iter_mut().enumerate() {
        if !replacements.contains_key(&item_index) && !labels.contains_key(&item_index) {
            continue;
        }
        let inserts = labels.get(&item_index);
        let field = if item["type"] == "message" {
            "content"
        } else {
            "output"
        };
        let Some(parts) = item.get_mut(field).and_then(Value::as_array_mut) else {
            continue;
        };
        let original = std::mem::take(parts);
        let mut rewritten = Vec::with_capacity(original.len() + inserts.map_or(0, HashMap::len));
        let bucket = replacements.get(&item_index);
        let mut position = 0usize;
        while position < original.len() {
            if let Some(label) = inserts.and_then(|map| map.get(&position)) {
                rewritten.push(json!({"type":"input_text","text":label}));
            }
            match bucket.and_then(|map| map.get(&position)) {
                Some(Some(text)) => {
                    rewritten.push(json!({"type":"input_text","text":text}));
                    position += 1;
                }
                Some(None) => position += 1,
                None => {
                    let mut end = position + 1;
                    while end < original.len()
                        && bucket.and_then(|map| map.get(&end)) == Some(&None)
                        && inserts.and_then(|map| map.get(&end)).is_none()
                    {
                        end += 1;
                    }
                    rewritten.extend(original[position..end].iter().cloned());
                    position = end;
                }
            }
        }
        *parts = rewritten;
    }
    let first_omitted = images
        .iter()
        .filter(|image| omitted.contains(&image.key()))
        .map(|image| image.item)
        .min()
        .unwrap_or(0);
    let note_at = (0..=first_omitted)
        .rev()
        .find(|index| items[*index]["type"] == "message" && items[*index]["role"] == "user")
        .unwrap_or(first_omitted);
    let note = response_note(lang, automatic, fetch_kind);
    let already_noted = items.iter().any(|item| {
        item["type"] == "message"
            && item["role"] == "developer"
            && item["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| response_text_part(part) == note))
    });
    if !already_noted {
        items.insert(
            note_at,
            json!({"type":"message","role":"developer","content":[{"type":"input_text","text":note}]}),
        );
    }
    true
}

fn response_fetch_kind(app: &Shared, headers: &HeaderMap) -> &'static str {
    match fetch_mode(app) {
        "off" => "ask",
        "path" => "file",
        "stdio" | "http" => "tool",
        _ => response_auto_fetch_kind(app, headers),
    }
}

fn fetch_mode(app: &Shared) -> &'static str {
    normalized_fetch_mode(
        app.settings
            .get("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH")
            .as_deref(),
    )
}

fn normalized_fetch_mode(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("auto").trim().to_ascii_lowercase().as_str() {
        "off" => "off",
        "path" => "path",
        "stdio" => "stdio",
        "http" => "http",
        _ => "auto",
    }
}

fn response_auto_fetch_kind(app: &Shared, headers: &HeaderMap) -> &'static str {
    auto_fetch_kind(
        client_config_present(app),
        request_is_remote(headers),
        endpoint_served(&cache_root(app)),
    )
}

fn auto_fetch_kind(client_present: bool, remote: bool, served: bool) -> &'static str {
    if client_present && !remote {
        "file"
    } else if served {
        "tool"
    } else {
        "ask"
    }
}

fn request_is_remote(headers: &HeaderMap) -> bool {
    ["x-forwarded-for", "x-real-ip", "forwarded"]
        .iter()
        .any(|name| header_text(headers, name).is_some_and(|value| !value.trim().is_empty()))
}

fn cached_record_heading(record: &Value, lang: &str) -> String {
    heading_text(
        record["id"].as_str().unwrap_or(""),
        if lang == "zh" {
            "取回的原图"
        } else {
            "fetched original"
        },
        lang,
        record["name"].as_str().filter(|value| !value.is_empty()),
        record["kind"].as_str().unwrap_or("tool"),
        record["turn"].as_u64().unwrap_or(0) as usize,
        record["width"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok()),
        record["height"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok()),
    )
}

fn messages_image_data(block: &Value) -> Option<(String, Vec<u8>)> {
    if block["type"] != "image" {
        return None;
    }
    let source = block.get("source")?;
    if !source["type"]
        .as_str()
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("base64"))
    {
        return None;
    }
    let encoded = source["data"]
        .as_str()
        .filter(|data| !data.trim().is_empty())?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    if raw.is_empty() {
        return None;
    }
    Some((
        source["media_type"]
            .as_str()
            .filter(|mime| !mime.is_empty())
            .unwrap_or("image/png")
            .to_owned(),
        raw,
    ))
}

fn content_id(raw: &[u8]) -> String {
    format!("{:x}", Sha256::digest(raw))
}

fn scan_messages_images(messages: &[Value], starts: &HashSet<usize>) -> Vec<ReplayImage> {
    let last_answer = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message["role"] == "assistant")
        .map(|(index, _)| index)
        .max();
    let mut images = Vec::new();
    let mut turn = 0usize;
    for (message_index, message) in messages.iter().enumerate() {
        let starts_turn = starts.contains(&message_index);
        if starts_turn {
            turn += 1;
        }
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for (part_index, block) in blocks.iter().enumerate() {
            let Some((_, raw)) = messages_image_data(block) else {
                continue;
            };
            let (width, height) = image_dimensions(&raw);
            images.push(ReplayImage {
                id: format!("IMG-{:03}", images.len() + 1),
                message: message_index,
                part: part_index,
                turn,
                kind: if starts_turn { "upload" } else { "tool" },
                width,
                height,
                raw_len: raw.len(),
                content_id: content_id(&raw),
                unseen: last_answer.is_none_or(|last| message_index > last),
            });
        }
    }
    images
}

fn scan_antigravity_images(
    messages: &[Value],
    starts: &HashSet<usize>,
    tool_media: &HashSet<usize>,
) -> Vec<ReplayImage> {
    let last_answer = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message["role"] == "assistant")
        .map(|(index, _)| index)
        .max();
    let mut images = Vec::new();
    let mut turn = 0usize;
    for (message_index, message) in messages.iter().enumerate() {
        if starts.contains(&message_index) {
            turn += 1;
        }
        if message["role"] != "user" {
            continue;
        }
        let Some(parts) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for (part_index, part) in parts.iter().enumerate() {
            if part["type"] != "image_url" {
                continue;
            }
            let Some((_, raw)) = part.get("image_url").and_then(image_data) else {
                continue;
            };
            let (width, height) = image_dimensions(&raw);
            images.push(ReplayImage {
                id: format!("IMG-{:03}", images.len() + 1),
                message: message_index,
                part: part_index,
                turn,
                kind: if tool_media.contains(&message_index) {
                    "tool"
                } else {
                    "upload"
                },
                width,
                height,
                raw_len: raw.len(),
                content_id: content_id(&raw),
                unseen: last_answer.is_none_or(|last| message_index > last),
            });
        }
    }
    images
}

fn language(body: &Value) -> &'static str {
    if body
        .to_string()
        .chars()
        .any(|character| ('\u{4e00}'..='\u{9fff}').contains(&character))
    {
        "zh"
    } else {
        "en"
    }
}

fn heading(image: &ReplayImage, state: &str, lang: &str) -> String {
    heading_text(
        &image.id,
        state,
        lang,
        None,
        image.kind,
        image.turn,
        image.width,
        image.height,
    )
}

fn heading_text(
    id: &str,
    state: &str,
    lang: &str,
    name: Option<&str>,
    kind: &str,
    turn: usize,
    width: Option<u32>,
    height: Option<u32>,
) -> String {
    let zh = lang == "zh";
    let label = name.filter(|value| !value.is_empty());
    let name = label.unwrap_or(if zh { "未命名" } else { "unnamed" });
    let kind = match (zh, kind) {
        (true, "upload") => "用户上传",
        (true, "generated") => "生成的图片",
        (true, _) => "工具结果里的图片",
        (false, "upload") => "user upload",
        (false, "generated") => "generated image",
        (false, _) => "tool result image",
    };
    let turn = if zh {
        format!("第 {turn} 轮")
    } else {
        format!("turn {turn}")
    };
    let size = match (width, height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => {
            format!("{width}×{height}")
        }
        _ => String::new(),
    };
    if zh {
        let mut heading = format!("[图片 {id}");
        if let Some(label) = label {
            heading.push_str(&format!("（{label}）"));
        }
        heading.push_str(&format!(" {state}｜{name}｜{kind}｜{turn}"));
        if !size.is_empty() {
            heading.push('｜');
            heading.push_str(&size);
        }
        heading.push(']');
        heading
    } else {
        let mut heading = format!("[Image {id}");
        if let Some(label) = label {
            heading.push_str(&format!(" ({label})"));
        }
        heading.push_str(&format!(" {state} | {name} | {kind} | {turn}"));
        if !size.is_empty() {
            heading.push_str(" | ");
            heading.push_str(&size);
        }
        heading.push(']');
        heading
    }
}

fn messages_placeholder(image: &ReplayImage, lang: &str) -> String {
    let plain = if lang == "zh" {
        format!("需要重看时，在回复里写“需要 {}”。", image.id)
    } else {
        format!("To look again, reply \"need {}\".", image.id)
    };
    format!(
        "{}\n{plain}",
        heading(image, if lang == "zh" { "已省略" } else { "omitted" }, lang)
    )
}

fn duplicate_placeholder(image: &ReplayImage, twin: &ReplayImage, lang: &str) -> String {
    let (state, where_) = if lang == "zh" {
        ("未重复提供", format!("第 {} 轮", twin.turn))
    } else {
        ("not repeated", format!("turn {}", twin.turn))
    };
    let line = if lang == "zh" {
        format!(
            "这张图和 {}（{}）内容完全相同，那一条在本次请求里照常提供，请直接参考那一条。",
            twin.id, where_
        )
    } else {
        format!(
            "This is the same content as {} ({}); that one is provided in this request, so read it there.",
            twin.id, where_
        )
    };
    format!("{}\n{line}", heading(image, state, lang))
}

fn included_heading(image: &ReplayImage, lang: &str) -> String {
    heading(
        image,
        if lang == "zh" {
            "已提供"
        } else {
            "provided"
        },
        lang,
    )
}

fn promote_tool_result_images(messages: &mut [Value]) -> bool {
    let mut changed = false;
    for message in messages {
        let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut rewritten = Vec::with_capacity(blocks.len());
        let mut lifted = Vec::new();
        for mut block in std::mem::take(blocks) {
            if block["type"] != "tool_result" {
                rewritten.push(block);
                continue;
            }
            let Some(content) = block.get_mut("content").and_then(Value::as_array_mut) else {
                rewritten.push(block);
                continue;
            };
            let mut kept = Vec::with_capacity(content.len() + 1);
            let mut pictures = Vec::new();
            for part in std::mem::take(content) {
                if part["type"] == "image" {
                    pictures.push(part);
                } else {
                    kept.push(part);
                }
            }
            if pictures.is_empty() {
                *content = kept;
                rewritten.push(block);
                continue;
            }
            let count = pictures.len();
            kept.push(json!({
                "type":"text",
                "text":format!(
                    "[{count} image{} returned by this tool, shown below]",
                    if count == 1 { "" } else { "s" }
                )
            }));
            *content = kept;
            rewritten.push(block);
            lifted.extend(pictures);
            changed = true;
        }
        if !lifted.is_empty() {
            let cut = rewritten
                .iter()
                .take_while(|block| block["type"] == "tool_result")
                .count();
            let mut tail = Vec::with_capacity(lifted.len() + 1);
            tail.push(json!({"type":"text","text":"The image the tool returned:"}));
            tail.extend(lifted);
            rewritten.splice(cut..cut, tail);
        }
        *blocks = rewritten;
    }
    changed
}

fn picture_tokens(image: &ReplayImage) -> usize {
    match (image.width, image.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => {
            (width as usize * height as usize) / 750 + 85
        }
        _ => (image.raw_len as f64 / 2.5) as usize,
    }
}

fn visible_window(
    in_turn_tools: &[&ReplayImage],
    options: RewriteOptions,
) -> HashSet<(usize, usize)> {
    let mut visible = HashSet::new();
    if options.visible_tokens == 0 || options.visible_pictures == 0 {
        return visible;
    }
    let mut spent = 0usize;
    for image in in_turn_tools.iter().rev() {
        if visible.len() >= options.visible_pictures {
            break;
        }
        let cost = picture_tokens(image);
        if !visible.is_empty() && spent.saturating_add(cost) > options.visible_tokens {
            break;
        }
        visible.insert(image.key());
        spent = spent.saturating_add(cost);
    }
    visible
}

fn rewrite_ask_blocks(
    messages: &mut [Value],
    starts: &HashSet<usize>,
    images: &[ReplayImage],
    kind: AskKind,
    options: RewriteOptions,
) -> (bool, bool) {
    let current_turn = starts.len();
    if images.is_empty() || current_turn == 0 {
        return (false, false);
    }
    let requested = requested_image_ids(messages);
    let in_turn_tools: Vec<&ReplayImage> = images
        .iter()
        .filter(|image| image.kind != "upload" && image.turn >= current_turn)
        .collect();
    let kept_picture = (options.forced || in_turn_tools.len() >= 2)
        .then(|| in_turn_tools.first().map(|image| image.key()))
        .flatten();
    let newest_picture_item = (options.forced && kept_picture.is_none())
        .then(|| images.iter().map(|image| image.message).max())
        .flatten();
    let visible = visible_window(&in_turn_tools, options);
    let mut sent_by_content: HashMap<&str, &ReplayImage> = HashMap::new();
    let mut omitted = HashSet::new();
    for image in images {
        if requested.iter().any(|wanted| wanted == &image.id) {
            sent_by_content.insert(image.content_id.as_str(), image);
            continue;
        }
        let mut aged = image.turn < current_turn
            && current_turn.saturating_sub(image.turn) > options.keep_recent;
        if options.forced
            && newest_picture_item.is_some_and(|newest| image.message < newest)
            && !image.unseen
        {
            aged = true;
        }
        let blindable = !image.unseen || sent_by_content.contains_key(image.content_id.as_str());
        let current_tool = image.kind != "upload"
            && image.turn >= current_turn
            && kept_picture.is_some()
            && kept_picture != Some(image.key())
            && (options.forced || !visible.contains(&image.key()))
            && (options.forced || options.inside_turn)
            && blindable;
        if (aged || current_tool) && image.raw_len >= options.min_bytes {
            omitted.insert(image.key());
        } else {
            sent_by_content.insert(image.content_id.as_str(), image);
        }
    }
    let mut contents = Vec::new();
    for image in images.iter().filter(|image| omitted.contains(&image.key())) {
        if !contents.iter().any(|known| *known == image.content_id) {
            contents.push(image.content_id.clone());
        }
    }
    for content in contents {
        if sent_by_content.contains_key(content.as_str()) {
            continue;
        }
        let copies: Vec<&ReplayImage> = images
            .iter()
            .filter(|image| omitted.contains(&image.key()) && image.content_id == content)
            .collect();
        if copies.len() < 2 {
            continue;
        }
        let anchor = copies[0];
        omitted.remove(&anchor.key());
        sent_by_content.insert(anchor.content_id.as_str(), anchor);
    }
    if omitted.is_empty() {
        return (false, false);
    }
    let lang = language(&Value::Array(messages.to_vec()));
    let note = match (kind, lang) {
        (AskKind::Messages, "zh") => REPLAY_ASK_NOTE_ZH,
        (AskKind::Messages, _) => REPLAY_ASK_NOTE_EN,
        (AskKind::Antigravity, "zh") => ANTIGRAVITY_ASK_NOTE_ZH,
        (AskKind::Antigravity, _) => ANTIGRAVITY_ASK_NOTE_EN,
    };
    let first_omitted = images
        .iter()
        .filter(|image| omitted.contains(&image.key()))
        .map(|image| image.message)
        .min()
        .unwrap_or(0);
    let note_at = starts
        .iter()
        .copied()
        .filter(|index| *index <= first_omitted)
        .max()
        .unwrap_or(first_omitted);

    for (message_index, message) in messages.iter_mut().enumerate() {
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        if !images.iter().any(|image| image.message == message_index) {
            continue;
        }
        let mut next_parts = Vec::with_capacity(parts.len());
        for (part_index, block) in std::mem::take(parts).into_iter().enumerate() {
            let Some(image) = images
                .iter()
                .find(|image| image.message == message_index && image.part == part_index)
            else {
                next_parts.push(block);
                continue;
            };
            if omitted.contains(&image.key()) {
                let text = sent_by_content
                    .get(image.content_id.as_str())
                    .filter(|twin| twin.key() != image.key())
                    .map(|twin| duplicate_placeholder(image, twin, lang))
                    .unwrap_or_else(|| match kind {
                        AskKind::Messages => messages_placeholder(image, lang),
                        AskKind::Antigravity => {
                            heading(image, if lang == "zh" { "已省略" } else { "omitted" }, lang)
                        }
                    });
                let mut replacement = json!({"type":"text","text":text});
                if let Some(cache_control) = block.get("cache_control") {
                    replacement["cache_control"] = cache_control.clone();
                }
                next_parts.push(replacement);
            } else {
                next_parts.push(json!({"type":"text","text":included_heading(image, lang)}));
                next_parts.push(block);
            }
        }
        *parts = next_parts;
    }

    if let Some(target) = messages.get_mut(note_at)
        && target["role"] == "user"
    {
        let mut blocks = match target.get_mut("content").map(std::mem::take) {
            Some(Value::String(text)) if text.is_empty() => Vec::new(),
            Some(Value::String(text)) => vec![json!({"type":"text","text":text})],
            Some(Value::Array(blocks)) => blocks,
            _ => Vec::new(),
        };
        if !blocks
            .iter()
            .any(|block| block["type"] == "text" && block["text"].as_str() == Some(note))
        {
            blocks.push(json!({"type":"text","text":note}));
        }
        target["content"] = Value::Array(blocks);
    }
    (true, true)
}

#[cfg(test)]
fn rewrite_messages_body(
    headers: &HeaderMap,
    body: &mut Value,
    enabled: bool,
    options: RewriteOptions,
) -> bool {
    rewrite_messages_body_detail(headers, body, enabled, options, None).0
}

fn rewrite_messages_body_detail(
    headers: &HeaderMap,
    body: &mut Value,
    enabled: bool,
    options: RewriteOptions,
    cache: Option<&media_cache::Cache>,
) -> (bool, bool) {
    let client_evidence = claude_client_evidence(headers, body);
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return (false, false);
    };
    if messages.is_empty() {
        return (false, false);
    }
    let promoted = promote_tool_result_images(messages);
    if !enabled || !client_evidence {
        return (promoted, false);
    }
    let starts: HashSet<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message_starts_turn(message))
        .map(|(index, _)| index)
        .collect();
    let media_changed = media::rewrite_cached(
        messages,
        media::Wire::Messages,
        &starts,
        options,
        true,
        &ImageSelection::default(),
        cache,
    );
    let images = scan_messages_images(messages, &starts);
    let (rewritten, omitted) =
        rewrite_ask_blocks(messages, &starts, &images, AskKind::Messages, options);
    (
        rewritten || promoted || media_changed,
        omitted || media_changed,
    )
}

#[cfg(test)]
fn rewrite_antigravity_body(
    headers: &HeaderMap,
    body: &mut Value,
    enabled: bool,
    options: RewriteOptions,
) -> bool {
    rewrite_antigravity_body_detail(headers, body, enabled, options, None).0
}

fn rewrite_antigravity_body_detail(
    headers: &HeaderMap,
    body: &mut Value,
    enabled: bool,
    options: RewriteOptions,
    cache: Option<&media_cache::Cache>,
) -> (bool, bool) {
    if !enabled {
        return (false, false);
    }
    let Some((bridge, declared_positions)) = antigravity_layout(headers) else {
        return (false, false);
    };
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return (false, false);
    };
    if messages.is_empty() {
        return (false, false);
    }
    let users: HashSet<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message["role"] == "user")
        .map(|(index, _)| index)
        .collect();
    let after_tool: HashSet<usize> = users
        .iter()
        .copied()
        .filter(|index| *index > 0 && messages[*index - 1]["role"] == "tool")
        .collect();
    let tool_media: HashSet<usize> = if bridge {
        after_tool
            .iter()
            .copied()
            .filter(|index| declared_positions.contains(index))
            .collect()
    } else {
        HashSet::new()
    };
    let starts: HashSet<usize> = if bridge {
        users.difference(&tool_media).copied().collect()
    } else {
        users.difference(&after_tool).copied().collect()
    };
    if starts.is_empty() {
        return (false, false);
    }
    let media_changed = media::rewrite_cached(
        messages,
        media::Wire::Messages,
        &starts,
        options,
        true,
        &ImageSelection::default(),
        cache,
    );
    let images = scan_antigravity_images(messages, &starts, &tool_media);
    let (rewritten, omitted) =
        rewrite_ask_blocks(messages, &starts, &images, AskKind::Antigravity, options);
    (rewritten || media_changed, omitted || media_changed)
}

pub fn rewrite_native_media(app: &Shared, body: &mut Value) {
    if app
        .settings
        .get("YOUNG_ROUTER_ANTIGRAVITY_IMAGE_CONTEXT_ENABLED")
        .as_deref()
        == Some("0")
    {
        return;
    }
    let cache = media_cache::Cache::session(
        app,
        "gemini",
        body["sessionId"]
            .as_str()
            .or_else(|| body["session_id"].as_str()),
    );
    let Some(items) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    let starts = items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            (item["role"] == "user" || item.get("role").is_none())
                && !item["parts"].as_array().is_some_and(|list| {
                    list.iter().any(|p| {
                        p.get("functionResponse").is_some() || p.get("function_response").is_some()
                    })
                })
        })
        .map(|(i, _)| i)
        .collect();
    media::rewrite_cached(
        items,
        media::Wire::Gemini,
        &starts,
        RewriteOptions::from_settings(&app.settings),
        true,
        &ImageSelection::default(),
        cache.as_ref(),
    );
}

/// Rewrite an Anthropic Messages replay so earlier images carry the replay-ask
/// note and the model can request one by writing its IMG id.
pub fn rewrite_messages(app: &Shared, headers: &HeaderMap, body: &mut Value) {
    let enabled = app
        .settings
        .get("YOUNG_ROUTER_CLAUDE_IMAGE_CONTEXT_ENABLED")
        .as_deref()
        != Some("0");
    let cache = media_cache::Cache::session(
        app,
        "claude",
        header_text(headers, "x-claude-code-session-id")
            .or_else(|| body["metadata"]["session_id"].as_str()),
    );
    rewrite_messages_body_detail(
        headers,
        body,
        enabled,
        RewriteOptions::from_settings(&app.settings),
        cache.as_ref(),
    );
}

/// Rewrite an Antigravity Chat replay with its own concise replay-ask wording.
pub fn rewrite_antigravity(app: &Shared, headers: &HeaderMap, body: &mut Value) {
    let enabled = app
        .settings
        .get("YOUNG_ROUTER_ANTIGRAVITY_IMAGE_CONTEXT_ENABLED")
        .as_deref()
        != Some("0");
    let cache = media_cache::Cache::session(
        app,
        "antigravity",
        header_text(headers, "x-session-id").or_else(|| body["session_id"].as_str()),
    );
    rewrite_antigravity_body_detail(
        headers,
        body,
        enabled,
        RewriteOptions::from_settings(&app.settings),
        cache.as_ref(),
    );
}

/// Omit earlier Messages images after a size refusal, even when the normal
/// image-context switch is off.  The forced pass keeps Claude client evidence,
/// current-turn uploads, the first tool image, unseen images and duplicate
/// content anchors, while ignoring the ordinary visible window.
pub fn rewrite_messages_for_size(
    app: &Shared,
    headers: &HeaderMap,
    body: &mut Value,
    keep: usize,
) -> bool {
    let mut options = RewriteOptions::from_settings(&app.settings);
    options.keep_recent = keep;
    options.forced = true;
    rewrite_messages_body_detail(headers, body, true, options, None).1
}

fn safe_thread_id(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()
        && value.len() <= 120
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains('\0')
        && !value.contains(".."))
    .then_some(value)
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn image_data(value: &Value) -> Option<(String, Vec<u8>)> {
    if let Some(source) = value.as_object()
        && let (Some(mime), Some(encoded)) = (
            source.get("media_type").and_then(Value::as_str),
            source.get("data").and_then(Value::as_str),
        )
    {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()?;
        return (!raw.is_empty()).then(|| (mime.to_owned(), raw));
    }
    let value = if value.is_object() {
        value.get("url")?
    } else {
        value
    };
    let text = value.as_str()?;
    let rest = text.strip_prefix("data:image/")?;
    let (mime, encoded) = rest.split_once(";base64,")?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    (!raw.is_empty()).then(|| (format!("image/{mime}"), raw))
}

pub(crate) fn image_dimensions(raw: &[u8]) -> (Option<u32>, Option<u32>) {
    if raw.len() >= 24 && raw.starts_with(&[0x89, b'P', b'N', b'G']) {
        return (
            Some(u32::from_be_bytes(raw[16..20].try_into().unwrap())),
            Some(u32::from_be_bytes(raw[20..24].try_into().unwrap())),
        );
    }
    if raw.len() >= 30 && raw.starts_with(b"RIFF") && &raw[8..12] == b"WEBP" {
        let chunk = &raw[12..16];
        if chunk == b"VP8X" {
            return (
                Some(
                    u32::from(raw[24]) + (u32::from(raw[25]) << 8) + (u32::from(raw[26]) << 16) + 1,
                ),
                Some(
                    u32::from(raw[27]) + (u32::from(raw[28]) << 8) + (u32::from(raw[29]) << 16) + 1,
                ),
            );
        }
        if chunk == b"VP8 " {
            return (
                Some(u32::from(u16::from_le_bytes([raw[26], raw[27]]) & 0x3fff)),
                Some(u32::from(u16::from_le_bytes([raw[28], raw[29]]) & 0x3fff)),
            );
        }
    }
    if raw.len() >= 10 && raw.starts_with(b"GIF") {
        return (
            Some(u16::from_le_bytes(raw[6..8].try_into().unwrap()) as u32),
            Some(u16::from_le_bytes(raw[8..10].try_into().unwrap()) as u32),
        );
    }
    if raw.len() >= 4 && raw.starts_with(&[0xff, 0xd8]) {
        let mut index = 2usize;
        while index + 9 < raw.len() {
            if raw[index] != 0xff {
                index += 1;
                continue;
            }
            let marker = raw[index + 1];
            if matches!(
                marker,
                0xc0 | 0xc1 | 0xc2 | 0xc3 | 0xc5 | 0xc6 | 0xc7 | 0xc9 | 0xca | 0xcb
            ) {
                return (
                    Some(u32::from(u16::from_be_bytes([
                        raw[index + 7],
                        raw[index + 8],
                    ]))),
                    Some(u32::from(u16::from_be_bytes([
                        raw[index + 5],
                        raw[index + 6],
                    ]))),
                );
            }
            if matches!(marker, 0xd8 | 0xd9) || (0xd0..=0xd7).contains(&marker) {
                index += 2;
                continue;
            }
            let length = u16::from_be_bytes([raw[index + 2], raw[index + 3]]) as usize;
            if length == 0 {
                break;
            }
            index += 2 + length;
        }
    }
    (None, None)
}

fn expand_user_path(value: std::ffi::OsString) -> std::path::PathBuf {
    let path = std::path::PathBuf::from(value);
    if path == std::path::Path::new("~") || path.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            let tail: std::path::PathBuf = path
                .components()
                .filter(|component| !matches!(component, std::path::Component::CurDir))
                .skip(1)
                .collect();
            return std::path::PathBuf::from(home).join(tail);
        }
    }
    path
}

fn cache_root(app: &Shared) -> std::path::PathBuf {
    replay_directory(&app.runtime)
}

pub(crate) fn replay_directory(runtime: &Path) -> std::path::PathBuf {
    std::env::var_os("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_CACHE_DIR")
        .filter(|value| !value.is_empty())
        .map(expand_user_path)
        .unwrap_or_else(|| {
            runtime
                .parent()
                .expect("runtime parent")
                .join("image-context/replays")
        })
}

fn endpoint_served(root: &Path) -> bool {
    root.join("endpoint-served").is_file()
}

#[cfg(test)]
fn mark_endpoint_served(root: &Path) {
    if fs::create_dir_all(root).is_ok() {
        let _ = fs::write(root.join("endpoint-served"), now_seconds().to_string());
    }
}

fn turn_thread(headers: &HeaderMap) -> Option<String> {
    let value = headers.get("x-codex-turn-metadata")?.to_str().ok()?;
    let metadata: Value = serde_json::from_str(value).ok()?;
    ["thread_id", "threadId", "session_id", "conversation_id"]
        .iter()
        .find_map(|key| {
            metadata
                .get(*key)?
                .as_str()
                .and_then(safe_thread_id)
                .map(str::to_owned)
        })
}

fn stored_image_files(root: &Path, thread_id: &str) -> StoredImageFiles {
    let Some(thread_id) = safe_thread_id(thread_id) else {
        return StoredImageFiles::default();
    };
    let mut files = StoredImageFiles {
        media: media_cache::Cache::new(root, thread_id),
        ..Default::default()
    };
    let Ok(contents) = fs::read(root.join(format!("{thread_id}.json"))) else {
        return files;
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&contents) else {
        return files;
    };
    if now_seconds().saturating_sub(payload["at"].as_u64().unwrap_or(0)) > MAX_AGE_SECONDS {
        return files;
    }
    for image in payload["images"].as_array().into_iter().flatten() {
        let (Some(id), Some(path)) = (image["id"].as_str(), image["file"].as_str()) else {
            continue;
        };
        if Path::new(path).is_file() {
            files.insert(id.to_owned(), path.to_owned());
        }
    }
    files
}

fn image_extension(mime: &str) -> &'static str {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        _ => ".png",
    }
}

fn write_cached_image_files(root: &Path, thread_id: &str, images: &[ResponseImage]) {
    let folder = root.join("files").join(thread_id);
    if fs::create_dir_all(&folder).is_err() {
        return;
    }
    for image in images {
        if image.raw.is_empty() || safe_thread_id(&image.id).is_none() {
            continue;
        }
        let path = folder.join(format!("{}{}", image.id, image_extension(&image.mime)));
        let Ok(mut temporary) = tempfile::NamedTempFile::new_in(&folder) else {
            continue;
        };
        if temporary.write_all(&image.raw).is_ok() {
            let _ = temporary.persist(path);
        }
    }
}

fn write_replay_cache(root: &Path, thread_id: &str, lang: &str, images: &[ResponseImage]) {
    let folder = root.join("files").join(thread_id);
    let records = images
        .iter()
        .map(|image| {
            let file = folder.join(format!("{}{}", image.id, image_extension(&image.mime)));
            json!({
                "id":image.id,
                "mime":image.mime,
                "turn":image.turn,
                "name":image.name,
                "kind":image.kind,
                "width":image.width,
                "height":image.height,
                "base64":base64::engine::general_purpose::STANDARD.encode(&image.raw),
                "file":file,
            })
        })
        .collect::<Vec<_>>();
    let payload = json!({"threadId":thread_id,"at":now_seconds(),"lang":lang,"images":records});
    let target = root.join(format!("{thread_id}.json"));
    if let Ok(mut temporary) = tempfile::NamedTempFile::new_in(root)
        && temporary.write_all(payload.to_string().as_bytes()).is_ok()
    {
        let _ = temporary.persist(target);
    }
    write_cached_image_files(root, thread_id, images);
}

/// Retain only image payloads from a Codex Responses replay for the MCP fetch tool.
/// This never stores prompt text or credentials and replaces one atomic file per task.
pub fn store_request(app: &Shared, headers: &HeaderMap, body: &Value) {
    store_request_images(app, headers, body, true);
}

fn store_request_images(app: &Shared, headers: &HeaderMap, body: &Value, require_enabled: bool) {
    if require_enabled
        && app
            .settings
            .get("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_ENABLED")
            .as_deref()
            == Some("0")
    {
        return;
    }
    let Some(thread_id) = turn_thread(headers) else {
        return;
    };
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return;
    };
    let root = cache_root(app);
    if fs::create_dir_all(&root).is_err() {
        return;
    }
    let previous_files = stored_image_files(&root, &thread_id);
    let mut scanned = scan_response_images(items, &previous_files);
    scanned.retain(|image| image.copy_of.is_none());
    if scanned.is_empty() {
        return;
    }
    let lang = if body.to_string().chars().any(|c| ('一'..='鿿').contains(&c)) {
        "zh"
    } else {
        "en"
    };
    write_replay_cache(&root, &thread_id, lang, &scanned);
    sweep(&root);
}

/// Rewrite a Responses replay after the upstream refused it for size.  This
/// ignores the image-context enable switch and forced mode, as the original
/// size-repair path does, while still honoring manual unchecked/pinned ids.
pub fn rewrite_responses_for_size(
    app: &Shared,
    headers: &HeaderMap,
    body: &mut Value,
    keep: usize,
) -> bool {
    let thread = turn_thread(headers);
    store_request_images(app, headers, body, false);
    let root = cache_root(app);
    let files = thread
        .as_deref()
        .map(|thread| stored_image_files(&root, thread))
        .unwrap_or_default();
    let selection = thread
        .as_deref()
        .map(|thread| read_image_selection(app, thread))
        .unwrap_or_default();
    let mut options = RewriteOptions::from_settings(&app.settings);
    options.keep_recent = keep;
    options.forced = true;
    let mut fetch_kind = response_fetch_kind(app, headers);
    if fetch_kind == "ask" && client_config_present(app) && !request_is_remote(headers) {
        fetch_kind = "file";
    }
    rewrite_responses_body(body, options, true, fetch_kind, &selection, &files)
}

/// Retire Codex replay images by the same turn/window rules used by Messages.
/// The complete replay is cached before this function runs, so an explicit
/// request from the newest assistant message can be rehydrated as a copy that
/// keeps the original's image id.
pub fn rewrite_responses(app: &Shared, headers: &HeaderMap, body: &mut Value) {
    if app
        .settings
        .get("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_ENABLED")
        .as_deref()
        == Some("0")
    {
        return;
    }
    let Some(thread) = turn_thread(headers) else {
        return;
    };
    {
        let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
            return;
        };
        let asked = requested_image_ids(items);
        if !asked.is_empty() {
            let latest_user = items
                .iter()
                .rposition(|item| item["type"] == "message" && item["role"] == "user");
            let scanned =
                scan_response_images(items, &stored_image_files(&cache_root(app), &thread));
            let already_present: HashSet<String> = scanned
                .iter()
                .filter(|image| image.copy_of.is_none())
                .map(|image| image.id.clone())
                .chain(
                    scanned
                        .iter()
                        .filter(|image| Some(image.item) == latest_user)
                        .filter_map(|image| image.copy_of.clone()),
                )
                .collect();
            let mut restored = Vec::new();
            for id in asked {
                if already_present.contains(&id) {
                    continue;
                }
                if let Some((record, lang, mime, encoded)) = cached_image(app, &id, Some(&thread)) {
                    restored.push((record, lang, mime, encoded));
                }
            }
            if let Some(message) = items
                .iter_mut()
                .rev()
                .find(|item| item["type"] == "message" && item["role"] == "user")
                && let Some(content) = message.get_mut("content").and_then(Value::as_array_mut)
            {
                for (record, lang, mime, encoded) in restored {
                    content.push(
                        json!({"type":"input_text","text":cached_record_heading(&record, &lang)}),
                    );
                    content.push(json!({"type":"input_image","image_url":format!("data:{mime};base64,{encoded}")}));
                }
            }
        }
    }
    let selection = read_image_selection(app, &thread);
    let automatic = selection.automatic.unwrap_or_else(|| {
        app.settings
            .get("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_MODE")
            .as_deref()
            .unwrap_or("auto")
            .trim()
            .eq_ignore_ascii_case("auto")
    });
    rewrite_responses_body(
        body,
        RewriteOptions::from_settings(&app.settings),
        automatic,
        response_fetch_kind(app, headers),
        &selection,
        &stored_image_files(&cache_root(app), &thread),
    );
}

fn sweep(root: &Path) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let cutoff = now_seconds().saturating_sub(MAX_AGE_SECONDS);
    let mut files: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let modified = entry
                .metadata()
                .ok()?
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_secs();
            (path.extension().is_some_and(|e| e == "json")).then_some((modified, path))
        })
        .collect();
    files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    let mut removed = 0;
    let mut kept = HashSet::new();
    for (index, (modified, path)) in files.iter().enumerate() {
        if *modified < cutoff || index >= MAX_TASKS {
            if fs::remove_file(path).is_ok() {
                removed += 1;
            }
        } else if let Some(name) = path.file_stem().and_then(|name| name.to_str()) {
            kept.insert(name.to_owned());
        }
    }
    let files_root = root.join("files");
    if let Ok(entries) = fs::read_dir(&files_root) {
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            if !name.to_str().is_some_and(|name| kept.contains(name)) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    removed
}

pub async fn cleanup_scheduler(app: Shared) {
    use crate::activity::{Outcome, TaskId};
    let interval = std::time::Duration::from_secs(60 * 60);
    loop {
        app.activity.scheduled.begin(TaskId::ImageContextCleanup);
        let root = cache_root(&app);
        let media = root.join("media");
        let removed = sweep(&root)
            + sweep(&media)
            + ["gemini", "antigravity", "claude"]
                .iter()
                .map(|client| sweep(&media.join(client)))
                .sum::<usize>();
        app.activity.scheduled.finish(
            TaskId::ImageContextCleanup,
            Outcome::Succeeded,
            json!({"removed":removed}),
        );
        let due = tokio::time::Instant::now() + interval;
        app.activity
            .scheduled
            .plan(TaskId::ImageContextCleanup, Some(interval), Some(due));
        tokio::time::sleep_until(due).await;
    }
}

fn cached_image_in(
    root: &Path,
    wanted: &str,
    thread_id: Option<&str>,
) -> Option<(Value, String, String, String)> {
    let mut candidates = Vec::new();
    if let Some(id) = thread_id.and_then(safe_thread_id) {
        candidates.push(root.join(format!("{id}.json")));
    }
    if let Ok(entries) = fs::read_dir(&root) {
        let mut files: Vec<_> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let p = e.path();
                let m = e
                    .metadata()
                    .ok()?
                    .modified()
                    .ok()?
                    .duration_since(UNIX_EPOCH)
                    .ok()?
                    .as_secs();
                p.extension().is_some_and(|x| x == "json").then_some((m, p))
            })
            .collect();
        files.sort_by_key(|(m, _)| std::cmp::Reverse(*m));
        candidates.extend(files.into_iter().take(MAX_TASKS).map(|(_, p)| p));
    }
    candidates.dedup();
    for path in candidates {
        let Ok(content) = fs::read(&path) else {
            continue;
        };
        let Ok(data) = serde_json::from_slice::<Value>(&content) else {
            continue;
        };
        if now_seconds().saturating_sub(data["at"].as_u64().unwrap_or(0)) > MAX_AGE_SECONDS {
            continue;
        }
        for image in data["images"].as_array().into_iter().flatten() {
            if image["id"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(wanted))
            {
                let (Some(mime), Some(encoded)) =
                    (image["mime"].as_str(), image["base64"].as_str())
                else {
                    continue;
                };
                return Some((
                    image.clone(),
                    data["lang"].as_str().unwrap_or("en").to_owned(),
                    mime.to_owned(),
                    encoded.to_owned(),
                ));
            }
        }
    }
    None
}

fn cached_image(
    app: &Shared,
    wanted: &str,
    thread_id: Option<&str>,
) -> Option<(Value, String, String, String)> {
    cached_image_in(&cache_root(app), wanted, thread_id)
}

fn image_batch_plan(id: &Value, parts: &[(&str, usize)], limit: usize) -> Option<Value> {
    let overhead = json!({"jsonrpc":"2.0","id":id,"result":{"content":[],"isError":false}})
        .to_string()
        .len()
        + 1;
    let budget = result_budget(limit, overhead + 1);
    let mut steps = Vec::new();
    let mut group = Vec::new();
    let mut used = 0usize;
    for &(key, bytes) in parts {
        if !group.is_empty() && used + 1 + bytes > budget {
            steps.push(json!({"ids":group}));
            group.clear();
            used = 0;
        }
        if bytes > budget {
            steps.push(json!({"tooLarge":key}));
            continue;
        }
        used += usize::from(!group.is_empty()) + bytes;
        group.push(key);
    }
    if steps.is_empty() {
        return None;
    }
    if !group.is_empty() {
        steps.push(json!({"ids":group}));
    }
    let mut result = json!({"jsonrpc":"2.0","id":id,"result":{"isError":true,"structuredContent":{"status":"too_large","steps":steps},"content":[{"type":"text","text":format!("Reply exceeds 16 MiB. Call view_image_by_id for each ids group in order. Report and skip tooLarge items.\n{}",Value::Array(steps.clone()))}]}});
    if result.to_string().len() + 1 > limit {
        let split = (parts.len() > 1).then(|| parts.len().div_ceil(2));
        result["result"]["structuredContent"] = json!({"status":"too_large","splitAt":split});
        result["result"]["content"][0]["text"] = if let Some(at) = split {
            format!("Split the list after item {at} and fetch both halves in order.")
        } else {
            "Single image too large.".to_owned()
        }
        .into();
    }
    Some(result)
}

#[test]
fn batch_plan_orders_groups_and_isolates_oversized_images() {
    let result = image_batch_plan(
        &json!(42),
        &[("a", 450), ("b", 400), ("c", 300), ("d", 1024), ("e", 410)],
        1024,
    )
    .unwrap();
    assert_eq!(
        result["result"]["structuredContent"]["steps"],
        json!([{"ids":["a","b"]},{"ids":["c"]},{"tooLarge":"d"},{"ids":["e"]}])
    );
    assert!(image_batch_plan(&json!(42), &[("a", 450), ("b", 400)], 1024).is_none());
}

fn fetched_result_in(root: &Path, message: &Value) -> Option<Value> {
    let params = message.get("params")?;
    if params["name"] == media_cache::TOOL {
        return Some(media_cache::fetch(root, message));
    }
    if params.get("name").and_then(Value::as_str) != Some("view_image_by_id") {
        return None;
    }
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let args = params.get("arguments");
    let values = match args.and_then(|a| a.get("ids")) {
        Some(Value::Array(values)) => values.clone(),
        Some(Value::String(value)) => vec![Value::String(value.clone())],
        _ => vec![],
    };
    let mut ids = Vec::new();
    for value in values.iter().filter_map(Value::as_str) {
        let value = value.trim();
        if !value.is_empty() && !ids.iter().any(|seen| seen == value) {
            ids.push(value.to_owned());
        }
    }
    let thread = args
        .and_then(|a| a.get("threadId"))
        .and_then(Value::as_str)
        .or_else(|| {
            params
                .get("_meta")
                .and_then(|m| m.get("threadId"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_THREAD")
                .ok()
                .filter(|s| !s.is_empty())
        });
    let mut content = Vec::new();
    let mut missing = Vec::new();
    let mut parts = Vec::new();
    let mut retained = 0;
    for image_id in &ids {
        if let Some((record, lang, mime, encoded)) =
            cached_image_in(root, image_id, thread.as_deref())
        {
            let stable_id = record["id"].as_str().unwrap_or(image_id);
            let name = record["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(if lang == "zh" { "未命名" } else { "unnamed" });
            let kind = match (lang.as_str(), record["kind"].as_str().unwrap_or("tool")) {
                ("zh", "upload") => "用户上传",
                ("zh", "generated") => "生成的图片",
                ("zh", _) => "工具结果里的图片",
                (_, "upload") => "user upload",
                (_, "generated") => "generated image",
                (_, _) => "tool result image",
            };
            let turn = record["turn"].as_u64().unwrap_or(0);
            let dimensions = match (record["width"].as_u64(), record["height"].as_u64()) {
                (Some(w), Some(h)) if w > 0 && h > 0 => {
                    if lang == "zh" {
                        format!("｜{w}×{h}")
                    } else {
                        format!(" | {w}×{h}")
                    }
                }
                _ => String::new(),
            };
            let heading = if lang == "zh" {
                format!("[图片 {stable_id} 取回的原图｜{name}｜{kind}｜第 {turn} 轮{dimensions}]")
            } else {
                format!(
                    "[Image {stable_id} fetched original | {name} | {kind} | turn {turn}{dimensions}]"
                )
            };
            let label = json!({"type":"text","text":heading});
            let mut image = json!({"type":"image","data":"","mimeType":mime});
            let bytes = label.to_string().len() + 1 + image.to_string().len() + encoded.len();
            parts.push((image_id.as_str(), bytes));
            retained += bytes;
            if retained <= LINE_LIMIT {
                image["data"] = encoded.into();
                content.push(label);
                content.push(image);
            }
        } else {
            parts.push((image_id.as_str(), json!(image_id).to_string().len() + 200));
            missing.push(image_id.clone());
        }
    }
    if let Some(plan) = image_batch_plan(&id, &parts, LINE_LIMIT) {
        return Some(plan);
    }
    if ids.is_empty() {
        content.push(json!({"type":"text","text":"No image ids were given. Pass the ids from the placeholders, for example {\"ids\": [\"IMG-004\"]}."}));
    } else if !missing.is_empty() {
        content.push(json!({"type":"text","text":format!("Not available in this task any more: {}. Those images are no longer part of the conversation; say that plainly rather than describing them from memory.", missing.join(", "))}));
    }
    Some(json!({"jsonrpc":"2.0","id":id,"result":{"content":content,"isError":ids.is_empty()}}))
}

fn fetched_result(app: &Shared, message: &Value) -> Option<Value> {
    fetched_result_in(&cache_root(app), message)
}

fn client_config_present(app: &Shared) -> bool {
    let config_dir = std::env::var_os("CODEX_HOME")
        .filter(|path| !path.is_empty())
        .map(expand_user_path)
        .unwrap_or_else(|| app.home.join(".codex"));
    config_dir.is_dir()
        && ["config.toml", "auth.json"]
            .iter()
            .any(|name| config_dir.join(name).is_file())
}

fn http_enabled(app: &Shared) -> bool {
    match fetch_mode(app) {
        "http" => true,
        "auto" => !client_config_present(app),
        _ => false,
    }
}

fn authorized(headers: &HeaderMap, app: &Shared) -> bool {
    let Some(presented) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
    else {
        return false;
    };
    let presented = presented
        .strip_prefix("Bearer ")
        .or_else(|| {
            presented
                .get(..7)
                .filter(|prefix| prefix.eq_ignore_ascii_case("bearer "))
                .map(|_| &presented[7..])
        })
        .unwrap_or(presented)
        .trim();
    let expected = std::env::var("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_TOKEN")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| app.current().key.clone());
    !presented.is_empty() && bool::from(presented.as_bytes().ct_eq(expected.as_bytes()))
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn result(id: Value, value: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":value})
}

fn rpc(message: Value) -> Option<Value> {
    let Some(object) = message.as_object() else {
        return Some(error(Value::Null, -32600, "invalid request"));
    };
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return if id.is_null() {
            None
        } else {
            Some(error(id, -32600, "invalid request"))
        };
    };
    let params = object.get("params").and_then(Value::as_object);
    match method {
        "initialize" => Some(result(
            id,
            json!({
                "protocolVersion":"2024-11-05",
                "capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"image-context","version":"1"},
                "instructions":"Fetch the original of an omitted image by its id. The id is the one in the placeholder (\"Image IMG-004\"). A fetched image is provided for this call only; ask again when you need it again."
            }),
        )),
        "initialized"
        | "notifications/initialized"
        | "notifications/cancelled"
        | "notifications/progress" => None,
        "ping" => Some(result(id, json!({}))),
        "tools/list" | "tools/list_changed" => {
            if id.is_null() {
                None
            } else {
                Some(result(
                    id,
                    json!({"tools":[{
                        "name":"view_image_by_id",
                        "title":"View an omitted image by id",
                        "description":"Return the original bytes of images the user's image-context manager left out of the current turn, addressed by the id in their placeholder (for example IMG-004). Use it when the placeholder's description is not enough to answer. An image fetched here is provided for this call only.",
                        "inputSchema":{"type":"object","properties":{"ids":{"type":"array","items":{"type":"string"},"description":"Image ids from the placeholders, e.g. [\"IMG-004\"]."}},"required":["ids"]},
                        "annotations":{"readOnlyHint":true}
                    },media_cache::definition()]}),
                ))
            }
        }
        "tools/call" => {
            let name = params
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if name != "view_image_by_id" {
                Some(result(
                    id,
                    json!({"content":[{"type":"text","text":format!("Unknown tool {name}.")}],"isError":true}),
                ))
            } else {
                let values = params
                    .and_then(|p| p.get("arguments"))
                    .and_then(|args| args.get("ids"))
                    .map(|value| match value {
                        Value::Array(values) => values.clone(),
                        Value::String(value) => vec![Value::String(value.clone())],
                        _ => Vec::new(),
                    })
                    .unwrap_or_default();
                let mut ids = Vec::new();
                for value in values.iter().filter_map(Value::as_str) {
                    let cleaned = value.trim();
                    if !cleaned.is_empty() && !ids.iter().any(|known| known == cleaned) {
                        ids.push(cleaned.to_owned());
                    }
                }
                let text = if ids.is_empty() {
                    "No image ids were given. Pass the ids from the placeholders, for example {\"ids\": [\"IMG-004\"]}.".to_owned()
                } else {
                    format!(
                        "Not available in this task any more: {}. Those images are no longer part of the conversation; say that plainly rather than describing them from memory.",
                        ids.join(", ")
                    )
                };
                Some(result(
                    id,
                    json!({"content":[{"type":"text","text":text}],"isError":ids.is_empty()}),
                ))
            }
        }
        _ if method.starts_with("notifications/") => None,
        _ => Some(error(id, -32601, &format!("unknown method {method}"))),
    }
}

fn response(status: StatusCode, value: Value) -> Response {
    (status, axum::Json(value)).into_response()
}

/// Serve the image-context MCP endpoint over the stdio transport Codex uses
/// for locally launched servers. One JSON-RPC message per input line, matching
/// the original Python server's framing and leaving stdout for protocol data.
pub fn serve_stdio(root: &Path) -> std::io::Result<()> {
    use std::io::{BufRead, Write};
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line?;
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let answer = match serde_json::from_str::<Value>(text) {
            Ok(message) if message.is_object() => {
                let is_fetch = message.get("method").and_then(Value::as_str) == Some("tools/call");
                if is_fetch {
                    fetched_result_in(root, &message)
                } else {
                    None
                }
                .or_else(|| rpc(message))
            }
            Ok(_) => Some(error(Value::Null, -32600, "invalid request")),
            Err(_) => Some(error(Value::Null, -32700, "parse error")),
        };
        if let Some(answer) = answer {
            serde_json::to_writer(&mut output, &answer)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
    Ok(())
}

pub async fn handle(State(app): State<Shared>, request: axum::extract::Request) -> Response {
    if !http_enabled(&app) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !authorized(request.headers(), &app) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error":"unauthorized"})),
        )
            .into_response();
    }
    let mut body = request.into_body().into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        let Ok(chunk) = chunk else {
            return response(
                StatusCode::BAD_REQUEST,
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}),
            );
        };
        let remaining = MAX_BODY.saturating_add(1).saturating_sub(bytes.len());
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if bytes.len() > MAX_BODY {
            return response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"request too large"}}),
            );
        }
    }
    let message: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => {
            return response(
                StatusCode::BAD_REQUEST,
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}),
            );
        }
    };
    if !message.is_object() {
        return response(
            StatusCode::BAD_REQUEST,
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request"}}),
        );
    }
    let answer = if message.get("method").and_then(Value::as_str) == Some("tools/call") {
        fetched_result(&app, &message)
    } else {
        None
    };
    match answer.or_else(|| rpc(message)) {
        Some(value) => response(StatusCode::OK, value),
        None => (StatusCode::ACCEPTED, axum::Json(json!({}))).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue};
    use serde_json::json;

    #[test]
    fn serves_initialize_tools_ping_and_unknown_methods() {
        assert_eq!(
            rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize"})).unwrap()["result"]["protocolVersion"],
            "2024-11-05"
        );
        assert_eq!(
            rpc(json!({"id":2,"method":"tools/list"})).unwrap()["result"]["tools"][0]["name"],
            "view_image_by_id"
        );
        assert_eq!(
            rpc(json!({"id":3,"method":"ping"})).unwrap()["result"],
            json!({})
        );
        assert_eq!(
            rpc(json!({"id":4,"method":"missing"})).unwrap()["error"]["code"],
            -32601
        );
        assert!(rpc(json!({"method":"notifications/initialized"})).is_none());
    }

    fn image_base64(width: u32, height: u32, seed: u8) -> String {
        let mut raw = vec![seed; 24];
        raw[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        raw[16..20].copy_from_slice(&width.to_be_bytes());
        raw[20..24].copy_from_slice(&height.to_be_bytes());
        base64::engine::general_purpose::STANDARD.encode(raw)
    }

    fn messages_image(width: u32, height: u32, seed: u8) -> Value {
        json!({
            "type":"image",
            "source":{
                "type":"base64",
                "media_type":"image/png",
                "data":image_base64(width, height, seed)
            }
        })
    }

    fn antigravity_image(width: u32, height: u32, seed: u8) -> Value {
        json!({
            "type":"image_url",
            "image_url":{"url":format!("data:image/png;base64,{}", image_base64(width, height, seed))}
        })
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        headers
    }

    fn options(visible_pictures: usize, visible_tokens: usize) -> RewriteOptions {
        RewriteOptions {
            visible_pictures,
            visible_tokens,
            inside_turn: true,
            keep_recent: 0,
            min_bytes: 0,
            forced: false,
        }
    }

    #[test]
    fn replay_and_antigravity_ask_notes_match_the_unbranded_originals() {
        assert_eq!(
            REPLAY_ASK_NOTE_ZH,
            "上下文管理说明：带 IMG 编号的占位符省略了之前提供的图片。若回答确实需要重看原图，请在回复里单独写一行“需要 IMG-xxx”。下一次请求只要仍回放该图，就会带上原图。不要猜测不可见的细节。"
        );
        assert_eq!(
            REPLAY_ASK_NOTE_EN,
            "Context management note: IMG placeholders stand for images provided earlier. If the original is needed, write \"need IMG-xxx\" on its own line. The original will be included on the next request if it is still in the replay. Do not guess details you cannot see."
        );
        assert_eq!(
            ANTIGRAVITY_ASK_NOTE_ZH,
            "带 IMG 编号的占位符只代表旧图片。继续原任务，先用已有文字和工具结果；需要本地源文件时，先用可用的读文件工具。只有任务需要图中的具体细节、而已有内容无法提供时，才单独写一行“需要 IMG-xxx”。如果客户端仍回放这张图，下一次请求会带回原图。"
        );
        assert_eq!(
            ANTIGRAVITY_ASK_NOTE_EN,
            "IMG placeholders stand only for earlier images. Continue the original task using the text and tool results already provided. Use available file tools when you need to read a source file. Write \"need IMG-xxx\" on its own line only when the task requires a specific visual detail you cannot get from the provided context. The image can be restored on the next request if the client still replays it."
        );
        for note in [
            REPLAY_ASK_NOTE_ZH,
            REPLAY_ASK_NOTE_EN,
            ANTIGRAVITY_ASK_NOTE_ZH,
            ANTIGRAVITY_ASK_NOTE_EN,
        ] {
            assert!(!note.contains("Young Router"));
            assert!(!note.contains("漾路由"));
        }
    }

    #[test]
    fn messages_rewrite_inserts_replay_note_once_and_keeps_current_upload() {
        let headers = headers(&[("user-agent", "claude-cli/2.1.309 (external, cli)")]);
        let newest_image = messages_image(60, 40, 2);
        let mut body = json!({
            "messages":[
                {"role":"user","content":[
                    {"type":"text","text":"第一轮"},
                    messages_image(120, 90, 1)
                ]},
                {"role":"assistant","content":[{"type":"text","text":"看到了"}]},
                {"role":"user","content":[
                    {"type":"text","text":"第二轮"},
                    newest_image.clone()
                ]}
            ]
        });

        assert!(rewrite_messages_body(
            &headers,
            &mut body,
            true,
            options(24, 30_000)
        ));
        let messages = body["messages"].as_array().unwrap();
        let first = messages[0]["content"].as_array().unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(first[0]["text"], "第一轮");
        assert!(
            first[1]["text"]
                .as_str()
                .unwrap()
                .contains("图片 IMG-001 已省略")
        );
        assert!(first[1]["text"].as_str().unwrap().contains("第 1 轮"));
        assert!(first[1]["text"].as_str().unwrap().contains("120×90"));
        assert!(first[1]["text"].as_str().unwrap().contains("需要 IMG-001"));
        assert_eq!(first[2]["text"], REPLAY_ASK_NOTE_ZH);

        let newest = messages[2]["content"].as_array().unwrap();
        assert_eq!(newest.len(), 3);
        assert_eq!(newest[0]["text"], "第二轮");
        assert!(
            newest[1]["text"]
                .as_str()
                .unwrap()
                .contains("图片 IMG-002 已提供")
        );
        assert!(newest[1]["text"].as_str().unwrap().contains("60×40"));
        assert_eq!(newest[2], newest_image);

        let rewritten = body.clone();
        assert!(!rewrite_messages_body(
            &headers,
            &mut body,
            true,
            options(24, 30_000)
        ));
        assert_eq!(body, rewritten);
    }

    #[test]
    fn messages_requested_id_is_kept_and_other_history_gets_the_note() {
        let headers = headers(&[("x-young-router-client", "claude-desktop")]);
        let wanted = messages_image(100, 80, 2);
        let mut body = json!({"messages":[
            {"role":"user","content":[
                {"type":"text","text":"看两张图"},
                messages_image(120, 90, 1),
                wanted.clone()
            ]},
            {"role":"assistant","content":[{"type":"text","text":"请再看一遍。\n需要 IMG-002"}]},
            {"role":"user","content":"继续"}
        ]});

        assert!(rewrite_messages_body(
            &headers,
            &mut body,
            true,
            options(24, 30_000)
        ));
        let messages = body["messages"].as_array().unwrap();
        let first = messages[0]["content"].as_array().unwrap();
        assert!(
            first[1]["text"]
                .as_str()
                .unwrap()
                .contains("图片 IMG-001 已省略")
        );
        assert!(
            first[2]["text"]
                .as_str()
                .unwrap()
                .contains("图片 IMG-002 已提供")
        );
        assert_eq!(first[3], wanted);
        assert_eq!(first.last().unwrap()["text"], REPLAY_ASK_NOTE_ZH);
        let kept = messages
            .iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .filter(|part| part["type"] == "image")
            .count();
        assert_eq!(kept, 1);
    }

    #[test]
    fn requested_id_parser_accepts_both_languages_and_caps_at_four() {
        assert_eq!(
            requested_ids_from_text("再看一下。\n需要 IMG-001、IMG-002"),
            vec!["IMG-001", "IMG-002"]
        );
        assert_eq!(
            requested_ids_from_text("please needs IMG-003, IMG-004"),
            vec!["IMG-003", "IMG-004"]
        );
        assert_eq!(
            requested_ids_from_text("needed IMG-005\nneed IMG-006"),
            vec!["IMG-005", "IMG-006"]
        );
        assert_eq!(
            requested_ids_from_text("need IMG-001 IMG-002 IMG-003 IMG-004 IMG-005"),
            vec!["IMG-001", "IMG-002", "IMG-003", "IMG-004"]
        );
        assert!(requested_ids_from_text("needle IMG-001 needs IMG-0").is_empty());
    }

    #[test]
    fn retirement_respects_the_byte_floor_and_keeps_recent_turns() {
        let headers = headers(&[("user-agent", "claude-cli/2.1.309")]);
        let mut body = json!({"messages":[
            {"role":"user","content":[{"type":"text","text":"one"},messages_image(120, 90, 1)]},
            {"role":"assistant","content":"ok"},
            {"role":"user","content":[{"type":"text","text":"two"},messages_image(121, 90, 2)]},
            {"role":"assistant","content":"ok"},
            {"role":"user","content":[{"type":"text","text":"three"}]}
        ]});
        let original = body.clone();

        let mut below_floor = options(24, 30_000);
        below_floor.min_bytes = 25;
        assert!(!rewrite_messages_body(
            &headers,
            &mut body,
            true,
            below_floor
        ));
        assert_eq!(body, original);

        let mut keep_one = options(24, 30_000);
        keep_one.keep_recent = 1;
        assert!(rewrite_messages_body(&headers, &mut body, true, keep_one));
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages[0]["content"][1]["type"], "text",
            "the oldest turn crosses the retention window"
        );
        assert_eq!(
            messages[2]["content"][2]["type"], "image",
            "the immediately previous turn remains inline"
        );
    }

    #[test]
    fn byte_identical_images_keep_the_oldest_copy_as_the_supplied_anchor() {
        let headers = headers(&[("user-agent", "claude-cli/2.1.309")]);
        let raw = messages_image(120, 90, 7);
        let raw = raw["source"]["data"].as_str().unwrap().to_owned();
        let first = json!({
            "type":"image",
            "source":{"type":"base64","media_type":"image/png","data":raw}
        });
        let second = first.clone();
        let mut body = json!({"messages":[
            {"role":"user","content":[{"type":"text","text":"第一轮"},first.clone()]},
            {"role":"assistant","content":"ok"},
            {"role":"user","content":[{"type":"text","text":"第二轮"},second]},
            {"role":"assistant","content":"ok"},
            {"role":"user","content":"第三轮"}
        ]});

        assert!(rewrite_messages_body(
            &headers,
            &mut body,
            true,
            options(24, 30_000)
        ));
        assert_eq!(body["messages"][0]["content"][2], first);
        let duplicate = body["messages"][2]["content"][1]["text"].as_str().unwrap();
        assert!(duplicate.contains("图片 IMG-002 未重复提供"), "{duplicate}");
        assert!(duplicate.contains("IMG-001"), "{duplicate}");
        assert!(
            duplicate.contains("那一条在本次请求里照常提供"),
            "{duplicate}"
        );
    }

    #[test]
    fn tool_result_promotion_preserves_blocks_without_images() {
        let original = json!([
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"text","content":[
                    {"type":"text","text":"first","cache_control":{"type":"ephemeral"}},
                    {"type":"text","text":"second"}
                ]},
                {"type":"tool_result","tool_use_id":"empty","content":[]},
                {"type":"tool_result","tool_use_id":"string","content":"plain"}
            ]}
        ]);
        let mut messages = original.as_array().unwrap().clone();
        assert!(!promote_tool_result_images(&mut messages));
        assert_eq!(Value::Array(messages), original);

        for enabled in [false, true] {
            let mut body = json!({"messages":original});
            let expected = body.clone();
            assert!(!rewrite_messages_body(
                &headers(&[("user-agent", "claude-cli/2.1.309")]),
                &mut body,
                enabled,
                options(24, 30_000)
            ));
            assert_eq!(body, expected);
        }
    }

    #[test]
    fn tool_result_promotion_preserves_text_beside_image_results() {
        let text = json!({"type":"tool_result","tool_use_id":"text","content":[{"type":"text","text":"keep this"}]});
        let image = messages_image(80, 60, 4);
        let mut messages = vec![
            json!({"role":"user","content":[text.clone(),{"type":"tool_result","tool_use_id":"image","content":[{"type":"text","text":"caption"},image.clone()]}]}),
        ];
        assert!(promote_tool_result_images(&mut messages));
        let blocks = messages[0]["content"].as_array().unwrap();
        assert_eq!(blocks[0], text);
        assert_eq!(blocks[1]["content"][0]["text"], "caption");
        assert_eq!(blocks[2]["text"], "The image the tool returned:");
        assert_eq!(blocks[3], image);
    }

    #[test]
    fn nested_tool_result_images_are_lifted_before_retirement() {
        let headers = headers(&[("user-agent", "claude-cli/2.1.309")]);
        let nested = messages_image(120, 90, 3);
        let mut body = json!({"messages":[
            {"role":"user","content":"first"},
            {"role":"assistant","content":null,"tool_calls":[{"id":"t1","type":"function","function":{"name":"read","arguments":"{}"}}]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"t1","content":[nested]}
            ]},
            {"role":"assistant","content":"answer"},
            {"role":"user","content":"continue"}
        ]});

        assert!(rewrite_messages_body(
            &headers,
            &mut body,
            true,
            options(24, 30_000)
        ));
        let result = &body["messages"][2]["content"].as_array().unwrap();
        assert_eq!(result[0]["type"], "tool_result");
        assert_eq!(result[0]["tool_use_id"], "t1");
        assert!(
            result[0]["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|part| part["type"] != "image")
        );
        assert!(
            result[0]["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|part| part["text"] == "[1 image returned by this tool, shown below]")
        );
        assert_eq!(result[1]["text"], "The image the tool returned:");
        assert!(
            result[2]["text"]
                .as_str()
                .unwrap()
                .contains("Image IMG-001 omitted")
        );
    }

    #[test]
    fn tool_result_image_promotion_is_a_wire_repair_when_context_is_disabled() {
        let headers = headers(&[("user-agent", "python-anthropic/0.49.0")]);
        let mut body = json!({"messages":[
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"t1","content":[
                    messages_image(80, 60, 4)
                ]}
            ]}
        ]});

        assert!(rewrite_messages_body(
            &headers,
            &mut body,
            false,
            options(24, 30_000)
        ));
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "tool_result");
        assert!(
            content[0]["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|part| part["type"] != "image")
        );
        assert_eq!(content[1]["text"], "The image the tool returned:");
        assert_eq!(content[2]["type"], "image");
    }

    #[test]
    fn image_dimensions_read_jpeg_and_webp_headers() {
        let mut jpeg = vec![0_u8; 32];
        jpeg[..4].copy_from_slice(&[0xff, 0xd8, 0xff, 0xc0]);
        jpeg[4..6].copy_from_slice(&17_u16.to_be_bytes());
        jpeg[6] = 8;
        jpeg[7..9].copy_from_slice(&80_u16.to_be_bytes());
        jpeg[9..11].copy_from_slice(&120_u16.to_be_bytes());
        assert_eq!(image_dimensions(&jpeg), (Some(120), Some(80)));

        let mut webp = vec![0_u8; 30];
        webp[..4].copy_from_slice(b"RIFF");
        webp[8..12].copy_from_slice(b"WEBP");
        webp[12..16].copy_from_slice(b"VP8X");
        webp[24..27].copy_from_slice(&[119, 0, 0]);
        webp[27..30].copy_from_slice(&[89, 0, 0]);
        assert_eq!(image_dimensions(&webp), (Some(120), Some(90)));
    }

    #[test]
    fn antigravity_tool_media_note_is_inserted_once_at_the_opener() {
        let headers = headers(&[
            ("x-young-router-client", "antigravity"),
            ("x-young-router-antigravity-tool-media", "3"),
        ]);
        let source = json!({"role":"tool","tool_call_id":"read","content":"{\"text\":\"local\"}"});
        let continuation = json!({"role":"user","content":"continue"});
        let mut body = json!({"messages":[
            {"role":"user","content":[
                {"type":"text","text":"old"},
                antigravity_image(120, 90, 1)
            ]},
            {"role":"assistant","content":null,"tool_calls":[{"id":"read","type":"function","function":{"name":"read_file","arguments":"{}"}}]},
            source.clone(),
            {"role":"user","content":[
                {"type":"text","text":"Supplemental figures"},
                antigravity_image(120, 90, 2)
            ]},
            continuation.clone()
        ]});

        assert!(rewrite_antigravity_body(
            &headers,
            &mut body,
            true,
            options(24, 30_000)
        ));
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[2], source);
        assert_eq!(messages[4], continuation);
        let replay = body.to_string();
        assert!(replay.contains("Image IMG-001 omitted"));
        assert!(replay.contains("Image IMG-002 omitted"));
        assert_eq!(replay.matches("need IMG-").count(), 1);
        let opener = messages[0]["content"].as_array().unwrap();
        assert_eq!(opener.last().unwrap()["text"], ANTIGRAVITY_ASK_NOTE_EN);
    }

    #[test]
    fn antigravity_one_turn_tool_window_keeps_upload_first_and_newest_tools() {
        let headers = headers(&[
            ("x-young-router-client", "antigravity"),
            ("x-young-router-antigravity-tool-media", "3,6"),
        ]);
        let upload = antigravity_image(120, 90, 1);
        let batch: Vec<Value> = (2..=9)
            .map(|seed| antigravity_image(120, 90, seed))
            .collect();
        let fresh = antigravity_image(120, 90, 10);
        let call = |id: &str| json!({"role":"assistant","content":null,"tool_calls":[{"id":id,"type":"function","function":{"name":"capture","arguments":"{}"}}]});
        let result = |id: &str| json!({"role":"tool","tool_call_id":id,"content":"{}"});
        let mut batch_content = vec![json!({"type":"text","text":"old screenshots"})];
        batch_content.extend(batch.clone());
        let mut fresh_content = vec![json!({"type":"text","text":"new screenshot"})];
        fresh_content.push(fresh.clone());
        let mut body = json!({"messages":[
            {"role":"user","content":[{"type":"text","text":"inspect"},upload.clone()]},
            call("first"),
            result("first"),
            {"role":"user","content":batch_content},
            call("second"),
            result("second"),
            {"role":"user","content":fresh_content}
        ]});

        assert!(rewrite_antigravity_body(
            &headers,
            &mut body,
            true,
            options(2, 30_000)
        ));
        let messages = body["messages"].as_array().unwrap();
        let images: Vec<Value> = messages
            .iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .filter(|part| part["type"] == "image_url")
            .cloned()
            .collect();
        assert_eq!(
            images,
            vec![upload, batch[0].clone(), batch[7].clone(), fresh]
        );
        assert!(
            messages[3]["content"][3]["text"]
                .as_str()
                .unwrap()
                .contains("[Image IMG-003 omitted")
        );
        assert_eq!(
            messages[0]["content"].as_array().unwrap().last().unwrap()["text"],
            ANTIGRAVITY_ASK_NOTE_EN
        );
    }

    #[test]
    fn ask_rewrites_require_client_evidence_and_the_enabled_switch() {
        let mut body = json!({"messages":[
            {"role":"user","content":[{"type":"text","text":"first"},messages_image(120, 90, 1)]},
            {"role":"assistant","content":"ok"},
            {"role":"user","content":"second"}
        ]});
        let original = body.clone();
        let generic = headers(&[("user-agent", "python-anthropic/0.49.0")]);
        assert!(!rewrite_messages_body(
            &generic,
            &mut body,
            true,
            options(24, 30_000)
        ));
        assert_eq!(body, original);
        let claude = headers(&[("user-agent", "claude-cli/2.1.309")]);
        assert!(!rewrite_messages_body(
            &claude,
            &mut body,
            false,
            options(24, 30_000)
        ));
        assert_eq!(body, original);

        let antigravity = headers(&[("x-young-router-client", "antigravity")]);
        assert!(!rewrite_antigravity_body(
            &antigravity,
            &mut body,
            false,
            options(24, 30_000)
        ));
        assert_eq!(body, original);
        let other = headers(&[("user-agent", "openai-python/2.0.0")]);
        assert!(!rewrite_antigravity_body(
            &other,
            &mut body,
            true,
            options(24, 30_000)
        ));
        assert_eq!(body, original);
    }

    fn response_image(width: u32, height: u32, seed: u8) -> Value {
        json!({
            "type":"input_image",
            "image_url":format!("data:image/png;base64,{}", image_base64(width, height, seed))
        })
    }

    fn response_user(text: &str, images: Vec<Value>) -> Value {
        let mut content = vec![json!({"type":"input_text","text":text})];
        content.extend(images);
        json!({"type":"message","role":"user","content":content})
    }

    fn response_assistant(text: &str) -> Value {
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
    }

    fn rewrite_response(
        body: &mut Value,
        options: RewriteOptions,
        automatic: bool,
        selection: &ImageSelection,
    ) -> bool {
        rewrite_responses_body(
            body,
            options,
            automatic,
            "tool",
            selection,
            &StoredImageFiles::default(),
        )
    }

    #[test]
    fn responses_rewrite_keeps_current_upload_and_emits_exact_developer_note() {
        let old = response_image(120, 90, 1);
        let newest = response_image(60, 40, 2);
        let mut body = json!({"input":[
            response_user("第一轮", vec![old]),
            response_assistant("ok"),
            response_user("第二轮", vec![newest.clone()])
        ]});

        assert!(rewrite_response(
            &mut body,
            options(24, 30_000),
            true,
            &ImageSelection::default()
        ));

        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 4);
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"][0]["text"], CODEX_AUTO_NOTE_ZH);
        assert_eq!(
            input[1]["content"][1]["text"],
            "[图片 IMG-001 已省略｜未命名｜用户上传｜第 1 轮｜120×90]\n需要原图时调用 view_image_by_id，传入“IMG-001”。"
        );
        let newest_parts = input[3]["content"].as_array().unwrap();
        assert_eq!(
            newest_parts[1]["text"],
            "[图片 IMG-002 已提供｜未命名｜用户上传｜第 2 轮｜60×40]"
        );
        assert_eq!(newest_parts[2], newest);
    }

    #[test]
    fn responses_min_bytes_and_keep_recent_control_retirement() {
        let first = response_image(120, 90, 1);
        let second = response_image(80, 60, 2);
        let mut body = json!({"input":[
            response_user("第一轮", vec![first]),
            response_assistant("ok"),
            response_user("第二轮", vec![second]),
            response_assistant("ok"),
            response_user("第三轮", vec![])
        ]});
        let unchanged = body.clone();
        let mut huge = options(24, 30_000);
        huge.min_bytes = 1_000_000;
        assert!(!rewrite_response(
            &mut body,
            huge,
            true,
            &ImageSelection::default()
        ));
        assert_eq!(body, unchanged);

        let mut keep_one = options(24, 30_000);
        keep_one.keep_recent = 1;
        assert!(rewrite_response(
            &mut body,
            keep_one,
            true,
            &ImageSelection::default()
        ));
        let input = body["input"].as_array().unwrap();
        assert!(
            input[1]["content"][1]["text"]
                .as_str()
                .unwrap()
                .contains("IMG-001 已省略")
        );
        let second_turn = input[3]["content"].as_array().unwrap();
        assert_eq!(
            second_turn[1]["text"],
            "[图片 IMG-002 已提供｜未命名｜用户上传｜第 2 轮｜80×60]"
        );
        assert_eq!(second_turn[2]["type"], "input_image");
    }

    #[test]
    fn responses_duplicate_keeps_the_oldest_copy_as_a_stable_anchor() {
        let first = response_image(120, 90, 7);
        let duplicate = response_image(120, 90, 7);
        let mut body = json!({"input":[
            response_user("第一轮", vec![first.clone()]),
            response_assistant("ok"),
            response_user("第二轮", vec![duplicate]),
            response_assistant("ok"),
            response_user("第三轮", vec![])
        ]});

        assert!(rewrite_response(
            &mut body,
            options(24, 30_000),
            true,
            &ImageSelection::default()
        ));
        let input = body["input"].as_array().unwrap();
        let serialized = serde_json::to_string(input).unwrap();
        assert_eq!(serialized.matches("input_image").count(), 1, "{serialized}");
        assert!(serialized.contains(&first["image_url"].as_str().unwrap().to_owned()));
        assert!(
            input[3]["content"][1]["text"]
                .as_str()
                .unwrap()
                .contains("图片 IMG-002 未重复提供")
        );
        assert!(
            input[3]["content"][1]["text"]
                .as_str()
                .unwrap()
                .contains("IMG-001")
        );
    }

    #[test]
    fn responses_seen_current_tool_images_use_anchor_and_visible_window() {
        let tool = |seed: u8| {
            json!({
                "type":"function_call_output",
                "call_id":"c",
                "output":[response_image(80, 60, seed)]
            })
        };
        let first = tool(1);
        let middle = tool(2);
        let newest = tool(3);
        let mut body = json!({"input":[
            response_user("任务", vec![]),
            first.clone(),
            middle,
            response_assistant("first answer"),
            newest.clone()
        ]});

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("runtime-settings.env"), "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_VISIBLE_PICTURES=1\nYOUNG_ROUTER_CODEX_IMAGE_CONTEXT_VISIBLE_TOKENS=100\nYOUNG_ROUTER_CODEX_IMAGE_CONTEXT_MIN_BYTES=0\n").unwrap();
        let runtime = crate::runtime::Runtime::open(root.path()).unwrap();
        let options = RewriteOptions::from_settings(&runtime);
        assert_eq!(options.visible_tokens, 100);
        assert_eq!(options.visible_pictures, 1);
        assert!(rewrite_response(
            &mut body,
            options,
            true,
            &ImageSelection::default()
        ));
        let input = body["input"].as_array().unwrap();
        let serialized = serde_json::to_string(input).unwrap();
        assert_eq!(serialized.matches("input_image").count(), 2, "{serialized}");
        assert!(serialized.contains(&first["output"][0]["image_url"].as_str().unwrap().to_owned()));
        assert!(
            serialized.contains(
                &newest["output"][0]["image_url"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            )
        );
        assert!(serialized.contains("IMG-002 omitted"));
    }

    #[test]
    fn responses_manual_selection_honors_unchecked_and_pinned_ids() {
        let mut body = json!({"input":[
            response_user("first", vec![response_image(4, 4, 1)]),
            response_assistant("ok"),
            response_user("second", vec![])
        ]});
        assert!(!rewrite_response(
            &mut body,
            options(24, 30_000),
            false,
            &ImageSelection::default()
        ));
        let mut unchecked = ImageSelection::default();
        unchecked.unchecked.insert("IMG-001".into());
        let mut unchecked_body = body.clone();
        assert!(rewrite_response(
            &mut unchecked_body,
            options(24, 30_000),
            false,
            &unchecked
        ));
        let text = unchecked_body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["content"].as_array())
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains(CODEX_MANUAL_NOTE_EN));
        assert!(text.contains("To look again, reply \"need IMG-001\""));

        let mut pinned = ImageSelection::default();
        pinned.pinned.insert("IMG-001".into());
        assert!(!rewrite_response(
            &mut body,
            options(24, 30_000),
            true,
            &pinned
        ));
    }

    #[test]
    fn responses_scan_preserves_fetched_copy_ids_and_upload_labels() {
        let raw = image_base64(40, 30, 1);
        let data = format!("data:image/png;base64,{raw}");
        let items = vec![
            json!({"type":"message","role":"user","content":[
                {"type":"input_text","text":"<image name=[Image #1] path=\"/tmp/a.png\">"},
                {"type":"input_image","image_url":data},
                {"type":"input_text","text":"</image>"}
            ]}),
            json!({"type":"function_call_output","call_id":"c","output":[
                {"type":"input_text","text":"[图片 IMG-001 取回的原图｜未命名｜用户上传｜第 1 轮｜40×30]"},
                {"type":"input_image","image_url":format!("data:image/png;base64,{raw}")}
            ]}),
        ];
        let found = scan_response_images(&items, &StoredImageFiles::default());
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id, "IMG-001");
        assert_eq!(found[0].open_tag, Some(0));
        assert_eq!(found[0].close_tag, Some(2));
        assert_eq!(found[0].name.as_deref(), Some("[Image #1]"));
        assert_eq!(found[1].id, "IMG-001");
        assert_eq!(found[1].copy_of.as_deref(), Some("IMG-001"));
    }

    #[test]
    fn responses_path_mode_names_the_cached_original_file() {
        let path = "/tmp/young-router-cache/files/thread/IMG-001.png";
        let mut files = StoredImageFiles::default();
        files.insert("IMG-001".into(), path.into());
        let mut body = json!({"input":[
            response_user("第一轮", vec![response_image(120, 90, 1)]),
            response_assistant("ok"),
            response_user("第二轮", vec![])
        ]});

        assert!(rewrite_responses_body(
            &mut body,
            options(24, 30_000),
            true,
            "file",
            &ImageSelection::default(),
            &files,
        ));
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(serialized.contains(&serde_json::to_string(CODEX_AUTO_FILE_NOTE_ZH).unwrap()));
        assert!(serialized.contains("需要原图时调用 view_image"));
        assert!(serialized.contains(path));
        assert!(!serialized.contains("view_image_by_id"));
    }

    #[test]
    fn forced_size_repair_ignores_the_normal_visible_window() {
        let tool = |seed| {
            json!({
                "type":"function_call_output",
                "call_id":format!("c{seed}"),
                "output":[response_image(80, 60, seed)]
            })
        };
        let mut body = json!({"input":[
            response_user("task", vec![]),
            tool(1),
            tool(2),
            response_assistant("answer"),
            tool(3),
        ]});
        let unchanged = body.clone();
        assert!(!rewrite_responses_body(
            &mut body,
            options(24, 30_000),
            true,
            "tool",
            &ImageSelection::default(),
            &StoredImageFiles::default(),
        ));
        assert_eq!(body, unchanged);

        let mut forced = options(24, 30_000);
        forced.forced = true;
        assert!(rewrite_responses_body(
            &mut body,
            forced,
            true,
            "tool",
            &ImageSelection::default(),
            &StoredImageFiles::default(),
        ));
        let serialized = body.to_string();
        assert_eq!(serialized.matches("input_image").count(), 2);
        assert!(serialized.contains("IMG-002 omitted"));
        assert!(serialized.contains("IMG-001 provided"));
        assert!(serialized.contains("IMG-003 provided"));
    }

    #[test]
    fn forced_messages_repair_keeps_upload_and_first_tool_image() {
        let headers = headers(&[("user-agent", "claude-cli/2.1.309 (external, cli)")]);
        let mut body = json!({"messages":[
            {"role":"user","content":[{"type":"text","text":"inspect"}]},
            {"role":"assistant","content":[
                {"type":"tool_use","id":"read","name":"Read","input":{"path":"a"}}
            ]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"read","content":"ok"},
                messages_image(120, 90, 1),
                messages_image(120, 90, 2)
            ]},
            {"role":"assistant","content":[{"type":"text","text":"seen"}]}
        ]});
        let unchanged = body.clone();
        assert!(!rewrite_messages_body(
            &headers,
            &mut body,
            true,
            options(24, 30_000)
        ));
        assert_eq!(body, unchanged);

        let mut forced = options(24, 30_000);
        forced.forced = true;
        assert!(rewrite_messages_body(&headers, &mut body, true, forced));
        let serialized = body.to_string();
        assert_eq!(serialized.matches("\"type\":\"image\"").count(), 1);
        assert!(
            serialized.contains("Image IMG-001 provided"),
            "{serialized}"
        );
        assert!(serialized.contains("Image IMG-002 omitted"));
        assert!(serialized.contains("need IMG-002"));
    }

    #[test]
    fn responses_path_note_matches_the_original_and_falls_back_when_file_is_missing() {
        let mut body = json!({"input":[
            response_user("第一轮", vec![response_image(120, 90, 1)]),
            response_assistant("ok"),
            response_user("第二轮", vec![])
        ]});
        assert!(rewrite_responses_body(
            &mut body,
            options(24, 30_000),
            true,
            "file",
            &ImageSelection::default(),
            &StoredImageFiles::default(),
        ));
        let note = body["input"][0]["content"][0]["text"].as_str().unwrap();
        assert_eq!(note, CODEX_AUTO_FILE_NOTE_ZH);
        let placeholder = body["input"][1]["content"][1]["text"].as_str().unwrap();
        assert!(placeholder.contains("需要重看时，在回复里写“需要 IMG-001”。"));
        assert!(!placeholder.contains("view_image，传入"));

        let mut english = json!({"input":[
            response_user("first", vec![response_image(120, 90, 1)]),
            response_assistant("ok"),
            response_user("second", vec![])
        ]});
        assert!(rewrite_responses_body(
            &mut english,
            options(24, 30_000),
            true,
            "file",
            &ImageSelection::default(),
            &StoredImageFiles::default(),
        ));
        assert_eq!(
            english["input"][0]["content"][0]["text"].as_str(),
            Some(CODEX_AUTO_FILE_NOTE_EN)
        );
    }

    #[test]
    fn view_image_tool_results_copy_the_cached_image_id() {
        let path = "/tmp/young-router-cache/files/thread/IMG-001.png";
        let mut files = StoredImageFiles::default();
        files.insert("IMG-001".into(), path.into());
        let items = vec![
            response_user("先看原图", vec![response_image(40, 30, 1)]),
            json!({
                "type":"function_call",
                "name":"view_image",
                "call_id":"view-function",
                "arguments":json!({"path":path}).to_string()
            }),
            json!({
                "type":"function_call_output",
                "call_id":"view-function",
                "output":[response_image(40, 30, 9)]
            }),
            json!({
                "type":"custom_tool_call",
                "name":"view_image",
                "call_id":"view-custom",
                "arguments":{"path":format!("\"{path}\"")}
            }),
            json!({
                "type":"function_call_output",
                "call_id":"view-custom",
                "output":[response_image(40, 30, 8)]
            }),
            response_user("new", vec![response_image(40, 30, 7)]),
        ];

        let found = scan_response_images(&items, &files);
        assert_eq!(found.len(), 4);
        assert_eq!(found[0].id, "IMG-001");
        assert_eq!(found[1].id, "IMG-001");
        assert_eq!(found[1].copy_of.as_deref(), Some("IMG-001"));
        assert_eq!(found[2].id, "IMG-001");
        assert_eq!(found[2].copy_of.as_deref(), Some("IMG-001"));
        assert_eq!(found[3].id, "IMG-002");
        assert_eq!(found[3].copy_of, None);
    }

    #[test]
    fn replay_cache_writes_image_files_and_reads_their_paths() {
        let root = tempfile::tempdir().unwrap();
        let items = vec![response_user("one", vec![response_image(40, 30, 1)])];
        let scanned = scan_response_images(&items, &StoredImageFiles::default());
        write_replay_cache(root.path(), "thread-1", "en", &scanned);

        let files = stored_image_files(root.path(), "thread-1");
        let path = files.path_for("IMG-001").expect("cached file path");
        assert!(path.ends_with("files/thread-1/IMG-001.png"));
        assert_eq!(fs::read(path).unwrap(), scanned[0].raw);

        let followup = vec![
            json!({
                "type":"custom_tool_call",
                "name":"view_image",
                "call_id":"call-1",
                "arguments":{"path":path}
            }),
            json!({
                "type":"function_call_output",
                "call_id":"call-1",
                "output":[response_image(40, 30, 9)]
            }),
        ];
        let found = scan_response_images(&followup, &files);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "IMG-001");
        assert_eq!(found[0].copy_of.as_deref(), Some("IMG-001"));
    }

    #[test]
    fn opening_the_cached_file_keeps_the_original_id_on_the_following_replay() {
        let root = tempfile::tempdir().unwrap();
        let first = vec![response_user("one", vec![response_image(40, 30, 1)])];
        let first_scan = scan_response_images(&first, &StoredImageFiles::default());
        write_replay_cache(root.path(), "thread-view", "en", &first_scan);

        let old_files = stored_image_files(root.path(), "thread-view");
        let old_path = old_files.path_for("IMG-001").unwrap();
        let second = vec![
            response_user("one", vec![response_image(40, 30, 1)]),
            json!({
                "type":"function_call",
                "name":"view_image",
                "call_id":"call-view",
                "arguments":{"path":old_path}
            }),
            json!({
                "type":"function_call_output",
                "call_id":"call-view",
                "output":[response_image(40, 30, 9)]
            }),
        ];
        let second_scan = scan_response_images(&second, &old_files);
        assert_eq!(second_scan.len(), 2);
        assert_eq!(second_scan[1].id, "IMG-001");
        assert_eq!(second_scan[1].copy_of.as_deref(), Some("IMG-001"));
        write_replay_cache(root.path(), "thread-view", "en", &second_scan);

        let saved: Value =
            serde_json::from_slice(&fs::read(root.path().join("thread-view.json")).unwrap())
                .unwrap();
        let ids = saved["images"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|image| image["id"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["IMG-001", "IMG-001"]);
        assert_eq!(
            fs::read(root.path().join("files/thread-view/IMG-002.png"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn responses_rewrite_replaces_tagged_upload_as_one_placeholder() {
        let data = format!("data:image/png;base64,{}", image_base64(120, 90, 1));
        let mut body = json!({"input":[
            {"type":"message","role":"user","content":[
                {"type":"input_text","text":"<image name=[Image #1] path=\"/tmp/a.png\">"},
                {"type":"input_image","image_url":data},
                {"type":"input_text","text":"</image>"}
            ]},
            response_assistant("ok"),
            response_user("next", vec![])
        ]});
        assert!(rewrite_response(
            &mut body,
            options(24, 30_000),
            true,
            &ImageSelection::default()
        ));
        let content = body["input"][1]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert!(
            content[0]["text"]
                .as_str()
                .unwrap()
                .contains("([Image #1])")
        );
        assert!(content[0]["text"].as_str().unwrap().contains("120×90"));
    }

    #[test]
    fn auto_fetch_kind_uses_client_documents_remote_boundaries_and_endpoint_marker() {
        assert_eq!(auto_fetch_kind(true, false, false), "file");
        assert_eq!(auto_fetch_kind(true, false, true), "file");
        assert_eq!(auto_fetch_kind(true, true, false), "ask");
        assert_eq!(auto_fetch_kind(true, true, true), "tool");
        assert_eq!(auto_fetch_kind(false, false, false), "ask");
        assert_eq!(auto_fetch_kind(false, false, true), "tool");
        assert_eq!(auto_fetch_kind(false, true, false), "ask");
        assert_eq!(auto_fetch_kind(false, true, true), "tool");
    }

    #[test]
    fn fetch_mode_normalizes_settings_and_endpoint_marker_is_rooted_in_the_cache() {
        assert_eq!(normalized_fetch_mode(None), "auto");
        assert_eq!(normalized_fetch_mode(Some(" PATH ")), "path");
        assert_eq!(normalized_fetch_mode(Some("StDiO")), "stdio");
        assert_eq!(normalized_fetch_mode(Some("unknown")), "auto");

        let root = tempfile::tempdir().unwrap();
        assert!(!endpoint_served(root.path()));
        mark_endpoint_served(root.path());
        assert!(endpoint_served(root.path()));
        let stamp = fs::read_to_string(root.path().join("endpoint-served")).unwrap();
        assert!(stamp.parse::<u64>().unwrap() > 0);
    }
}
