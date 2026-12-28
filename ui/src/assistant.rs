use crate::Api;
use crate::SemiboldText;
use crate::providers::{NativeButtonKind, native_action_button, native_tight_button_width};
use crate::record_child_viewport;
use crate::settings::{
    DecisionResult, SecretField, SecretOutcome, decision_buttons, native_text_field,
    settings_field_row, show_decision_viewport, switch,
};
use crate::theme::{ThemeTokens, WARNING};
use eframe::egui::{self, Color32, RichText, TextEdit, Ui, Vec2};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use web_time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Default)]
pub(crate) struct Assistant {
    client: String,
    files: Option<Vec<Value>>,
    files_pending: Option<u64>,
    files_error: Option<String>,
    selected: Option<String>,
    document: Document,
    saved: HashMap<String, (Option<String>, Document)>,
    action_pending: Option<u64>,
    claude_request: Option<(u64, bool)>,
    claude_refresh: Option<bool>,
    action_domains: Vec<String>,
    apply_pending: Option<u64>,
    error: Option<String>,
    editor_open: bool,
    pending_edit: Option<Value>,
    direct: HashMap<String, DirectApi>,
    plugin: PluginState,
    files_generation: u64,
    pending_action: Option<&'static str>,
    pending_feature: Option<(String, bool)>,
    open_direct_after_refresh: Option<String>,
    apply_open_direct: Option<String>,
    leave_after_plugin_disable: bool,
    editor_confirm_discard: bool,
    editor_footer_status: Option<String>,
    editor_close_after_apply: bool,
    antigravity_apply_pending: bool,
}

#[derive(Default)]
struct Document {
    pending: Option<(u64, PendingKind)>,
    text: String,
    original: String,
    token: String,
    revision: Option<u64>,
    domain: String,
    name: String,
    failed: bool,
}

#[derive(Clone, Copy, Default)]
enum PendingKind {
    #[default]
    Read,
    Save,
}

#[derive(Default)]
struct DirectApi {
    open: bool,
    pending: Option<u64>,
    error: Option<String>,
    base_url: String,
    model: String,
    catalog: String,
    auth_mode: String,
    key: SecretField,
    key_target: String,
    saving: bool,
    save_dirty: bool,
    baseline_base_url: String,
    baseline_model: String,
    baseline_catalog: String,
    baseline_auth_mode: String,
    key_edited: bool,
    key_reset: bool,
    last_snapshot_poll: Option<f64>,
    baseline_fingerprint: Value,
    fitted_height: f32,
    footer_height: f32,
}

#[derive(Default)]
struct PluginState {
    state: Option<Value>,
    pending: Option<(u64, String)>,
    error: Option<String>,
    seen: Option<(u64, u64)>,
    status_keep_error: Option<String>,
    offer: bool,
    offer_requested: bool,
    install_confirm: bool,
}

static DIRECT_API_GENERATION: AtomicU64 = AtomicU64::new(0);

const DIRECT_API_WIDTH: f32 = 540.;
const DIRECT_API_INITIAL_HEIGHT: f32 = 316.;
const DIRECT_API_MIN_HEIGHT: f32 = 300.;
const DIRECT_API_MAX_HEIGHT: f32 = 760.;
const DIRECT_API_CHROME_HEIGHT: f32 = 46.;
const DIRECT_API_OUTER_VERTICAL: f32 = 18.;
const DIRECT_API_POLL_SECONDS: f64 = 10.;

type ToggleRow = (String, bool, String, String, String, String);

/// One client document row: the pane's own rhythm, its lead, and the column
/// the edit action keeps on every row.
const FILE_ROW_HEIGHT: f32 = 44.;
const FILE_ROW_GAP: f32 = 14.;
const FILE_ROW_LEAD: f32 = 8.;
const FILE_ROW_ACTION_WIDTH: f32 = 92.;
const FILE_ROW_ACTION_HEIGHT: f32 = 20.;
const FILE_ROW_NOTE_GAP: f32 = 10.;
fn new_direct_api_target(client: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = DIRECT_API_GENERATION.fetch_add(1, Ordering::Relaxed);
    format!("direct-api-{client}-{nanos}-{sequence}")
}

fn client_hint(client: &str, en: bool) -> &'static str {
    match (client, en) {
        ("codex", false) => "Codex 配置与身份验证",
        ("codex", true) => "Codex configuration and authentication",
        ("claude", false) => "Claude Code 用户设置与 Claude Desktop 第三方推理、开发者设置",
        ("claude", true) => {
            "Claude Code user settings, and Claude Desktop third-party inference and developer settings"
        }
        ("antigravity", false) => "Antigravity 应用与命令行的设置文档",
        ("antigravity", true) => "Antigravity App and CLI settings document",
        ("pi", false) => "全局设置、模型与登录凭据",
        ("pi", true) => "Global settings, models, and credentials",
        ("dsh", false) => "DSH 命令行与桌面版设置 · DSH_HOME",
        ("dsh", true) => "DSH CLI and desktop settings · DSH_HOME",
        ("opencode", false) => "全局配置；登录凭据由 OpenCode 管理",
        ("opencode", true) => "Global config; credentials are managed by OpenCode",
        (_, false) => "客户端配置文件与连接设置",
        (_, true) => "Client configuration files and connection settings",
    }
}

fn local_url(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    value.starts_with("http://127.0.0.1")
        || value.starts_with("http://localhost")
        || value.starts_with("http://[::1]")
}

/// The row's own state line: only a document the app could not find states
/// anything, and it says the same thing the client note does.
fn file_row_note(en: bool, exists: bool) -> Option<&'static str> {
    if exists {
        return None;
    }
    Some(if en { "Not found" } else { "未找到" })
}

/// A row action's accessible name: the button's own title, then the document
/// it acts on. The field row's reveal control names the platform file manager.
fn file_row_action_label(title: &str, display_path: &str) -> String {
    format!("{title}: {display_path}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditorLanguage {
    Json,
    Yaml,
    Toml,
    Text,
}

impl EditorLanguage {
    fn from_file(file: &Value) -> Self {
        match file["language"].as_str().unwrap_or_default() {
            "json" | "jsonc" => return Self::Json,
            "yaml" => return Self::Yaml,
            "toml" => return Self::Toml,
            "text" => return Self::Text,
            _ => {}
        }
        let name = file["name"]
            .as_str()
            .or_else(|| file["display_path"].as_str())
            .unwrap_or_default();
        match Path::new(name).extension().and_then(|value| value.to_str()) {
            Some(extension) if extension.eq_ignore_ascii_case("json") => Self::Json,
            Some(extension) if extension.eq_ignore_ascii_case("jsonc") => Self::Json,
            Some(extension)
                if extension.eq_ignore_ascii_case("yaml")
                    || extension.eq_ignore_ascii_case("yml") =>
            {
                Self::Yaml
            }
            Some(extension) if extension.eq_ignore_ascii_case("toml") => Self::Toml,
            _ => Self::Text,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyntaxKind {
    Variable,
    String,
    Escape,
    Number,
    Boolean,
    Comment,
    Keyword,
    Operator,
    MetaTag,
    ListMarkup,
    Constant,
}

fn editor_ink() -> Color32 {
    Color32::from_rgb(32, 33, 36)
}

fn syntax_color(kind: SyntaxKind) -> Color32 {
    // Ace textmate colors, with the surrounding page's foreground for plain text.
    match kind {
        SyntaxKind::Variable => Color32::from_rgb(49, 132, 149),
        SyntaxKind::String => Color32::from_rgb(3, 106, 7),
        SyntaxKind::Escape => Color32::from_rgb(88, 92, 246),
        SyntaxKind::Number => Color32::from_rgb(0, 0, 205),
        SyntaxKind::Boolean => Color32::from_rgb(88, 92, 246),
        SyntaxKind::Comment => Color32::from_rgb(76, 136, 107),
        SyntaxKind::Keyword => Color32::from_rgb(0, 0, 255),
        SyntaxKind::Operator => Color32::from_rgb(104, 118, 135),
        SyntaxKind::MetaTag => Color32::from_rgb(0, 22, 142),
        SyntaxKind::ListMarkup => Color32::from_rgb(185, 6, 144),
        SyntaxKind::Constant => Color32::from_rgb(197, 6, 11),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SyntaxSpan {
    start: usize,
    end: usize,
    kind: SyntaxKind,
}

fn add_syntax_span(spans: &mut Vec<SyntaxSpan>, start: usize, end: usize, kind: SyntaxKind) {
    if end <= start {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.end == start
        && last.kind == kind
    {
        last.end = end;
        return;
    }
    spans.push(SyntaxSpan { start, end, kind });
}

fn is_identifier_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$' || byte >= 0x80
}

fn is_identifier_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn advance_char(bytes: &[u8], index: usize) -> usize {
    if index >= bytes.len() {
        return index;
    }
    let width = if bytes[index] < 0x80 {
        1
    } else if bytes[index] < 0xE0 {
        2
    } else if bytes[index] < 0xF0 {
        3
    } else {
        4
    };
    (index + width).min(bytes.len())
}

fn find_bytes(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from >= bytes.len() {
        return None;
    }
    bytes[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

fn word_ends(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && is_word_byte(bytes[end]) {
        end += 1;
    }
    end
}

fn scan_number(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    let mut index = start;
    if index < len && matches!(bytes[index], b'+' | b'-') {
        if index + 1 >= len
            || (!bytes[index + 1].is_ascii_digit()
                && bytes[index + 1] != b'.'
                && bytes[index + 1] != b'i')
        {
            return None;
        }
        index += 1;
    }
    if index + 2 <= len && bytes[index] == b'0' && matches!(bytes.get(index + 1), Some(b'x' | b'X'))
    {
        index += 2;
        let digits = index;
        while index < len && bytes[index].is_ascii_hexdigit() {
            index += 1;
        }
        if index > digits {
            return Some(index);
        }
        return None;
    }
    let digits = index;
    while index < len
        && (bytes[index].is_ascii_digit() || bytes[index] == b'_')
        && bytes[index] != b'_'
    {
        index += 1;
    }
    while index < len && bytes[index] == b'_' {
        index += 1;
        while index < len && bytes[index].is_ascii_digit() {
            index += 1;
        }
    }
    if index == digits {
        return None;
    }
    if index < len && bytes[index] == b'.' {
        index += 1;
        while index < len
            && (bytes[index].is_ascii_digit()
                || bytes[index] == b'_'
                || is_identifier_continue(bytes[index]))
        {
            index += 1;
        }
    }
    if index < len && matches!(bytes[index], b'e' | b'E') {
        let exponent = index;
        index += 1;
        if index < len && matches!(bytes[index], b'+' | b'-') {
            index += 1;
        }
        let exponent_digits = index;
        while index < len && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == exponent_digits {
            index = exponent;
        }
    }
    if index < len && is_identifier_continue(bytes[index]) {
        None
    } else {
        Some(index)
    }
}

fn emit_quoted_string(
    spans: &mut Vec<SyntaxSpan>,
    base: usize,
    line: &str,
    start: usize,
    end: usize,
    split_escapes: bool,
) {
    if !split_escapes {
        add_syntax_span(spans, base + start, base + end, SyntaxKind::String);
        return;
    }
    let bytes = line.as_bytes();
    let mut cursor = start;
    let mut plain = start;
    while cursor < end {
        if bytes[cursor] == b'\\' && cursor + 1 < end {
            let mut escape_end = cursor + 2;
            if bytes[cursor + 1] == b'u' && cursor + 6 <= end {
                escape_end = cursor + 6;
            } else if bytes[cursor + 1] == b'x' && cursor + 4 <= end {
                escape_end = cursor + 4;
            }
            add_syntax_span(spans, base + plain, base + cursor, SyntaxKind::String);
            add_syntax_span(spans, base + cursor, base + escape_end, SyntaxKind::Escape);
            cursor = escape_end;
            plain = escape_end;
        } else {
            cursor = advance_char(bytes, cursor);
        }
    }
    add_syntax_span(spans, base + plain, base + end, SyntaxKind::String);
}

fn scan_quoted(bytes: &[u8], start: usize, quote: u8) -> (usize, bool) {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == b'\\' && quote == b'"' {
            index += 1;
            if index < bytes.len() {
                index = advance_char(bytes, index);
            }
            continue;
        }
        if bytes[index] == quote {
            return (index + 1, true);
        }
        index = advance_char(bytes, index);
    }
    (bytes.len(), false)
}

fn lex_json(text: &str, spans: &mut Vec<SyntaxSpan>) {
    let mut offset = 0;
    let mut in_block_comment = false;
    for raw in text.split_inclusive('\n') {
        let line = raw
            .strip_suffix('\n')
            .unwrap_or(raw)
            .strip_suffix('\r')
            .unwrap_or_else(|| raw.strip_suffix('\n').unwrap_or(raw));
        let bytes = line.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if in_block_comment {
                if let Some(close) = find_bytes(bytes, index, b"*/") {
                    add_syntax_span(
                        spans,
                        offset + index,
                        offset + close + 2,
                        SyntaxKind::Comment,
                    );
                    index = close + 2;
                    in_block_comment = false;
                } else {
                    add_syntax_span(
                        spans,
                        offset + index,
                        offset + bytes.len(),
                        SyntaxKind::Comment,
                    );
                    index = bytes.len();
                }
                continue;
            }
            if bytes[index].is_ascii_whitespace() {
                index += 1;
                continue;
            }
            if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'/') {
                add_syntax_span(
                    spans,
                    offset + index,
                    offset + bytes.len(),
                    SyntaxKind::Comment,
                );
                break;
            }
            if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
                if let Some(close) = find_bytes(bytes, index + 2, b"*/") {
                    add_syntax_span(
                        spans,
                        offset + index,
                        offset + close + 2,
                        SyntaxKind::Comment,
                    );
                    index = close + 2;
                } else {
                    add_syntax_span(
                        spans,
                        offset + index,
                        offset + bytes.len(),
                        SyntaxKind::Comment,
                    );
                    in_block_comment = true;
                    index = bytes.len();
                }
                continue;
            }
            if bytes[index] == b'"' {
                let (end, _) = scan_quoted(bytes, index, b'"');
                let mut after = end;
                while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                    after += 1;
                }
                let is_key = bytes.get(after) == Some(&b':');
                if is_key {
                    add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Variable);
                } else {
                    emit_quoted_string(spans, offset, line, index, end, true);
                }
                index = end;
                continue;
            }
            if bytes[index].is_ascii_digit()
                || (matches!(bytes[index], b'+' | b'-')
                    && bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
            {
                if let Some(end) = scan_number(bytes, index) {
                    add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Number);
                    index = end;
                    continue;
                }
            }
            if is_word_byte(bytes[index]) {
                let end = word_ends(bytes, index);
                if matches!(&line[index..end], "true" | "false") {
                    add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Boolean);
                }
                index = end;
                continue;
            }
            index = advance_char(bytes, index);
        }
        offset += raw.len();
    }
}

fn yaml_boolean(word: &str) -> bool {
    matches!(
        word,
        "true" | "false" | "TRUE" | "FALSE" | "True" | "False" | "yes" | "no"
    )
}

fn lex_yaml(text: &str, spans: &mut Vec<SyntaxSpan>) {
    let mut offset = 0;
    let mut block_scalar_parent: Option<usize> = None;
    for raw in text.split_inclusive('\n') {
        let line = raw
            .strip_suffix('\n')
            .unwrap_or(raw)
            .strip_suffix('\r')
            .unwrap_or_else(|| raw.strip_suffix('\n').unwrap_or(raw));
        let bytes = line.as_bytes();
        let leading = bytes.iter().take_while(|byte| **byte == b' ').count();
        if let Some(parent) = block_scalar_parent {
            if line.trim().is_empty() {
                offset += raw.len();
                continue;
            }
            if leading > parent {
                add_syntax_span(
                    spans,
                    offset + leading,
                    offset + bytes.len(),
                    SyntaxKind::String,
                );
                offset += raw.len();
                continue;
            }
            block_scalar_parent = None;
        }
        let mut index = leading;
        let rest = &line[index..];
        if (rest.starts_with("---") || rest.starts_with("..."))
            && rest[3..].bytes().all(|byte| byte == b' ' || byte == b'\t')
        {
            add_syntax_span(
                spans,
                offset + index,
                offset + index + 3,
                SyntaxKind::ListMarkup,
            );
            index += 3;
        } else if index < bytes.len()
            && matches!(bytes[index], b'-' | b'?')
            && (index + 1 == bytes.len() || bytes[index + 1].is_ascii_whitespace())
        {
            add_syntax_span(
                spans,
                offset + index,
                offset + index + 1,
                SyntaxKind::ListMarkup,
            );
            index += 1;
        }
        while index < bytes.len() {
            if bytes[index].is_ascii_whitespace() {
                index += 1;
                continue;
            }
            if bytes[index] == b'#' && (index == 0 || bytes[index - 1].is_ascii_whitespace()) {
                add_syntax_span(
                    spans,
                    offset + index,
                    offset + bytes.len(),
                    SyntaxKind::Comment,
                );
                break;
            }
            if matches!(bytes[index], b'"' | b'\'') {
                let (end, _) = scan_quoted(bytes, index, bytes[index]);
                add_syntax_span(spans, offset + index, offset + end, SyntaxKind::String);
                index = end;
                continue;
            }
            if is_word_byte(bytes[index]) {
                let end = word_ends(bytes, index);
                let mut colon = end;
                while colon < bytes.len() && bytes[colon].is_ascii_whitespace() {
                    colon += 1;
                }
                if bytes.get(colon) == Some(&b':')
                    && (colon + 1 == bytes.len() || bytes[colon + 1].is_ascii_whitespace())
                {
                    add_syntax_span(spans, offset + index, offset + end, SyntaxKind::MetaTag);
                    add_syntax_span(spans, offset + end, offset + colon + 1, SyntaxKind::Keyword);
                    index = colon + 1;
                    continue;
                }
                if bytes[index].is_ascii_digit()
                    && let Some(end) = scan_number(bytes, index)
                {
                    add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Number);
                    index = end;
                    continue;
                }
                let word = &line[index..end];
                if yaml_boolean(word) {
                    add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Boolean);
                }
                index = end;
                continue;
            }
            if bytes[index] == b'!' && bytes.get(index + 1) == Some(&b'!') {
                let mut end = index + 2;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || matches!(bytes[end], b'_' | b'-' | b'/'))
                {
                    end += 1;
                }
                add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Constant);
                index = end;
                continue;
            }
            if matches!(bytes[index], b'&' | b'*')
                && bytes.get(index + 1).is_some_and(|byte| is_word_byte(*byte))
            {
                let mut end = index + 1;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
                {
                    end += 1;
                }
                add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Boolean);
                index = end;
                continue;
            }
            if bytes[index] == b'<' && bytes.get(index + 1) == Some(&b'<') {
                add_syntax_span(
                    spans,
                    offset + index,
                    offset + index + 2,
                    SyntaxKind::Operator,
                );
                index += 2;
                continue;
            }
            if matches!(bytes[index], b'|' | b'>')
                && (index == 0
                    || bytes[index - 1].is_ascii_whitespace()
                    || bytes[index - 1] == b':')
            {
                let mut end = index + 1;
                while end < bytes.len() && matches!(bytes[end], b'-' | b'+' | b'0'..=b'9') {
                    end += 1;
                }
                add_syntax_span(spans, offset + index, offset + end, SyntaxKind::String);
                let mut trailing = end;
                while trailing < bytes.len() && bytes[trailing].is_ascii_whitespace() {
                    trailing += 1;
                }
                if trailing == bytes.len() || bytes[trailing] == b'#' {
                    block_scalar_parent = Some(leading);
                }
                index = end;
                continue;
            }
            if bytes[index].is_ascii_digit()
                || (matches!(bytes[index], b'+' | b'-' | b'.')
                    && bytes
                        .get(index + 1)
                        .is_some_and(|byte| byte.is_ascii_digit() || matches!(byte, b'i' | b'n')))
                || line[index..].starts_with("NaN")
            {
                if let Some(end) = scan_number(bytes, index) {
                    add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Number);
                    index = end;
                    continue;
                }
            }
            index = advance_char(bytes, index);
        }
        offset += raw.len();
    }
}

fn looks_like_toml_datetime(bytes: &[u8], start: usize) -> bool {
    if start + 20 > bytes.len() {
        return false;
    }
    let Some(slice) = bytes.get(start..start + 20) else {
        return false;
    };
    let digits = |positions: &[usize]| positions.iter().all(|index| slice[*index].is_ascii_digit());
    digits(&[0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18])
        && matches!(&slice[4], b'-')
        && matches!(&slice[7], b'-')
        && slice[10] == b'T'
        && matches!(&slice[13], b':')
        && matches!(&slice[16], b':')
        && slice[19] == b'Z'
}

fn lex_toml(text: &str, spans: &mut Vec<SyntaxSpan>) {
    let mut offset = 0;
    let mut multiline_quote: Option<u8> = None;
    for raw in text.split_inclusive('\n') {
        let line = raw
            .strip_suffix('\n')
            .unwrap_or(raw)
            .strip_suffix('\r')
            .unwrap_or_else(|| raw.strip_suffix('\n').unwrap_or(raw));
        let bytes = line.as_bytes();
        if let Some(quote) = multiline_quote {
            let closing = if quote == b'"' { b"\"\"\"" } else { b"'''" };
            if let Some(end) = find_bytes(bytes, 0, closing) {
                add_syntax_span(spans, offset, offset + end + 3, SyntaxKind::String);
                multiline_quote = None;
                offset += raw.len();
                continue;
            }
            add_syntax_span(spans, offset, offset + bytes.len(), SyntaxKind::String);
            offset += raw.len();
            continue;
        }
        let mut index = bytes.iter().take_while(|byte| **byte == b' ').count();
        if bytes.get(index) == Some(&b'[') {
            let double = bytes.get(index + 1) == Some(&b'[');
            let closing = if double {
                b"]]".as_slice()
            } else {
                b"]".as_slice()
            };
            if let Some(close) = find_bytes(bytes, index + usize::from(double), closing) {
                let end = close + closing.len();
                add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Variable);
                index = end;
            }
        }
        while index < bytes.len() {
            if bytes[index].is_ascii_whitespace() {
                index += 1;
                continue;
            }
            if bytes[index] == b'#' {
                add_syntax_span(
                    spans,
                    offset + index,
                    offset + bytes.len(),
                    SyntaxKind::Comment,
                );
                break;
            }
            if matches!(bytes[index], b'"' | b'\'') {
                let quote = bytes[index];
                let triple = bytes.get(index..index + 3) == Some(&[quote, quote, quote][..]);
                if triple {
                    let closing: &[u8] = if quote == b'"' { b"\"\"\"" } else { b"'''" };
                    if let Some(close) = find_bytes(bytes, index + 3, closing) {
                        let end = close + 3;
                        add_syntax_span(spans, offset + index, offset + end, SyntaxKind::String);
                        index = end;
                    } else {
                        add_syntax_span(
                            spans,
                            offset + index,
                            offset + bytes.len(),
                            SyntaxKind::String,
                        );
                        multiline_quote = Some(quote);
                        break;
                    }
                    continue;
                }
                let (end, _) = scan_quoted(bytes, index, quote);
                emit_quoted_string(spans, offset, line, index, end, quote == b'"');
                index = end;
                continue;
            }
            if is_identifier_start(bytes[index]) {
                let mut end = index + 1;
                while end < bytes.len() && is_identifier_continue(bytes[end]) {
                    end += 1;
                }
                if matches!(&line[index..end], "true" | "false") {
                    add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Boolean);
                }
                index = end;
                continue;
            }
            if bytes[index].is_ascii_digit() || bytes[index] == b'-' {
                if looks_like_toml_datetime(bytes, index) {
                    index += 20;
                    continue;
                }
                if let Some(end) = scan_number(bytes, index) {
                    add_syntax_span(spans, offset + index, offset + end, SyntaxKind::Number);
                    index = end;
                    continue;
                }
            }
            index = advance_char(bytes, index);
        }
        offset += raw.len();
    }
}

fn syntax_spans(text: &str, language: EditorLanguage) -> Vec<SyntaxSpan> {
    let mut spans = Vec::new();
    match language {
        EditorLanguage::Json => lex_json(text, &mut spans),
        EditorLanguage::Yaml => lex_yaml(text, &mut spans),
        EditorLanguage::Toml => lex_toml(text, &mut spans),
        EditorLanguage::Text => {}
    }
    spans.sort_unstable_by_key(|span| (span.start, span.end));
    spans
}

fn editor_font() -> egui::FontId {
    egui::FontId::monospace(if cfg!(target_os = "windows") {
        16.
    } else {
        12.
    })
}

fn editor_line_height() -> f32 {
    if cfg!(target_os = "windows") {
        23.2
    } else {
        18.6
    }
}

pub(crate) fn syntax_layout_job(
    text: &str,
    language: EditorLanguage,
    wrap_width: f32,
) -> egui::text::LayoutJob {
    let font_id = editor_font();
    let line_height = editor_line_height();
    let format = |color: Color32| egui::text::TextFormat {
        font_id: font_id.clone(),
        line_height: Some(line_height),
        color,
        ..Default::default()
    };
    let spans = syntax_spans(text, language);
    if spans.is_empty() {
        let mut job = egui::text::LayoutJob::single_section(text.to_owned(), format(editor_ink()));
        job.wrap.max_width = wrap_width;
        return job;
    }
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = wrap_width;
    let mut cursor = 0;
    for span in spans {
        let start = span.start.max(cursor).min(text.len());
        let end = span.end.max(start).min(text.len());
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        if start > cursor {
            job.append(&text[cursor..start], 0.0, format(editor_ink()));
        }
        job.append(&text[start..end], 0.0, format(syntax_color(span.kind)));
        cursor = end;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0, format(editor_ink()));
    }
    job
}

fn logical_line_rows(galley: &egui::Galley) -> Vec<usize> {
    let mut rows = vec![0];
    for (index, row) in galley.rows.iter().enumerate() {
        if row.ends_with_newline && index + 1 < galley.rows.len() {
            rows.push(index + 1);
        }
    }
    rows
}

fn logical_line_bounds(galley: &egui::Galley, rows: &[usize], line: usize) -> (f32, f32) {
    let fallback = galley
        .rows
        .first()
        .map_or((0., editor_line_height()), |row| {
            (row.pos.y, row.pos.y + row.size.y)
        });
    let Some(&start_row) = rows.get(line) else {
        return fallback;
    };
    let Some(first) = galley.rows.get(start_row) else {
        return fallback;
    };
    let top = first.pos.y;
    let bottom = rows
        .get(line + 1)
        .and_then(|next| galley.rows.get(*next))
        .map(|row| row.pos.y)
        .or_else(|| galley.rows.last().map(|row| row.pos.y + row.size.y))
        .unwrap_or(top + first.size.y);
    (top, bottom)
}

fn active_line_index(text: &str, cursor: usize) -> usize {
    text.chars()
        .take(cursor)
        .filter(|character| *character == '\n')
        .count()
}

fn editor_gutter_width(text: &str) -> f32 {
    let digits = text.split('\n').count().max(1).to_string().len();
    48.0 + digits.saturating_sub(1) as f32 * 8.0
}

/// The text Ace copies for this cursor. The original editor sets
/// `copyWithEmptySelection`, so an empty selection copies the current line
/// (with its newline) instead of leaving the clipboard untouched.
pub(crate) fn code_editor_copy_text(text: &str, cursor_range: &egui::text::CCursorRange) -> String {
    if !cursor_range.is_empty() {
        return cursor_range.slice_str(text).to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let index = cursor_range.primary.index.min(chars.len());
    let mut start = index;
    while start > 0 && chars[start - 1] != '\n' {
        start -= 1;
    }
    let mut end = index;
    while end < chars.len() && chars[end] != '\n' {
        end += 1;
    }
    let mut line: String = chars[start..end].iter().collect();
    line.push('\n');
    line
}

pub(crate) fn code_editor_ui(
    ui: &mut Ui,
    text: &mut String,
    language: EditorLanguage,
    editor_id: egui::Id,
    height: f32,
    read_only: bool,
) -> egui::Response {
    let tokens = ui.tokens();
    let font_id = editor_font();
    let font_row_height = ui.fonts_mut(|fonts| fonts.row_height(&font_id)).max(1.0);
    let gutter_width = editor_gutter_width(text);
    let gutter_font = font_id.clone();
    let text_margin = egui::Margin {
        left: 2,
        right: 8,
        top: 0,
        bottom: 4,
    };
    let cursor = TextEdit::load_state(ui.ctx(), editor_id)
        .and_then(|state| state.cursor.char_range())
        .map_or(0, |range| range.primary.index);
    let active_line = active_line_index(text, cursor);
    let scroll_output = crate::scroll::PersistentVertical::new()
        .id_salt(editor_id.with("scroll"))
        .min_scrolled_height(height)
        .max_height(height)
        .auto_shrink([false, false])
        .show_viewport(ui, |ui, viewport| {
            let width = ui.available_width();
            let wrap_width = (width - gutter_width - 1.0 - 10.0).max(24.0);
            let preview_job = syntax_layout_job(text, language, wrap_width);
            let preview = ui.fonts_mut(|fonts| fonts.layout_job(preview_job));
            let content_height = preview.size().y.max(viewport.height()).max(1.0);
            let (content_rect, _) =
                ui.allocate_exact_size(Vec2::new(width, content_height), egui::Sense::hover());
            let preview_rows = logical_line_rows(&preview);
            let (active_top, active_bottom) =
                logical_line_bounds(&preview, &preview_rows, active_line);
            let active_top = content_rect.top() + active_top;
            let active_bottom = content_rect.top() + active_bottom;
            let gutter_rect = egui::Rect::from_min_max(
                content_rect.min,
                egui::pos2(content_rect.left() + gutter_width, content_rect.bottom()),
            );
            let text_area = egui::Rect::from_min_max(
                egui::pos2(gutter_rect.right() + 1.0, content_rect.top()),
                content_rect.max,
            );
            let gutter_bg = tokens.muted;
            let gutter_border = tokens.border;
            let active_bg = tokens.selected_unfocused();
            let active_gutter_bg = tokens.muted;
            let gutter_fg = tokens.muted_foreground;
            let gutter_active_fg = editor_ink();

            ui.painter()
                .rect_filled(content_rect, 0.0, tokens.background);
            ui.painter().rect_filled(gutter_rect, 0.0, gutter_bg);
            ui.painter().vline(
                gutter_rect.right(),
                gutter_rect.y_range(),
                egui::Stroke::new(1.0_f32, gutter_border),
            );
            ui.painter().rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(gutter_rect.left(), active_top),
                    egui::pos2(gutter_rect.right(), active_bottom),
                ),
                0.0,
                active_gutter_bg,
            );
            ui.painter().rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(text_area.left(), active_top),
                    egui::pos2(text_area.right(), active_bottom),
                ),
                0.0,
                active_bg,
            );

            let mut text_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(text_area)
                    .layout(egui::Layout::top_down(egui::Align::LEFT)),
            );
            text_ui.set_clip_rect(ui.clip_rect().intersect(text_area));
            text_ui
                .style_mut()
                .text_styles
                .insert(egui::TextStyle::Monospace, font_id.clone());
            let visuals = text_ui.visuals_mut();
            visuals.selection.bg_fill = tokens.selection_fill();
            visuals.selection.stroke = egui::Stroke::new(0.0_f32, editor_ink());
            visuals.text_cursor.stroke = egui::Stroke::new(2.0_f32, tokens.primary);

            let mut layouter = |ui: &Ui, buffer: &dyn egui::TextBuffer, wrap_width: f32| {
                let job = syntax_layout_job(buffer.as_str(), language, wrap_width);
                ui.fonts_mut(|fonts| fonts.layout_job(job))
            };
            let cursor_before = TextEdit::load_state(ui.ctx(), editor_id)
                .and_then(|state| state.cursor.char_range())
                .unwrap_or_default();
            let mut read_only_text = text.as_str();
            let text_buffer: &mut dyn egui::TextBuffer =
                if read_only { &mut read_only_text } else { text };
            let output = TextEdit::multiline(text_buffer)
                .id(editor_id)
                .code_editor()
                .frame(egui::Frame::NONE.inner_margin(text_margin))
                .desired_width(f32::INFINITY)
                .desired_rows(((height / font_row_height).ceil() as usize).max(1))
                .cursor_at_end(false)
                .interactive(true)
                .layouter(&mut layouter)
                .show(&mut text_ui);

            if read_only
                && output.response.has_focus()
                && cursor_before.is_empty()
                && ui.input(|input| {
                    input
                        .events
                        .iter()
                        .any(|event| matches!(event, egui::Event::Copy | egui::Event::Cut))
                })
            {
                let range = output.cursor_range.unwrap_or(cursor_before);
                ui.ctx().copy_text(code_editor_copy_text(text, &range));
            }

            let rows = logical_line_rows(&output.galley);
            let clip = ui.clip_rect();
            for (line, &row_index) in rows.iter().enumerate() {
                let Some(row) = output.galley.rows.get(row_index) else {
                    continue;
                };
                let top = output.galley_pos.y + row.pos.y;
                let bottom = top + row.size.y;
                if bottom < clip.top() || top > clip.bottom() {
                    continue;
                }
                ui.painter().text(
                    egui::pos2(gutter_rect.right() - 12.0, (top + bottom) * 0.5),
                    egui::Align2::RIGHT_CENTER,
                    (line + 1).to_string(),
                    gutter_font.clone(),
                    if line == active_line {
                        gutter_active_fg
                    } else {
                        gutter_fg
                    },
                );
            }
            output.response
        });
    ui.painter().rect_stroke(
        scroll_output.inner_rect,
        0.0,
        egui::Stroke::new(1.0_f32, tokens.border),
        egui::StrokeKind::Inside,
    );
    scroll_output.inner.response
}

fn file_footer_reserved_width(primary_width: f32, secondary_width: f32) -> f32 {
    primary_width + 10.0 + secondary_width + 8.0
}

fn reveal_path(path: &Path) {
    #[cfg(target_arch = "wasm32")]
    let _ = path;
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .status();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .status();
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let parent = path.parent().unwrap_or(path);
        let _ = std::process::Command::new("xdg-open").arg(parent).status();
    }
}

fn native_form_row(ui: &mut Ui, label: &str, required: bool, add_contents: impl FnOnce(&mut Ui)) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.;
            ui.add(
                egui::Label::new(RichText::new(label).semibold())
                    .truncate()
                    .halign(egui::Align::Min),
            );
            if required {
                ui.add(egui::Label::new(
                    RichText::new("＊")
                        .semibold()
                        .color(ui.tokens().destructive),
                ));
            }
        });
        add_contents(ui);
    });
}

fn direct_api_url_key(value: &str) -> &str {
    value.trim().trim_end_matches('/')
}

fn snapshot_boolean(value: &Value, fallback: bool) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.),
        Value::String(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "auto" | "enabled" => true,
            "0" | "false" | "no" | "off" | "disabled" | "" => false,
            _ => fallback,
        },
        _ => fallback,
    }
}

fn feature_toggle_rows(snapshot: &Value, client: &str) -> Vec<ToggleRow> {
    let mut rows = Vec::new();
    match client {
        "codex" => {
            let codex = &snapshot["domains"]["codex"];
            rows.push((
                "standalone_search".into(),
                snapshot_boolean(&codex["standalone_search"], false),
                "Web search".into(),
                "联网搜索".into(),
                "The model searches with Codex's own web.run instead of curling pages.".into(),
                "让模型用 Codex 自带的 web.run 直接联网搜索，而不是用 curl 抓网页。".into(),
            ));
            let features = codex["structured"]["features"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            let mut keys: Vec<_> = features
                .keys()
                .filter(|feature| {
                    feature.ends_with("_use")
                        && !matches!(feature.as_str(), "browser_use" | "computer_use")
                })
                .cloned()
                .collect();
            keys.sort();
            for feature in keys {
                let surface = feature.strip_suffix("_use").unwrap_or(&feature);
                let (title_en, title_zh) = match surface {
                    "web_search" => ("Web search", "网页搜索"),
                    "image_generation" => ("Image generation", "图像生成"),
                    _ => (feature.as_str(), feature.as_str()),
                };
                rows.push((
                    feature.clone(),
                    features.get(&feature) == Some(&Value::Bool(true)),
                    title_en.to_owned(),
                    title_zh.to_owned(),
                    format!(
                        "A desktop surface from the installed Codex app; follows the matching config.toml switch ({feature})."
                    ),
                    format!(
                        "安装的 Codex 应用提供的桌面能力；跟随 config.toml 对应开关（{feature}）。"
                    ),
                ));
            }
        }
        "claude" => {
            let client_state = &snapshot["domains"]["claude"]["clients"]["claudeCode"];
            rows.extend([
                (
                    "nonstream_fallback".into(),
                    snapshot_boolean(&client_state["nonstream_fallback_enabled"], false),
                    "Disable non-streaming fallback".into(),
                    "禁用非流式回退".into(),
                    "When a stream fails mid-answer, retry it as a stream instead of re-sending the whole turn as one body.".into(),
                    "流式回答中途失败时，用流式重试，而不是把整轮改成一个非流式请求。".into(),
                ),
                (
                    "auto_mode".into(),
                    snapshot_boolean(&client_state["auto_mode_enabled"], false),
                    "Auto permission mode".into(),
                    "自动权限模式".into(),
                    "Off: preview and browser tools stop being blocked by auto review and ask you one by one instead.".into(),
                    "关掉后，预览与浏览器工具不再被自动判断拦住，改为逐条确认。".into(),
                ),
                (
                    "auto_memory".into(),
                    snapshot_boolean(&client_state["auto_memory_enabled"], true),
                    "Auto memory".into(),
                    "自动记忆".into(),
                    "Off: Claude Code stops reading and writing the project's memory directory. Sessions already running keep what they loaded.".into(),
                    "关掉后，Claude Code 不再读写项目的记忆目录；已经在跑的会话保留它启动时读到的内容。".into(),
                ),
            ]);
        }
        _ => {}
    }
    rows
}

fn direct_api_connection_fingerprint(connection: &Value) -> Value {
    if !connection.is_object() {
        return Value::Null;
    }
    let field = |name: &str| connection.get(name).cloned().unwrap_or(Value::Null);
    json!([
        field("base_url"),
        field("model"),
        field("model_catalog_url"),
        field("auth_mode"),
        field("key_configured"),
        field("key_fingerprint"),
    ])
}

fn direct_api_fitted_height(body_height: f32, footer_height: f32) -> f32 {
    if !body_height.is_finite() || body_height <= 0. {
        return DIRECT_API_INITIAL_HEIGHT;
    }
    (body_height + footer_height + DIRECT_API_OUTER_VERTICAL)
        .round()
        .clamp(DIRECT_API_MIN_HEIGHT, DIRECT_API_MAX_HEIGHT)
}

fn claude_plugin_signature(snapshot: &Value, files_generation: u64) -> (u64, u64) {
    let revision = snapshot["domains"]["claude"]["revision"]
        .as_u64()
        .unwrap_or_default();
    (revision, files_generation)
}

impl DirectApi {
    fn adopt_snapshot(&mut self, connection: &Value) -> bool {
        if self.pending.is_some() || self.saving || self.key_edited || self.key.busy() {
            return false;
        }
        let fingerprint = direct_api_connection_fingerprint(connection);
        if fingerprint == self.baseline_fingerprint {
            return false;
        }
        if self.base_url != self.baseline_base_url
            || self.model != self.baseline_model
            || self.catalog != self.baseline_catalog
            || self.auth_mode != self.baseline_auth_mode
        {
            return false;
        }
        let base_url = connection["base_url"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let model = connection["model"].as_str().unwrap_or_default().to_owned();
        let catalog = connection["model_catalog_url"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let auth_mode = connection["auth_mode"]
            .as_str()
            .unwrap_or("bearer")
            .to_owned();
        self.base_url.clone_from(&base_url);
        self.model.clone_from(&model);
        self.catalog.clone_from(&catalog);
        self.auth_mode.clone_from(&auth_mode);
        self.baseline_base_url = base_url;
        self.baseline_model = model;
        self.baseline_catalog = catalog;
        self.baseline_auth_mode = auth_mode;
        self.baseline_fingerprint = fingerprint;
        self.key = SecretField::default();
        self.key_edited = false;
        self.key_reset = true;
        self.error = None;
        true
    }
}

impl Assistant {
    pub(crate) fn open_direct_api_settings(&mut self, api: &Api, client: &str) {
        if let Some(direct) = self.direct.get_mut(client) {
            direct.open = true;
            return;
        }
        self.open_direct_api(api, client);
    }

    pub(crate) fn changed(&self) -> bool {
        self.document.text != self.document.original
    }

    fn busy(&self, api: &Api) -> bool {
        self.action_pending.is_some()
            || self.pending_feature.is_some()
            || self.claude_request.is_some()
            || self.apply_pending.is_some()
            || self.direct.values().any(|direct| direct.pending.is_some())
            || self
                .plugin
                .pending
                .as_ref()
                .is_some_and(|(_, operation)| operation != "status")
            || self.plugin.install_confirm
            || api.committing
    }

    fn api_enabled(&self, api: &Api, client: &str) -> bool {
        match client {
            "antigravity" => matches!(
                api.snapshot["domains"]["antigravity"]["api_mode"].as_str(),
                Some("native" | "gateway")
            ),
            "claude" => {
                let clients = &api.snapshot["domains"]["claude"]["clients"];
                if clients.is_object() {
                    let code = clients["claudeCode"]["uses_yrapi_api"] == true;
                    let desktop = &clients["claudeDesktop"];
                    let desktop_available =
                        api.snapshot["domains"]["claude"]["desktop"]["available"] == true;
                    let desktop_ok = !desktop_available || desktop["uses_yrapi_api"] == true;
                    code && desktop_ok
                } else if self.document.name == "settings" {
                    serde_json::from_str::<Value>(&self.document.text)
                        .ok()
                        .and_then(|settings| {
                            settings
                                .pointer("/env/ANTHROPIC_BASE_URL")
                                .and_then(Value::as_str)
                                .map(local_url)
                        })
                        .unwrap_or(false)
                } else {
                    false
                }
            }
            "codex" => {
                if api.snapshot["domains"]["codex"]["clients"]["codex"]["uses_yrapi_api"]
                    .is_boolean()
                {
                    return api.snapshot["domains"]["codex"]["clients"]["codex"]["uses_yrapi_api"]
                        == true;
                }
                self.document.name == "config"
                    && toml::from_str::<toml::Table>(&self.document.text)
                        .ok()
                        .and_then(|config| {
                            let provider = config
                                .get("model_provider")
                                .and_then(toml::Value::as_str)
                                .unwrap_or("openai");
                            config
                                .get("model_providers")
                                .and_then(toml::Value::as_table)
                                .and_then(|providers| providers.get(provider))
                                .and_then(toml::Value::as_table)
                                .and_then(|row| row.get("base_url"))
                                .and_then(toml::Value::as_str)
                                .map(local_url)
                        })
                        .unwrap_or(false)
            }
            _ => false,
        }
    }

    fn request_apply(&mut self, api: &mut Api, domains: Vec<String>, revision: u64) {
        if domains.is_empty() {
            return;
        }
        self.apply_pending =
            Some(api.ipc("apply", json!({"domains": domains, "revision": revision})));
    }

    fn open_direct_api(&mut self, api: &Api, client: &str) {
        let connection = &api.snapshot["domains"][client]["direct_api"];
        let baseline_fingerprint = direct_api_connection_fingerprint(connection);
        let base_url = connection["base_url"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let model = connection["model"].as_str().unwrap_or_default().to_owned();
        let catalog = connection["model_catalog_url"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let auth_mode = connection["auth_mode"]
            .as_str()
            .unwrap_or("bearer")
            .to_owned();
        let direct = DirectApi {
            open: true,
            pending: None,
            error: None,
            baseline_base_url: base_url.clone(),
            baseline_model: model.clone(),
            baseline_catalog: catalog.clone(),
            baseline_auth_mode: auth_mode.clone(),
            base_url,
            model,
            catalog,
            auth_mode,
            key: SecretField::default(),
            key_target: new_direct_api_target(client),
            saving: false,
            save_dirty: false,
            key_edited: false,
            key_reset: false,
            last_snapshot_poll: None,
            baseline_fingerprint,
            fitted_height: 0.,
            footer_height: DIRECT_API_CHROME_HEIGHT,
        };
        self.direct.insert(client.to_owned(), direct);
    }

    fn request_plugin(&mut self, api: &mut Api, operation: &str) {
        if operation == "status" {
            self.plugin.seen = Some(claude_plugin_signature(
                &api.snapshot,
                self.files_generation,
            ));
        }
        let id = api.operation(
            "claude",
            "model_list_plugin",
            json!({"host":"claude","operation":operation}),
        );
        self.plugin.pending = Some((id, operation.to_owned()));
    }

    fn switch_claude_api(&mut self, api: &mut Api, enabled: bool) {
        if !enabled {
            self.plugin.offer = false;
            self.plugin.offer_requested = false;
            self.plugin.install_confirm = false;
        }
        let kind = if enabled {
            "use_local_api"
        } else {
            "leave_local_api"
        };
        let id = api.operation("claude", kind, json!({"client":"both"}));
        self.claude_request = Some((id, enabled));
    }

    fn offer_claude_plugin_ownership(&mut self) {
        self.plugin.offer = true;
        self.plugin.offer_requested = false;
        self.plugin.install_confirm = false;
    }

    fn answer_plugin_install(&mut self, api: &mut Api, result: DecisionResult) {
        match result {
            DecisionResult::Confirm => {
                self.plugin.install_confirm = false;
                self.request_plugin(api, "install");
            }
            DecisionResult::Cancel => {
                self.plugin.install_confirm = false;
                self.plugin.offer = false;
            }
            DecisionResult::Open => {}
        }
    }

    fn refresh_client_files(&mut self, api: &mut Api) {
        // The editor token is stale after a write. Keep the rows until their replacement arrives.
        self.document = Document::default();
        self.files_pending = Some(api.ipc("files", json!({})));
        self.files_error = None;
        self.files_generation = self.files_generation.wrapping_add(1);
        self.error = None;
    }

    pub(crate) fn poll_claude_api(&mut self, api: &mut Api) {
        if !api.loading {
            self.claude_refresh = None;
        }
        // Plugin actions carry the snapshot revision. Wait for the refresh that
        // follows an API switch before asking the plugin to take ownership, so
        // the request is checked against the revision the switch produced.
        if self.plugin.offer
            && !self.plugin.offer_requested
            && self.claude_request.is_none()
            && !api.loading
        {
            self.plugin.offer_requested = true;
            self.request_plugin(api, "status");
        }
        let Some((id, enabled)) = self.claude_request else {
            return;
        };
        let Some(reply) = api.take(id) else { return };
        self.claude_request = None;
        match reply {
            Ok(_) => {
                self.saved.remove("claude");
                if self.client == "claude" {
                    self.refresh_client_files(api);
                }
                self.claude_refresh = Some(enabled);
                api.notice(if api.english() {
                    "Client settings updated."
                } else {
                    "客户端设置已更新。"
                });
                api.refresh();
                if enabled {
                    self.offer_claude_plugin_ownership();
                }
            }
            Err(message) => api.error(message),
        }
    }

    fn handle_completions(&mut self, api: &mut Api) {
        if let Some(id) = self.files_pending
            && let Some(result) = api.take(id)
        {
            self.files_pending = None;
            match result {
                Ok(value) => {
                    self.files = Some(
                        value["files"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .cloned()
                            .collect(),
                    );
                }
                Err(message) => self.files_error = Some(message),
            }
        }
        if let Some(id) = self.action_pending
            && let Some(result) = api.take(id)
        {
            self.action_pending = None;
            let domains = std::mem::take(&mut self.action_domains);
            let action = self.pending_action.take();
            match result {
                Ok(value) if value["staged"] == true || value["applied"] == true => {
                    if action == Some("leave_local_api") {
                        self.apply_open_direct = Some(self.client.clone());
                    }
                    if action == Some("antigravity_api_set") {
                        self.antigravity_apply_pending = true;
                    }
                    let revision = value["revision"].as_u64().unwrap_or_default();
                    self.request_apply(api, domains, revision);
                }
                Ok(_) => {
                    if action == Some("leave_local_api") {
                        self.open_direct_after_refresh = Some(self.client.clone());
                    }
                    api.notice(if action == Some("antigravity_api_set") {
                        if api.english() {
                            "Saved. Restart Antigravity to apply the change."
                        } else {
                            "已保存，重启 Antigravity 后生效。"
                        }
                    } else if api.english() {
                        "Client settings already match the selected connection."
                    } else {
                        "客户端配置已与所选连接一致。"
                    });
                }
                Err(message) => {
                    self.pending_feature = None;
                    self.antigravity_apply_pending = false;
                    self.apply_open_direct = None;
                    self.error = Some(message);
                }
            }
        }
        if let Some(id) = self.apply_pending
            && let Some(result) = api.take(id)
        {
            self.apply_pending = None;
            match result {
                Ok(_) => {
                    let open_direct = self.apply_open_direct.take();
                    let antigravity = std::mem::take(&mut self.antigravity_apply_pending);
                    let editor = std::mem::take(&mut self.editor_close_after_apply);
                    self.refresh_client_files(api);
                    if editor {
                        self.editor_open = false;
                        self.editor_footer_status = None;
                        self.editor_confirm_discard = false;
                        self.selected = None;
                    }
                    if let Some(client) = open_direct {
                        self.open_direct_after_refresh = Some(client);
                    }
                    api.notice(if antigravity {
                        if api.english() {
                            "Saved. Restart Antigravity to apply the change."
                        } else {
                            "已保存，重启 Antigravity 后生效。"
                        }
                    } else if editor {
                        if api.english() { "Saved" } else { "已保存" }
                    } else if api.english() {
                        "Client settings updated."
                    } else {
                        "客户端设置已更新。"
                    });
                    api.refresh();
                }
                Err(message) => {
                    self.pending_feature = None;
                    self.apply_open_direct = None;
                    self.antigravity_apply_pending = false;
                    if std::mem::take(&mut self.editor_close_after_apply) {
                        self.editor_footer_status = Some(message);
                    } else {
                        self.error = Some(message);
                    }
                }
            }
        }
        if self.action_pending.is_none() && self.apply_pending.is_none() && !api.loading {
            self.pending_feature = None;
        }
        if let Some((id, operation)) = self.plugin.pending.clone()
            && let Some(result) = api.take(id)
        {
            self.plugin.pending = None;
            let kept_error = self.plugin.status_keep_error.take();
            match result {
                Ok(value) => {
                    let state = &value["action_summary"];
                    if state.is_object() {
                        self.plugin.state = Some(state.clone());
                    }
                    self.plugin.error = kept_error;
                    let offered = self.plugin.offer;
                    let auto_takeover = operation == "install"
                        && state["installed"] == true
                        && (self.api_enabled(api, "claude") || offered);
                    if operation == "status" && offered {
                        if state["available"] == false {
                            self.plugin.offer = false;
                            self.plugin.offer_requested = false;
                            self.plugin.install_confirm = false;
                            api.notice(if api.english() {
                                "Claude Code CLI not found"
                            } else {
                                "找不到 Claude Code 命令行"
                            });
                        } else if state["installed"] != true {
                            self.plugin.install_confirm = true;
                        } else {
                            self.request_plugin(api, "takeover");
                        }
                    } else if auto_takeover {
                        self.request_plugin(api, "takeover");
                    } else if operation == "takeover" && offered {
                        self.plugin.offer = false;
                        self.plugin.offer_requested = false;
                        self.plugin.install_confirm = false;
                    } else if operation == "disable" && self.leave_after_plugin_disable {
                        self.leave_after_plugin_disable = false;
                        self.switch_claude_api(api, false);
                    } else if operation != "status" {
                        if operation == "install" && offered {
                            self.plugin.offer = false;
                            self.plugin.offer_requested = false;
                            self.plugin.install_confirm = false;
                        }
                        api.notice(if api.english() { "Saved" } else { "已保存" });
                    }
                }
                Err(message) => {
                    let error = kept_error.unwrap_or_else(|| message.clone());
                    self.plugin.error = Some(error);
                    self.leave_after_plugin_disable = false;
                    self.plugin.offer = false;
                    self.plugin.offer_requested = false;
                    self.plugin.install_confirm = false;
                    if operation != "status" {
                        api.error(message);
                        self.plugin.status_keep_error = self.plugin.error.clone();
                        self.request_plugin(api, "status");
                    }
                }
            }
        }
        if let Some((id, kind)) = self.document.pending
            && let Some(result) = api.take(id)
        {
            self.document.pending = None;
            match result {
                Ok(value) => {
                    if matches!(kind, PendingKind::Read) {
                        if let Some(text) = value["text"].as_str() {
                            self.document.text = text.to_owned();
                            self.document.original.clone_from(&self.document.text);
                        }
                    }
                    if let Some(token) = value["editor_token"].as_str() {
                        self.document.token = token.to_owned();
                    }
                    self.document.revision = value["revision"].as_u64();
                    if let Some(domain) = value["domain"].as_str() {
                        self.document.domain = domain.to_owned();
                    }
                    if let Some(name) = value["document"].as_str() {
                        self.document.name = name.to_owned();
                    }
                    self.document.failed = false;
                    if matches!(kind, PendingKind::Save) {
                        let mut domains: Vec<String> =
                            ["codex", "claude", "antigravity", "clients"]
                                .into_iter()
                                .filter(|domain| api.snapshot["drafts"][*domain]["dirty"] == true)
                                .map(str::to_owned)
                                .collect();
                        if !domains.iter().any(|domain| domain == &self.document.domain) {
                            domains.push(self.document.domain.clone());
                        }
                        let revision = value["revision"]
                            .as_u64()
                            .or(self.document.revision)
                            .unwrap_or_default();
                        self.editor_close_after_apply = true;
                        self.editor_footer_status = Some(if api.english() {
                            "Saving…".to_owned()
                        } else {
                            "正在保存…".to_owned()
                        });
                        self.request_apply(api, domains, revision);
                    }
                    self.error = None;
                }
                Err(message) => {
                    if matches!(kind, PendingKind::Read) {
                        self.document.failed = true;
                        self.error = Some(message);
                    } else {
                        self.editor_footer_status = Some(message);
                    }
                }
            }
        }
    }

    /// The pane's fixed band above the scroll view: the client's one-line
    /// hint. The tab names the client, so the band does not repeat it.
    pub(crate) fn header(&self, ui: &mut Ui, api: &Api, client: &str) {
        let en = api.english();
        egui::Frame::NONE
            .fill(ui.tokens().background)
            .inner_margin(egui::Margin {
                left: 24,
                right: 24,
                top: 16,
                bottom: 8,
            })
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        RichText::new(client_hint(client, en))
                            .size(12.)
                            .color(ui.tokens().muted_foreground),
                    )
                    .truncate(),
                );
            });
    }

    pub(crate) fn show(&mut self, ui: &mut Ui, api: &mut Api, client: &str) {
        let en = api.english();
        if self.client != client {
            if !self.client.is_empty() {
                self.saved.insert(
                    self.client.clone(),
                    (self.selected.take(), std::mem::take(&mut self.document)),
                );
            }
            self.client = client.to_owned();
            (self.selected, self.document) = self.saved.remove(client).unwrap_or_default();
            self.files_error = None;
            // Recheck external changes while keeping all previously loaded rows available.
            if self.files.is_some() && self.files_pending.is_none() {
                self.files_pending = Some(api.ipc("files", json!({})));
            }
            self.action_pending = None;
            self.action_domains.clear();
            self.apply_pending = None;
            self.error = None;
            self.editor_open = false;
            self.pending_edit = None;
            // A status query belongs to Claude even when another client becomes visible.
            if self.plugin.pending.is_none() {
                self.plugin.seen = None;
            }
            self.pending_action = None;
            self.pending_feature = None;
            self.open_direct_after_refresh = None;
            self.apply_open_direct = None;
            self.leave_after_plugin_disable = false;
            self.editor_confirm_discard = false;
            self.editor_footer_status = None;
            self.editor_close_after_apply = false;
            self.antigravity_apply_pending = false;
        }
        self.handle_completions(api);
        if !api.loading
            && let Some(client) = self.open_direct_after_refresh.take()
        {
            self.open_direct_api(api, &client);
        }

        if self.files.is_none() && self.files_pending.is_none() && self.files_error.is_none() {
            self.files_pending = Some(api.ipc("files", json!({})));
        }
        if client == "claude"
            && self.plugin.pending.is_none()
            && !self.plugin.install_confirm
            && !api.loading
        {
            let signature = claude_plugin_signature(&api.snapshot, self.files_generation);
            if self.plugin.seen != Some(signature) {
                self.request_plugin(api, "status");
            }
        }

        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
            ui.add_space(4.);
        }

        if let Some(error) = &self.files_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
            if ui.button(if en { "Retry" } else { "重试" }).clicked() {
                self.files_error = None;
                self.files_pending = Some(api.ipc("files", json!({})));
            }
        }
        if self.files.is_none() && self.files_error.is_some() {
            return;
        }
        if self.files.is_none() {
            ui.add(egui::Label::new(
                RichText::new(if en {
                    "Loading client files…"
                } else {
                    "正在读取客户端文件…"
                })
                .size(crate::UI_FONT_SIZE)
                .color(ui.tokens().muted_foreground),
            ));
            if client == "codex" {
                let busy = self.busy(api);
                self.feature_controls(ui, api, client, en, busy);
            }
            return;
        }
        let Some(files) = self.files.as_ref() else {
            return;
        };
        let available: Vec<Value> = files
            .iter()
            .filter(|file| file["client"] == client)
            .cloned()
            .collect();
        if self
            .selected
            .as_ref()
            .is_none_or(|id| !available.iter().any(|file| file["id"] == id.as_str()))
        {
            self.selected = available
                .first()
                .map(|file| file["id"].as_str().unwrap_or_default().to_owned());
            self.document = Document::default();
        }
        let Some(selected) = self.selected.clone() else {
            if client == "codex" {
                let busy = self.busy(api);
                self.feature_controls(ui, api, client, en, busy);
            }
            ui.weak(if en {
                "No supported client documents were found."
            } else {
                "没有找到受支持的客户端配置文件。"
            });
            return;
        };
        let Some(file) = available
            .iter()
            .find(|file| file["id"] == selected.as_str())
            .cloned()
        else {
            return;
        };
        if self.document.name != file["document"].as_str().unwrap_or_default()
            || self.document.domain != file["domain"].as_str().unwrap_or_default()
        {
            self.document = Document {
                name: file["document"].as_str().unwrap_or_default().to_owned(),
                domain: file["domain"].as_str().unwrap_or_default().to_owned(),
                ..Document::default()
            };
        }

        let supports_api = matches!(client, "codex" | "claude" | "antigravity");
        let busy = self.busy(api);
        if supports_api {
            let claude_document_ok = client != "claude"
                || (file["domain"] == "claude" && file["document"] == "settings");
            let antigravity = api.snapshot["domains"]["antigravity"].clone();
            let antigravity_unavailable = antigravity["available"] == false;
            let antigravity_mode = if antigravity_unavailable {
                None
            } else {
                antigravity["api_mode"].as_str()
            };
            let antigravity_configured = matches!(antigravity_mode, Some("native" | "gateway"));
            let antigravity_mode_known = antigravity_configured || antigravity_mode == Some("off");
            let antigravity_can_toggle = antigravity_mode_known
                && (antigravity_configured || antigravity["client_available"] == true);
            let controls_ready = !busy
                && (client != "claude" || self.plugin.pending.is_none())
                && self.claude_refresh.is_none()
                && !self.changed()
                && self.document.pending.is_none()
                && claude_document_ok
                && (client == "antigravity" && antigravity_can_toggle
                    || client != "antigravity" && api.snapshot["domains"][client].is_object());
            let mut enabled = if client == "claude" && self.leave_after_plugin_disable {
                false
            } else if client == "claude" {
                self.claude_request
                    .map(|(_, enabled)| enabled)
                    .or(self.claude_refresh)
                    .unwrap_or_else(|| self.api_enabled(api, client))
            } else {
                self.api_enabled(api, client)
            };
            settings_field_row(
                ui,
                if en {
                    "Use Young Router API"
                } else {
                    "使用漾路由 API"
                },
                |ui| {
                    ui.add_enabled_ui(controls_ready, |ui| {
                        if switch(ui, &mut enabled).changed() {
                            if client == "claude" {
                                if !enabled
                                    && self
                                        .plugin
                                        .state
                                        .as_ref()
                                        .is_some_and(|state| state["enabled"] == true)
                                {
                                    self.leave_after_plugin_disable = true;
                                    self.request_plugin(api, "disable");
                                } else {
                                    self.switch_claude_api(api, enabled);
                                }
                                return;
                            }
                            let (action, payload) = if client == "antigravity" {
                                ("antigravity_api_set", json!({"enabled":enabled}))
                            } else if enabled {
                                ("use_local_api", json!({}))
                            } else {
                                ("leave_local_api", json!({}))
                            };
                            self.action_domains = vec![client.to_owned()];
                            self.pending_action = Some(action);
                            self.action_pending = Some(api.dispatch(client, action, payload));
                        }
                    });
                },
            );
            if client == "antigravity" {
                let client_missing = (antigravity["client_available"] == false).then(|| {
                    if en {
                        "Antigravity was not detected."
                    } else {
                        "未检测到 Antigravity。"
                    }
                });
                let hint = if antigravity_unavailable {
                    if en {
                        "Antigravity settings could not be read."
                    } else {
                        "无法读取 Antigravity 设置。"
                    }
                    .to_owned()
                } else if !antigravity_mode_known {
                    if en { "Loading..." } else { "正在加载…" }.to_owned()
                } else if antigravity_configured {
                    let configured = if antigravity_mode == Some("native") {
                        if en {
                            "Local proxy settings saved. The native catalog lists eligible chat models and their supported reasoning levels. Stay signed in to Google."
                        } else {
                            "已保存本地代理配置。原生目录列出符合条件的对话模型及其支持的推理档位；请保持 Google 登录。"
                        }
                    } else {
                        let count = antigravity["gateway_catalog_overflow"]
                            .as_u64()
                            .unwrap_or(0);
                        if count > 0 {
                            if en {
                                "The last catalog had {count} entries. The gateway shows up to 32. Turn the setting off and back on to use the native catalog."
                            } else {
                                "上次读取有 {count} 条组合，网关最多显示 32 条。若要使用原生目录，请关闭后重新开启。"
                            }
                        } else if en {
                            "Enterprise Gateway settings saved. The catalog supports up to 32 model and reasoning level combinations."
                        } else {
                            "已保存企业网关配置。目录最多支持 32 条模型与推理档位组合。"
                        }
                    };
                    let configured = if antigravity["gateway_catalog_overflow"]
                        .as_u64()
                        .unwrap_or(0)
                        > 0
                        && antigravity_mode != Some("native")
                    {
                        let count = antigravity["gateway_catalog_overflow"]
                            .as_u64()
                            .unwrap_or(0);
                        configured.replace("{count}", &count.to_string())
                    } else {
                        configured.to_owned()
                    };
                    let service_missing = antigravity_mode == Some("native")
                        && antigravity["bridge_service"] == "stopped";
                    let mut parts = vec![configured];
                    if service_missing {
                        parts.push(if en {
                            "The local proxy is not answering, so Antigravity only shows Google's models. Young Router retries it on the next model sync; restart Antigravity afterwards to load the list.".into()
                        } else {
                            "本地代理未响应，反重力当前只能列出 Google 的模型。漾路由会在下次模型同步时重试启动；之后重启反重力即可重新加载列表。".into()
                        });
                    }
                    parts.push(if en {
                        "If Antigravity has a personal Gemini API key in Settings > Models > API Keys, it takes precedence for local conversations and this route stops being used; delete the key and relaunch Antigravity.".into()
                    } else {
                        "若在「设置 > 模型 > API 密钥」中保存了个人 Gemini API 密钥，本地对话会优先使用该密钥，本路由不再生效；请删除该密钥并重新启动反重力。".into()
                    });
                    if let Some(message) = client_missing {
                        parts.push(message.to_owned());
                    }
                    parts.join(" ")
                } else if antigravity["client_available"] == true {
                    if en {
                        "When enabled, catalogs with up to 32 model and reasoning level combinations use the Enterprise Gateway. Larger catalogs use the local proxy and require Google sign-in."
                    } else {
                        "开启后，模型与推理档位的组合不超过 32 条时使用企业网关；超过时使用本地代理，需保持 Google 登录。"
                    }
                    .to_owned()
                } else {
                    client_missing
                        .map(str::to_owned)
                        .unwrap_or_else(|| if en { "Loading..." } else { "正在加载…" }.to_owned())
                };
                ui.horizontal(|ui| {
                    ui.add_space(142.);
                    ui.add(
                        egui::Label::new(
                            RichText::new(hint)
                                .size(12.)
                                .color(ui.tokens().muted_foreground),
                        )
                        .wrap(),
                    );
                });
            }
            if client == "codex" || client == "claude" {
                ui.horizontal(|ui| {
                    ui.add_space(142.);
                    let label = if en { "Edit API…" } else { "编辑 API…" };
                    if native_action_button(
                        ui,
                        label,
                        Vec2::new(native_tight_button_width(ui, label).max(72.), 20.),
                        !api.committing,
                        false,
                        NativeButtonKind::Secondary,
                    )
                    .clicked()
                    {
                        self.open_direct_api(api, client);
                    }
                });
            }
            ui.add_space(14.);
        }

        if client == "claude" {
            self.plugin_section(ui, api, en);
        }

        self.feature_controls(ui, api, client, en, busy);

        let mut open_request: Option<Value> = None;
        let last_row = available.len().saturating_sub(1);
        for (index, row) in available.iter().enumerate() {
            if self.file_row(ui, row, en, busy) {
                open_request = Some(row.clone());
            }
            if index != last_row {
                ui.add_space(FILE_ROW_GAP);
            }
        }
        if let Some(row) = open_request {
            let confirm_antigravity =
                row["client"] == "antigravity" && row["document"] == "custom_models";
            let plugin_owns = client == "claude"
                && (self
                    .plugin
                    .state
                    .as_ref()
                    .is_some_and(|state| state["enabled"] == true)
                    || api.snapshot["domains"]["claude"]["clients"]["claudeCode"]["model_list_enabled"]
                        == true)
                && row["domain"] == "claude"
                && row["document"] == "settings";
            if confirm_antigravity || plugin_owns {
                self.pending_edit = Some(row);
            } else {
                self.begin_edit(row);
            }
        }

        self.plugin_install_window(ui, api, en);
        self.confirm_window(ui, en);
        self.editor_window(ui, api, client, en, &file);
    }

    /// One listed client document: the name over the path that reveals it,
    /// the row's own state when the file is missing, and the action that opens
    /// it. The note sits beside the action so the row keeps two columns.
    fn file_row(&self, ui: &mut Ui, row: &Value, en: bool, busy: bool) -> bool {
        let exists = row["exists"] != false;
        let muted = ui.tokens().muted_foreground;
        let (row_rect, _) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), FILE_ROW_HEIGHT),
            egui::Sense::hover(),
        );
        let action_left = row_rect.max.x - FILE_ROW_ACTION_WIDTH;
        let note = file_row_note(en, exists);
        let note_width = note
            .map(|text| {
                ui.painter()
                    .layout_no_wrap(text.to_owned(), egui::FontId::proportional(12.), muted)
                    .size()
                    .x
            })
            .unwrap_or_default();
        let copy_right = action_left
            - match note {
                Some(_) => note_width + FILE_ROW_NOTE_GAP,
                None => 0.,
            };
        let mut copy_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(egui::Rect::from_min_max(
                    egui::pos2(row_rect.min.x + FILE_ROW_LEAD, row_rect.min.y + 4.),
                    egui::pos2(copy_right, row_rect.max.y - 4.),
                ))
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
        );
        copy_ui.spacing_mut().item_spacing.y = 1.;
        copy_ui.add(egui::Label::new(
            RichText::new(row["name"].as_str().unwrap_or_default()).size(13.),
        ));
        let path = row["display_path"].as_str().unwrap_or_default();
        let reveal_label = file_row_action_label(
            if en {
                "Reveal in Finder"
            } else {
                "在 Finder 中显示"
            },
            path,
        );
        let link = crate::providers::native_plain_link(
            &mut copy_ui,
            ("assistant-file-path", path),
            path,
            &reveal_label,
            true,
            12.,
        );
        if link.clicked() {
            reveal_path(Path::new(row["path"].as_str().unwrap_or_default()));
        }
        if let Some(note) = note {
            ui.painter().text(
                egui::pos2(action_left - FILE_ROW_NOTE_GAP, row_rect.center().y),
                egui::Align2::RIGHT_CENTER,
                note,
                egui::FontId::proportional(12.),
                muted,
            );
        }
        let idle = !busy && !self.changed() && self.document.pending.is_none();
        let mut action_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(egui::Rect::from_min_size(
                    egui::pos2(
                        action_left,
                        row_rect.center().y - FILE_ROW_ACTION_HEIGHT / 2.,
                    ),
                    Vec2::new(FILE_ROW_ACTION_WIDTH, FILE_ROW_ACTION_HEIGHT),
                ))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        action_ui.spacing_mut().interact_size.y = FILE_ROW_ACTION_HEIGHT;
        let edit_label = file_row_action_label(if en { "Edit file" } else { "编辑文件" }, path);
        let response = native_action_button(
            &mut action_ui,
            if en { "Edit file" } else { "编辑文件" },
            Vec2::new(FILE_ROW_ACTION_WIDTH, FILE_ROW_ACTION_HEIGHT),
            exists && idle,
            false,
            NativeButtonKind::Secondary,
        );
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, exists && idle, edit_label.clone())
        });
        response.clicked()
    }

    fn begin_edit(&mut self, row: Value) {
        self.selected = row["id"].as_str().map(str::to_owned);
        self.document = Document::default();
        self.editor_open = true;
        self.editor_confirm_discard = false;
        self.editor_footer_status = None;
        self.editor_close_after_apply = false;
        self.pending_edit = None;
    }

    fn confirm_window(&mut self, ui: &mut Ui, en: bool) {
        let Some(row) = self.pending_edit.clone() else {
            return;
        };
        let antigravity = row["client"] == "antigravity" && row["document"] == "custom_models";
        let plugin_enabled = self
            .plugin
            .state
            .as_ref()
            .is_some_and(|state| state["enabled"] == true);
        let title = if antigravity {
            if en {
                "Edit the model catalog?"
            } else {
                "编辑模型目录？"
            }
        } else if en {
            "Edit the Claude settings file"
        } else {
            "编辑 Claude 设置文件"
        };
        let confirm_label = if antigravity {
            if en { "Keep Editing" } else { "继续编辑" }
        } else if en {
            "Continue editing"
        } else {
            "继续编辑"
        };
        let message = if antigravity {
            if en {
                "While the native catalog is in use, Young Router may replace its generated entries on the next sync. Rows you add yourself are kept in the file but are not served by this bridge."
            } else {
                "使用原生目录时，漾路由下次同步可能重写自己生成的条目。你自行添加的行会保留在文件里，但不会被此桥提供。"
            }
        } else if plugin_enabled && en {
            "The model list plugin synchronizes models from the configured gateway and rewrites modelPicker and modelSettings in this file when a Claude Code session starts or a prompt is submitted (at most once a minute by default). Manual edits can be overwritten. Edit it anyway?"
        } else if plugin_enabled {
            "模型列表插件会在 Claude Code 会话启动或提交提示时，从当前配置的网关同步模型，并重写此文件中的 modelPicker 与 modelSettings（默认最多每分钟一次）。手动修改可能被覆盖。仍要编辑吗？"
        } else if en {
            "Young Router still maintains modelPicker and modelSettings in this file from its public model list, and rewrites them when that list or a context window changes. Manual edits can be overwritten. Edit it anyway?"
        } else {
            "漾路由仍在根据公开模型列表维护此文件中的 modelPicker 与 modelSettings，模型列表或上下文窗口变化后会重写。手动修改可能被覆盖。仍要编辑吗？"
        };
        let result = show_decision_viewport(
            ui.ctx(),
            "assistant-edit-confirm",
            egui::Id::new("assistant-edit-confirm"),
            title,
            egui::Vec2::new(420., if en { 196. } else { 180. }),
            |ui, native| {
                if native {
                    ui.add(egui::Label::new(RichText::new(title).size(13.).semibold()).truncate());
                    ui.add_space(11.);
                }
                ui.add(egui::Label::new(RichText::new(message).size(13.)).wrap());
                ui.add_space(11.);
                decision_buttons(ui, if en { "Close" } else { "关闭" }, confirm_label, true)
            },
        );
        match result {
            DecisionResult::Confirm => self.begin_edit(row),
            DecisionResult::Cancel => self.pending_edit = None,
            DecisionResult::Open => {}
        }
    }

    fn plugin_install_window(&mut self, ui: &mut Ui, api: &mut Api, en: bool) {
        if !self.plugin.install_confirm {
            return;
        }
        let title = if en {
            "Install model list plugin"
        } else {
            "安装模型列表插件"
        };
        let message = if en {
            "Install model-list-plugin to write the gateway's /v1/models entries and context windows into ~/.claude/settings.json?"
        } else {
            "安装 model-list-plugin，把网关 /v1/models 的模型与上下文窗口写入 ~/.claude/settings.json？"
        };
        let result = show_decision_viewport(
            ui.ctx(),
            "assistant-plugin-install-confirm",
            egui::Id::new("assistant-plugin-install-confirm"),
            title,
            egui::Vec2::new(420., if en { 152. } else { 148. }),
            |ui, native| {
                if native {
                    ui.add(egui::Label::new(RichText::new(title).size(13.).semibold()).truncate());
                    ui.add_space(11.);
                }
                ui.add(egui::Label::new(RichText::new(message).size(13.)).wrap());
                ui.add_space(11.);
                decision_buttons(
                    ui,
                    if en { "Cancel" } else { "取消" },
                    if en { "Install" } else { "安装" },
                    true,
                )
            },
        );
        self.answer_plugin_install(api, result);
    }

    fn plugin_section(&mut self, ui: &mut Ui, api: &mut Api, en: bool) {
        let state = self.plugin.state.clone();
        let installed = state
            .as_ref()
            .is_some_and(|state| state["installed"] == true);
        let enabled = state.as_ref().is_some_and(|state| state["enabled"] == true);
        let status = match state.as_ref() {
            None if self.plugin.error.is_some() => {
                if en {
                    "Could not read plugin status"
                } else {
                    "无法读取插件状态"
                }
            }
            None => {
                if en {
                    "Loading..."
                } else {
                    "正在加载…"
                }
            }
            Some(state) if state["available"] == false => {
                if en {
                    "Claude Code CLI not found"
                } else {
                    "找不到 Claude Code 命令行"
                }
            }
            Some(_) if installed => {
                if en {
                    "Installed"
                } else {
                    "已安装"
                }
            }
            Some(_) => {
                if en {
                    "Not installed"
                } else {
                    "未安装"
                }
            }
        };
        let version = state
            .as_ref()
            .and_then(|state| state["version"].as_str())
            .unwrap_or_default();
        let last_sync = state
            .as_ref()
            .and_then(|state| state["last_sync"].as_str())
            .unwrap_or_default();
        let mut facts = vec![status.to_owned()];
        if !version.is_empty() {
            facts.push(version.to_owned());
        }
        if enabled && !last_sync.is_empty() {
            let stamp = crate::settings::format_action_timestamp(last_sync);
            facts.push(if en {
                format!("settings.json updated {stamp}")
            } else {
                format!("settings.json 更新于 {stamp}")
            });
        }
        let pending = self
            .plugin
            .pending
            .as_ref()
            .map(|(_, operation)| operation.clone());
        let action = if installed { "uninstall" } else { "install" };
        let action_title = if installed {
            if en { "Uninstall" } else { "卸载" }
        } else if en {
            "Install"
        } else {
            "安装"
        };
        let tokens = ui.tokens();
        egui::Frame::NONE
            .fill(tokens.muted)
            .stroke(egui::Stroke::new(1.0_f32, tokens.border))
            .corner_radius(6.)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(if en {
                                    "Model list plugin"
                                } else {
                                    "模型列表插件"
                                })
                                .size(13.)
                                .semibold(),
                            )
                            .truncate(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(facts.join(" · "))
                                    .size(12.)
                                    .color(tokens.muted_foreground),
                            )
                            .wrap(),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let action_busy = pending
                            .as_deref()
                            .is_some_and(|operation| operation != "status");
                        let response = native_action_button(
                            ui,
                            action_title,
                            Vec2::new(
                                (native_tight_button_width(ui, action_title) + 16.).max(72.),
                                20.,
                            ),
                            pending.is_none()
                                && state.is_some()
                                && state
                                    .as_ref()
                                    .is_some_and(|state| state["available"] != false),
                            action_busy,
                            NativeButtonKind::Secondary,
                        );
                        if response.clicked() {
                            self.request_plugin(api, action);
                        }
                    });
                });
                if installed {
                    ui.add_space(2.);
                    ui.add(
                        egui::Label::new(
                            RichText::new(if en {
                                "The plugin writes models and context windows from the gateway's /v1/models to ~/.claude/settings.json, shared by Claude Code and Claude Desktop's Code mode."
                            } else {
                                "插件将网关 /v1/models 的模型与上下文窗口写入 ~/.claude/settings.json，Claude Code 与 Claude Desktop 的 Code 模式共用。"
                            })
                            .size(12.)
                            .color(tokens.muted_foreground),
                        )
                        .wrap(),
                    );
                } else if state.is_some() {
                    ui.add_space(2.);
                    ui.add(
                        egui::Label::new(
                            RichText::new(if en {
                                "Without it, Claude Code and Claude Desktop's Code mode know only 200K and 1M context windows; other values from the gateway are ignored."
                            } else {
                                "未安装时，Claude Code 与 Claude Desktop 的 Code 模式只认 200K 与 1M 两种上下文，网关的其他窗口值不会生效。"
                            })
                            .size(12.)
                            .color(tokens.muted_foreground),
                        )
                        .wrap(),
                    );
                }
            });
        let last_error = if enabled {
            state
                .as_ref()
                .and_then(|state| state["last_error"].as_str())
                .unwrap_or_default()
        } else {
            ""
        };
        let update_error = state
            .as_ref()
            .and_then(|state| state["last_update_error"].as_str())
            .unwrap_or_default();
        let error = self
            .plugin
            .error
            .as_deref()
            .filter(|value| !value.is_empty())
            .or_else(|| (!last_error.is_empty()).then_some(last_error))
            .or_else(|| (!update_error.is_empty()).then_some(update_error));
        if let Some(error) = error {
            ui.horizontal(|ui| {
                ui.add_space(8.);
                ui.colored_label(ui.visuals().error_fg_color, error);
            });
        }
        ui.add_space(FILE_ROW_GAP);
    }

    fn feature_controls(&mut self, ui: &mut Ui, api: &mut Api, client: &str, en: bool, busy: bool) {
        let toggles = feature_toggle_rows(&api.snapshot, client);
        self.render_toggles(ui, api, client, en, toggles, busy);
    }

    fn render_toggles(
        &mut self,
        ui: &mut Ui,
        api: &mut Api,
        client: &str,
        en: bool,
        toggles: Vec<ToggleRow>,
        busy: bool,
    ) {
        for (feature, enabled, title_en, title_zh, help_en, help_zh) in toggles {
            let mut next = self
                .pending_feature
                .as_ref()
                .filter(|(key, _)| *key == feature)
                .map_or(enabled, |(_, value)| *value);
            let proxy_only = feature != "standalone_search" || self.api_enabled(api, "codex");
            let ready = !busy && !self.changed() && self.document.pending.is_none() && proxy_only;
            settings_field_row(ui, if en { &title_en } else { &title_zh }, |ui| {
                ui.add_enabled_ui(ready, |ui| {
                    if switch(ui, &mut next).changed() {
                        self.action_domains = vec![client.to_owned()];
                        self.action_pending = Some(api.dispatch(
                            client,
                            "client_feature_set",
                            json!({"feature":feature,"enabled":next}),
                        ));
                        self.pending_feature = Some((feature.clone(), next));
                    }
                });
            });
            let help = if !proxy_only {
                if en {
                    "Only usable while \"Use Young Router API\" is checked."
                } else {
                    "仅在勾选「使用漾路由 API」时可用。"
                }
            } else if en {
                &help_en
            } else {
                &help_zh
            };
            if !help.is_empty() {
                ui.horizontal(|ui| {
                    ui.add_space(142.);
                    ui.add(
                        egui::Label::new(
                            RichText::new(help)
                                .size(12.)
                                .color(ui.tokens().muted_foreground),
                        )
                        .wrap(),
                    );
                });
            }
            ui.add_space(FILE_ROW_GAP);
        }
    }

    pub(crate) fn render_direct_api_viewports(&mut self, ctx: &egui::Context, api: &mut Api) {
        self.handle_direct_completions(api);
        let en = api.english();
        let clients: Vec<String> = self.direct.keys().cloned().collect();
        for client in clients {
            let close = self.direct.get_mut(&client).is_some_and(|direct| {
                direct.open && Self::direct_api_viewport(api, ctx, &client, direct, en)
            });
            if close {
                self.direct.remove(&client);
            }
        }
    }

    fn handle_direct_completions(&mut self, api: &mut Api) {
        let clients: Vec<String> = self.direct.keys().cloned().collect();
        for (client, direct) in &mut self.direct {
            let connection = &api.snapshot["domains"][client.as_str()]["direct_api"];
            if connection.is_object() {
                direct.adopt_snapshot(connection);
            }
        }
        for client in clients {
            let Some(id) = self.direct.get(&client).and_then(|direct| direct.pending) else {
                continue;
            };
            let Some(result) = api.take(id) else {
                continue;
            };
            match result {
                Ok(_) => {
                    self.direct.remove(&client);
                    api.notice(if api.english() { "Saved" } else { "已保存" });
                    api.refresh();
                }
                Err(message) => {
                    let direct = self.direct.get_mut(&client).expect("open direct API entry");
                    direct.pending = None;
                    direct.saving = false;
                    direct.error = Some(message);
                }
            }
        }
    }

    fn direct_api_viewport(
        api: &mut Api,
        ctx: &egui::Context,
        client: &str,
        direct: &mut DirectApi,
        en: bool,
    ) -> bool {
        if !direct.open {
            return false;
        }
        if !direct.key.loaded() && !direct.key.busy() {
            direct
                .key
                .load(api, client, "direct_api_key", &direct.key_target);
        }
        if let Some(outcome) = direct.key.poll(api) {
            match outcome {
                SecretOutcome::Loaded => {
                    direct.error = None;
                }
                SecretOutcome::Staged if direct.saving => {
                    let present = direct.key.present();
                    let mut payload = json!({
                        "base_url": direct.base_url.trim(),
                        "model": direct.model.trim(),
                        "key_token": if present { direct.key_target.clone() } else { String::new() },
                        "clear_key": !present,
                    });
                    if client == "codex" {
                        payload["model_catalog_url"] = json!(direct.catalog.trim());
                    } else {
                        payload["auth_mode"] = json!(direct.auth_mode);
                    }
                    direct.pending = Some(api.operation(client, "use_direct_api", payload));
                }
                SecretOutcome::Staged => {}
                SecretOutcome::Failed => {
                    let was_saving = direct.saving;
                    direct.saving = false;
                    direct.error = Some(
                        if was_saving {
                            if en {
                                "The key could not be saved. Enter it again."
                            } else {
                                "无法读取这次输入的密钥，请重新输入。"
                            }
                        } else if en {
                            "The current API key could not be loaded. Enter a key to replace it."
                        } else {
                            "无法读取当前 API 密钥。可输入新密钥替换。"
                        }
                        .to_owned(),
                    );
                }
            }
        }
        let now = ctx.input(|input| input.time);
        let last_poll = *direct.last_snapshot_poll.get_or_insert(now);
        if now - last_poll >= DIRECT_API_POLL_SECONDS {
            direct.last_snapshot_poll = Some(now);
            if !api.loading && !direct.saving && direct.pending.is_none() {
                api.refresh();
            }
        }
        let elapsed = now - direct.last_snapshot_poll.unwrap_or(now);
        ctx.request_repaint_after(Duration::from_secs_f64(
            (DIRECT_API_POLL_SECONDS - elapsed).max(0.01),
        ));
        let key_ready = direct.key.loaded() && !direct.key.busy();
        let busy = direct.pending.is_some() || direct.saving || direct.key.busy();
        let locked = direct.pending.is_some() || direct.saving;
        let dirty = direct.key.changed()
            || direct_api_url_key(&direct.base_url)
                != direct_api_url_key(&direct.baseline_base_url)
            || direct.model != direct.baseline_model
            || direct.catalog != direct.baseline_catalog
            || direct.auth_mode != direct.baseline_auth_mode
            || direct.save_dirty;
        let mut close_requested = false;
        let current_height = if direct.fitted_height > 0. {
            direct.fitted_height.max(DIRECT_API_MIN_HEIGHT)
        } else {
            DIRECT_API_INITIAL_HEIGHT
        };
        let current_footer = direct.footer_height.max(DIRECT_API_CHROME_HEIGHT);
        let mut measured_body = 0.;
        let mut measured_footer = 0.;
        let viewport_id = egui::ViewportId::from_hash_of(("direct-api-viewport", client));
        let title = if en { "Edit API" } else { "编辑 API" };
        let native = !ctx.embed_viewports();
        let mut draw = |ui: &mut Ui| {
            let body_height =
                (ui.available_height() - current_footer - ui.spacing().item_spacing.y).max(120.);
            let body = ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), body_height),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    crate::scroll::PersistentVertical::new()
                        .id_salt(("direct-api-body", client))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Frame::NONE
                                .fill(ui.tokens().background)
                                .inner_margin(egui::Margin {
                                    left: 14,
                                    right: 14,
                                    top: 14,
                                    bottom: 14,
                                })
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 12.;
                                    native_form_row(
                                        ui,
                                        if en { "Base URL" } else { "基础 URL" },
                                        true,
                                        |ui| {
                                            let width = ui.available_width().max(120.);
                                            let response = native_text_field(
                                                ui,
                                                ("direct-api-url", client),
                                                &mut direct.base_url,
                                                width,
                                                !locked,
                                                "https://",
                                            );
                                            if response.changed()
                                                && !direct.key_edited
                                                && !direct.key_reset
                                                && direct_api_url_key(&direct.base_url)
                                                    != direct_api_url_key(&direct.baseline_base_url)
                                            {
                                                direct.key.discard_prefilled(api);
                                                direct.key_reset = true;
                                            }
                                        },
                                    );
                                    if client == "claude" {
                                        native_form_row(
                                            ui,
                                            if en { "Authentication" } else { "认证方式" },
                                            false,
                                            |ui| {
                                                let before = direct.auth_mode.clone();
                                                let width = ui.available_width().max(120.);
                                                ui.scope(|ui| {
                                                    ui.spacing_mut().interact_size.y = 26.;
                                                    egui::ComboBox::from_id_salt((
                                                        "direct-api-auth",
                                                        client,
                                                    ))
                                                    .selected_text(
                                                        match direct.auth_mode.as_str() {
                                                            "x-api-key" => "x-api-key",
                                                            _ if en => "Bearer token",
                                                            _ => "Bearer 令牌",
                                                        },
                                                    )
                                                    .width((width - 24.).max(96.))
                                                    .icon(crate::providers::native_picker_icon)
                                                    .show_ui(ui, |ui| {
                                                        ui.selectable_value(
                                                            &mut direct.auth_mode,
                                                            "bearer".into(),
                                                            if en {
                                                                "Bearer token"
                                                            } else {
                                                                "Bearer 令牌"
                                                            },
                                                        );
                                                        ui.selectable_value(
                                                            &mut direct.auth_mode,
                                                            "x-api-key".into(),
                                                            "x-api-key",
                                                        );
                                                    });
                                                });
                                                if direct.auth_mode != before
                                                    && !direct.key_edited
                                                    && !direct.key_reset
                                                {
                                                    direct.key.discard_prefilled(api);
                                                    direct.key_reset = true;
                                                }
                                            },
                                        );
                                    }
                                    native_form_row(
                                        ui,
                                        if en { "API key" } else { "API 密钥" },
                                        false,
                                        |ui| {
                                            let width = ui.available_width().max(120.);
                                            let enabled = !locked && key_ready;
                                            let response = crate::settings::native_text_field(
                                                ui,
                                                ("direct-api-key", client),
                                                &mut direct.key.value,
                                                width,
                                                enabled,
                                                if en { "Optional" } else { "选填" },
                                            );
                                            if response.changed() {
                                                direct.key_edited = true;
                                            }
                                        },
                                    );
                                    native_form_row(
                                        ui,
                                        if en { "Default model" } else { "默认模型" },
                                        false,
                                        |ui| {
                                            let width = ui.available_width().max(120.);
                                            native_text_field(
                                                ui,
                                                ("direct-api-model", client),
                                                &mut direct.model,
                                                width,
                                                !locked,
                                                if en { "Optional" } else { "选填" },
                                            );
                                        },
                                    );
                                    if client == "codex" {
                                        native_form_row(
                                            ui,
                                            if en {
                                                "Model catalog URL"
                                            } else {
                                                "模型目录 URL"
                                            },
                                            false,
                                            |ui| {
                                                let width = ui.available_width().max(120.);
                                                native_text_field(
                                                    ui,
                                                    ("direct-api-catalog", client),
                                                    &mut direct.catalog,
                                                    width,
                                                    !locked,
                                                    if en { "Optional" } else { "选填" },
                                                );
                                            },
                                        );
                                    }
                                })
                                .response
                                .rect
                                .height()
                        })
                },
            );
            measured_body = body.inner.inner;
            let footer = egui::Frame::NONE
                .fill(ui.tokens().background)
                .inner_margin(egui::Margin {
                    left: 24,
                    right: 13,
                    top: 8,
                    bottom: 8,
                })
                .show(ui, |ui| {
                    if let Some(error) = &direct.error {
                        ui.add(
                            egui::Label::new(
                                RichText::new(error)
                                    .size(13.)
                                    .color(ui.tokens().destructive),
                            )
                            .wrap(),
                        );
                    }
                    ui.horizontal(|ui| {
                        ui.set_min_height(30.);
                        ui.spacing_mut().item_spacing.x = 8.;
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let can_save =
                                !busy && dirty && key_ready && !direct.base_url.trim().is_empty();
                            let save_label = if en {
                                "Save and Close"
                            } else {
                                "保存并关闭"
                            };
                            if native_action_button(
                                ui,
                                save_label,
                                Vec2::new(
                                    (native_tight_button_width(ui, save_label) + 16.).max(108.),
                                    20.,
                                ),
                                can_save,
                                direct.saving,
                                NativeButtonKind::Primary,
                            )
                            .clicked()
                            {
                                direct.error = None;
                                direct.saving = true;
                                direct.save_dirty = true;
                                let clear = direct.key.value.trim().is_empty();
                                direct.key.stage(
                                    api,
                                    client,
                                    "direct_api_key",
                                    &direct.key_target,
                                    clear,
                                );
                            }
                            let close_label = if en { "Close" } else { "关闭" };
                            if native_action_button(
                                ui,
                                close_label,
                                Vec2::new(native_tight_button_width(ui, close_label).max(72.), 20.),
                                !locked,
                                false,
                                NativeButtonKind::Secondary,
                            )
                            .clicked()
                            {
                                close_requested = true;
                            }
                        });
                    });
                });
            measured_footer = footer.response.rect.height();
        };
        let viewport_close = if native {
            let viewport_builder = crate::providers::viewport::native_child_viewport(
                title,
                Vec2::new(DIRECT_API_WIDTH, current_height),
                Vec2::new(460., 300.),
                true,
            );
            ctx.show_viewport_immediate(viewport_id, viewport_builder, |ctx, _| {
                record_child_viewport(ctx, viewport_id);
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::NONE
                            .fill(ctx.tokens().background)
                            .inner_margin(egui::Margin {
                                left: 11,
                                right: 11,
                                top: 9,
                                bottom: 9,
                            }),
                    )
                    .show_inside(ctx, &mut draw);
                ctx.input(|input| input.viewport().close_requested())
            })
        } else {
            crate::providers::viewport::web_dialog(
                ctx,
                egui::Id::new(("direct-api", client)),
                title,
                Vec2::new(
                    DIRECT_API_WIDTH - 22.,
                    current_height - DIRECT_API_OUTER_VERTICAL,
                ),
                draw,
            )
            .1
        };
        close_requested |= viewport_close;
        if measured_body > 0. && measured_footer > 0. && !close_requested {
            let wanted = direct_api_fitted_height(measured_body, measured_footer);
            let fitted = direct.fitted_height;
            let height_changed = fitted == 0. || (fitted - wanted).abs() >= 4.;
            if height_changed {
                direct.fitted_height = wanted;
            }
            direct.footer_height = measured_footer;
            if height_changed {
                #[cfg(not(target_arch = "wasm32"))]
                ctx.send_viewport_cmd_to(
                    viewport_id,
                    egui::ViewportCommand::InnerSize(Vec2::new(DIRECT_API_WIDTH, wanted)),
                );
            }
        }
        if close_requested && direct.pending.is_none() && !direct.saving {
            direct.open = false;
            direct.key.discard_prefilled(api);
            true
        } else {
            false
        }
    }

    fn request_editor_close(&mut self, api: &mut Api, ctx: &egui::Context) {
        if self.editor_close_after_apply
            || matches!(self.document.pending, Some((_, PendingKind::Save)))
        {
            return;
        }
        let core_dirty = self
            .document
            .domain
            .as_str()
            .is_empty()
            .then_some(false)
            .unwrap_or_else(|| {
                api.snapshot["drafts"][self.document.domain.as_str()]["dirty"] == true
            });
        if self.changed() || core_dirty {
            if cfg!(all(not(target_arch = "wasm32"), target_os = "windows")) {
                self.editor_confirm_discard = true;
                return;
            }
            let title = if api.english() {
                "Discard unsaved changes?"
            } else {
                "放弃未保存的更改？"
            };
            let message = if api.english() {
                "Closing the file editor discards edits that were never written to the file."
            } else {
                "关闭文件编辑器会丢弃尚未写入文件的修改。"
            };
            let result = show_decision_viewport(
                ctx,
                "editor-discard-confirm",
                egui::Id::new("editor-discard-confirm"),
                title,
                egui::Vec2::new(360., 146.),
                |ui, native| {
                    if native {
                        ui.add(
                            egui::Label::new(RichText::new(title).size(13.).semibold()).truncate(),
                        );
                        ui.add_space(11.);
                    }
                    ui.add(egui::Label::new(RichText::new(message).size(13.)).wrap());
                    ui.add_space(11.);
                    decision_buttons(
                        ui,
                        if api.english() {
                            "Keep Editing"
                        } else {
                            "继续编辑"
                        },
                        if api.english() {
                            "Discard changes"
                        } else {
                            "放弃更改"
                        },
                        false,
                    )
                },
            );
            self.editor_confirm_discard = result == DecisionResult::Open;
            if result == DecisionResult::Confirm {
                self.discard_editor(api);
            }
            return;
        }
        self.editor_open = false;
        self.editor_confirm_discard = false;
        self.editor_footer_status = None;
        self.selected = None;
        self.document = Document::default();
        self.error = None;
    }

    fn discard_editor(&mut self, api: &mut Api) {
        let domain = self.document.domain.clone();
        if !domain.is_empty() {
            let _ = api.dispatch(&domain, "cancel", json!({}));
        }
        self.editor_open = false;
        self.editor_confirm_discard = false;
        self.editor_footer_status = None;
        self.editor_close_after_apply = false;
        self.selected = None;
        self.document = Document::default();
        self.error = None;
    }

    fn editor_window(&mut self, ui: &mut Ui, api: &mut Api, client: &str, en: bool, file: &Value) {
        if !self.editor_open {
            return;
        }
        let ctx = ui.ctx().clone();
        let mut close_requested = false;
        let mut discard_requested = false;
        let mut retry_requested = false;
        let saving = matches!(self.document.pending, Some((_, PendingKind::Save)))
            || self.editor_close_after_apply;
        let language = EditorLanguage::from_file(file);
        let viewport_id = egui::ViewportId::from_hash_of(("file-editor-viewport", client));
        let title = if en { "Edit file" } else { "编辑文件" };
        let native = !ctx.embed_viewports();
        let inline_confirm = self.editor_confirm_discard && cfg!(target_os = "windows");
        let mut draw = |ui: &mut Ui| {
            let footer_height = 56.5;
            ui.style_mut().visuals.widgets.noninteractive.bg_stroke =
                egui::Stroke::new(1.0_f32, ui.tokens().border);
            ui.add_space(if native { 5. } else { 8. });
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(file["name"].as_str().unwrap_or_default())
                                .size(13.)
                                .semibold(),
                        )
                        .truncate(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(file["display_path"].as_str().unwrap_or_default())
                                .size(12.)
                                .color(ui.tokens().muted_foreground),
                        )
                        .truncate(),
                    );
                });
            });
            if native {
                ui.add_space(5.);
            }
            ui.separator();
            if self.document.failed {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        self.error.as_deref().unwrap_or(if en {
                            "Unable to read this file."
                        } else {
                            "无法读取此文件。"
                        }),
                    );
                    let retry_label = if en {
                        "Retry reading file"
                    } else {
                        "重试读取文件"
                    };
                    if native_action_button(
                        ui,
                        retry_label,
                        Vec2::new(native_tight_button_width(ui, retry_label).max(72.), 20.),
                        true,
                        false,
                        NativeButtonKind::Secondary,
                    )
                    .clicked()
                    {
                        retry_requested = true;
                    }
                });
            } else if self.document.pending.is_some() || self.document.token.is_empty() {
                ui.add_space(12.);
                ui.horizontal(|ui| {
                    crate::spinner::show(ui);
                    ui.label(if en { "Loading..." } else { "正在加载…" });
                });
                if self.document.token.is_empty()
                    && self.document.pending.is_none()
                    && !api.committing
                    && file["exists"] != false
                {
                    self.document.pending = Some((
                        api.ipc(
                            "editor",
                            json!({"domain":file["domain"],"document":file["document"]}),
                        ),
                        PendingKind::Read,
                    ));
                }
            } else {
                let height = if native {
                    let confirm = if inline_confirm { 28. } else { 0. };
                    (ui.available_height() - footer_height - confirm).max(120.)
                } else {
                    (ui.available_height() - footer_height).max(120.)
                };
                let editor_id = ui.make_persistent_id((
                    "assistant-editor-text",
                    client,
                    self.selected.as_deref(),
                ));
                code_editor_ui(
                    ui,
                    &mut self.document.text,
                    language,
                    editor_id,
                    height,
                    saving,
                );
            }
            if inline_confirm {
                ui.add_space(6.);
                ui.colored_label(
                        WARNING,
                        if en {
                            "Closing the file editor discards edits that were never written to the file."
                        } else {
                            "关闭文件编辑器会丢弃尚未写入文件的修改。"
                        },
                    );
            }
            if native {
                let fill = ui.available_height() - footer_height;
                if fill > 0. {
                    ui.add_space(fill);
                }
            } else {
                ui.add_space(12.);
            }
            ui.separator();
            if native {
                ui.spacing_mut().item_spacing.y = 0.5;
                ui.add_space(((ui.available_height() - 20.).max(0.) / 2. - 2.25).max(0.));
            }
            ui.horizontal(|ui| {
                let (primary_label, secondary_label, primary_width) = if inline_confirm {
                    let discard_label = if en {
                        "Discard changes"
                    } else {
                        "放弃更改"
                    };
                    let keep_label = if en { "Keep Editing" } else { "继续编辑" };
                    (
                        discard_label,
                        keep_label,
                        native_tight_button_width(ui, discard_label).max(107.),
                    )
                } else {
                    let save_label = if en {
                        "Save and Close"
                    } else {
                        "保存并关闭"
                    };
                    let close_label = if en { "Close" } else { "关闭" };
                    (
                        save_label,
                        close_label,
                        (native_tight_button_width(ui, save_label) + 16.).max(107.),
                    )
                };
                let secondary_width = native_tight_button_width(ui, secondary_label).max(72.);
                let status = if inline_confirm {
                    if en {
                        "Discard unsaved changes?"
                    } else {
                        "放弃未保存的更改？"
                    }
                } else {
                    self.editor_footer_status.as_deref().unwrap_or("")
                };
                let status_width = (ui.available_width()
                    - file_footer_reserved_width(primary_width, secondary_width))
                .max(0.);
                let status_response = ui.add_sized(
                    Vec2::new(status_width, 20.),
                    egui::Label::new(
                        RichText::new(status)
                            .size(13.)
                            .color(ui.tokens().muted_foreground),
                    )
                    .truncate(),
                );
                if !status.is_empty() && status_response.hovered() {
                    status_response.on_hover_text(status);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.;
                    ui.spacing_mut().interact_size.y = 20.;
                    if inline_confirm {
                        if native_action_button(
                            ui,
                            primary_label,
                            Vec2::new(primary_width, 20.),
                            !saving,
                            false,
                            NativeButtonKind::Destructive,
                        )
                        .clicked()
                        {
                            discard_requested = true;
                        }
                        if native_action_button(
                            ui,
                            secondary_label,
                            Vec2::new(secondary_width, 20.),
                            !saving,
                            false,
                            NativeButtonKind::Secondary,
                        )
                        .clicked()
                        {
                            self.editor_confirm_discard = false;
                        }
                    } else {
                        let can_save = !saving
                            && !self.document.failed
                            && !self.document.token.is_empty()
                            && self.changed();
                        let response = native_action_button(
                            ui,
                            primary_label,
                            Vec2::new(primary_width, 20.),
                            can_save,
                            saving,
                            NativeButtonKind::Primary,
                        );
                        if response.clicked() {
                            self.editor_footer_status = Some(if en {
                                "Saving…".to_owned()
                            } else {
                                "正在保存…".to_owned()
                            });
                            self.document.pending = Some((
                                api.ipc(
                                    "editor",
                                    json!({
                                        "editor_token": self.document.token,
                                        "text": self.document.text,
                                    }),
                                ),
                                PendingKind::Save,
                            ));
                        }
                        if native_action_button(
                            ui,
                            secondary_label,
                            Vec2::new(secondary_width, 20.),
                            !saving,
                            false,
                            NativeButtonKind::Secondary,
                        )
                        .clicked()
                        {
                            close_requested = true;
                        }
                    }
                });
            });
            if !native {
                ui.add_space(4.);
            }
        };
        let viewport_close = if native {
            let viewport_builder = crate::providers::viewport::native_child_viewport(
                title,
                Vec2::new(900., 560.),
                if cfg!(target_os = "windows") {
                    Vec2::new(900., 560.)
                } else {
                    Vec2::new(720., 420.)
                },
                true,
            );
            ctx.show_viewport_immediate(viewport_id, viewport_builder, |ctx, _| {
                record_child_viewport(ctx, viewport_id);
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(ui.tokens().background).inner_margin(
                        egui::Margin {
                            left: 14,
                            right: 12,
                            top: 6,
                            bottom: 0,
                        },
                    ))
                    .show_inside(ctx, &mut draw);
                ctx.input(|input| input.viewport().close_requested())
            })
        } else {
            crate::providers::viewport::web_dialog(
                &ctx,
                egui::Id::new(("assistant-file-editor", client)),
                title,
                Vec2::new(878., 560.),
                draw,
            )
            .1
        };
        if retry_requested {
            self.document.failed = false;
            self.error = None;
        }
        if discard_requested {
            self.discard_editor(api);
        } else if close_requested
            || viewport_close
            || (self.editor_confirm_discard && !inline_confirm)
        {
            self.request_editor_close(api, &ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_apply_refreshes_files_without_clearing_the_pane() {
        let mut api = Api::new(
            egui::Context::default(),
            "http://127.0.0.1:9".into(),
            None,
            None,
        );
        let mut assistant = Assistant {
            client: "claude".into(),
            files: Some(vec![json!({"id":"settings"})]),
            apply_pending: Some(42),
            pending_feature: Some(("auto_memory".into(), true)),
            ..Assistant::default()
        };
        api.insert_test_reply(42, Ok(json!({"revision":2})));
        assistant.handle_completions(&mut api);
        assert!(assistant.files.is_some());
        assert!(assistant.files_pending.is_some());
        assert!(assistant.pending_feature.is_some());
        api.loading = false;
        assistant.handle_completions(&mut api);
        assert!(assistant.pending_feature.is_none());
    }

    #[test]
    fn external_file_failure_stops_automatic_retries() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        api.snapshot = json!({"revision":1,"domains":{"codex":{}}}).into();
        let mut assistant = Assistant {
            client: "codex".into(),
            files_pending: Some(712),
            ..Assistant::default()
        };
        api.insert_test_reply(712, Err("read failed".into()));
        for _ in 0..3 {
            let _ = ctx.run_ui(Default::default(), |ui| {
                assistant.show(ui, &mut api, "codex")
            });
            assert_eq!(assistant.files_error.as_deref(), Some("read failed"));
            assert!(assistant.files_pending.is_none());
        }
    }

    #[test]
    fn client_navigation_reuses_rows_during_file_and_plugin_reads() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        api.snapshot = json!({"revision":1,"domains":{"claude":{},"codex":{}}}).into();
        let mut assistant = Assistant {
            client: "codex".into(),
            files: Some(vec![
                json!({"client":"claude","id":"settings","domain":"claude","document":"settings","name":"settings.json","exists":true}),
            ]),
            files_pending: Some(713),
            ..Assistant::default()
        };
        assistant.plugin.pending = Some((714, "status".into()));
        let _ = ctx.run_ui(Default::default(), |ui| {
            assistant.show(ui, &mut api, "claude")
        });
        assert_eq!(assistant.selected.as_deref(), Some("settings"));
        assert_eq!(assistant.files_pending, Some(713));
        assert_eq!(assistant.plugin.pending.as_ref().map(|p| p.0), Some(714));
        assert!(assistant.document.pending.is_none());
        assert!(!assistant.busy(&api));
    }

    #[test]
    fn claude_api_switch_keeps_client_files_visible_during_snapshot_refresh() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        api.snapshot = json!({"language":"en","revision":1,"domains":{}}).into();
        api.loading = false;

        let files = vec![json!({
            "client":"claude",
            "id":"settings",
            "domain":"claude",
            "document":"settings",
            "name":"settings.json",
            "exists":false,
            "path":"/tmp/settings.json",
            "display_path":"/tmp/settings.json"
        })];
        let mut assistant = Assistant {
            client: "claude".into(),
            files: Some(files.clone()),
            ..Assistant::default()
        };
        assistant.switch_claude_api(&mut api, true);
        let (request, _) = assistant.claude_request.unwrap();
        api.insert_test_reply(request, Ok(json!({"applied":true,"staged":false})));

        assistant.poll_claude_api(&mut api);

        let frame = ctx.run_ui(Default::default(), |ui| {
            assistant.show(ui, &mut api, "claude");
        });
        let visible = |label: &str| {
            frame.shapes.iter().any(|item| {
                matches!(&item.shape, egui::Shape::Text(text) if text.galley.text() == label)
            })
        };
        assert!(visible("Use Young Router API"));
        assert!(visible("settings.json"));
        assert!(!visible("Loading client files…"));
        assert!(api.loading);
        assert_eq!(assistant.claude_refresh, Some(true));

        let refresh = assistant
            .files_pending
            .expect("background file list request");
        let mut updated = files[0].clone();
        updated["exists"] = true.into();
        api.insert_test_reply(refresh, Ok(json!({"files":[updated]})));
        assistant.handle_completions(&mut api);
        assert_eq!(assistant.files, Some(vec![updated]));
    }

    fn claude_api_fixture(ctx: &egui::Context) -> (Assistant, Api) {
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        api.snapshot = json!({"language":"en","revision":1,"domains":{}}).into();
        api.loading = false;
        let assistant = Assistant {
            client: "claude".into(),
            ..Assistant::default()
        };
        (assistant, api)
    }

    fn enable_claude_api(assistant: &mut Assistant, api: &mut Api) {
        assistant.switch_claude_api(api, true);
        let (request, _) = assistant.claude_request.unwrap();
        api.insert_test_reply(request, Ok(json!({"applied":true,"staged":false})));
        assistant.poll_claude_api(api);
        assert!(api.loading);
        assert!(assistant.plugin.pending.is_none());
        api.loading = false;
        assistant.poll_claude_api(api);
    }

    #[test]
    fn claude_api_offer_waits_for_snapshot_refresh_before_plugin_status() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let (mut assistant, mut api) = claude_api_fixture(&ctx);
        assistant.switch_claude_api(&mut api, true);
        let (request, _) = assistant.claude_request.unwrap();
        api.insert_test_reply(
            request,
            Ok(json!({"revision":2,"applied":true,"staged":false})),
        );
        assistant.poll_claude_api(&mut api);
        assert!(assistant.plugin.offer);
        assert!(assistant.plugin.pending.is_none());
        assert!(api.loading);
        assistant.poll_claude_api(&mut api);
        assert!(assistant.plugin.pending.is_none());

        api.loading = false;
        assistant.poll_claude_api(&mut api);
        assert_eq!(
            assistant.plugin.pending.as_ref().map(|(_, op)| op.as_str()),
            Some("status")
        );
    }

    #[test]
    fn claude_api_enable_hands_an_installed_plugin_to_takeover() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let (mut assistant, mut api) = claude_api_fixture(&ctx);
        enable_claude_api(&mut assistant, &mut api);

        let (status, operation) = assistant
            .plugin
            .pending
            .clone()
            .expect("plugin status request");
        assert_eq!(operation, "status");
        assert!(assistant.plugin.offer);
        api.insert_test_reply(
            status,
            Ok(json!({"action_summary":{"installed":true,"available":true,"enabled":false}})),
        );
        assistant.handle_completions(&mut api);

        let (takeover, operation) = assistant.plugin.pending.clone().expect("takeover request");
        assert_eq!(operation, "takeover");
        api.insert_test_reply(
            takeover,
            Ok(json!({"action_summary":{"installed":true,"available":true,"enabled":true}})),
        );
        assistant.handle_completions(&mut api);

        assert!(!assistant.plugin.offer);
        assert!(assistant.plugin.pending.is_none());
        assert_eq!(
            assistant.plugin.state.as_ref().unwrap()["enabled"],
            json!(true)
        );
    }

    #[test]
    fn claude_api_enable_prompts_for_missing_plugin_then_takes_over_after_install() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let (mut assistant, mut api) = claude_api_fixture(&ctx);
        enable_claude_api(&mut assistant, &mut api);

        let (status, _) = assistant
            .plugin
            .pending
            .clone()
            .expect("plugin status request");
        api.insert_test_reply(
            status,
            Ok(json!({"action_summary":{"installed":false,"available":true,"enabled":false}})),
        );
        assistant.handle_completions(&mut api);

        assert!(assistant.plugin.install_confirm);
        assert!(assistant.plugin.pending.is_none());
        assistant.answer_plugin_install(&mut api, DecisionResult::Confirm);
        let (install, operation) = assistant.plugin.pending.clone().expect("install request");
        assert_eq!(operation, "install");
        assert!(!assistant.plugin.install_confirm);
        api.insert_test_reply(
            install,
            Ok(json!({"action_summary":{"installed":true,"available":true,"enabled":false}})),
        );
        assistant.handle_completions(&mut api);

        let (takeover, operation) = assistant
            .plugin
            .pending
            .clone()
            .expect("takeover after install");
        assert_eq!(operation, "takeover");
        api.insert_test_reply(
            takeover,
            Ok(json!({"action_summary":{"installed":true,"available":true,"enabled":true}})),
        );
        assistant.handle_completions(&mut api);

        assert!(!assistant.plugin.offer);
        assert!(assistant.plugin.pending.is_none());
        assert_eq!(
            assistant.plugin.state.as_ref().unwrap()["enabled"],
            json!(true)
        );
    }

    #[test]
    fn claude_api_enable_stops_when_the_plugin_cli_is_unavailable() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let (mut assistant, mut api) = claude_api_fixture(&ctx);
        enable_claude_api(&mut assistant, &mut api);

        let (status, _) = assistant
            .plugin
            .pending
            .clone()
            .expect("plugin status request");
        api.insert_test_reply(
            status,
            Ok(json!({"action_summary":{"installed":false,"available":false,"enabled":false}})),
        );
        assistant.handle_completions(&mut api);

        assert!(!assistant.plugin.offer);
        assert!(!assistant.plugin.install_confirm);
        assert!(assistant.plugin.pending.is_none());
        assert_eq!(
            api.message,
            Some((false, "Claude Code CLI not found".to_owned()))
        );
    }

    #[test]
    fn claude_plugin_install_prompt_can_be_cancelled() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let (mut assistant, mut api) = claude_api_fixture(&ctx);
        enable_claude_api(&mut assistant, &mut api);

        let (status, _) = assistant
            .plugin
            .pending
            .clone()
            .expect("plugin status request");
        api.insert_test_reply(
            status,
            Ok(json!({"action_summary":{"installed":false,"available":true,"enabled":false}})),
        );
        assistant.handle_completions(&mut api);
        assert!(assistant.plugin.install_confirm);

        assistant.answer_plugin_install(&mut api, DecisionResult::Cancel);
        assert!(!assistant.plugin.offer);
        assert!(!assistant.plugin.install_confirm);
        assert!(assistant.plugin.pending.is_none());
    }

    #[test]
    fn claude_plugin_status_refresh_does_not_take_over_without_an_api_offer() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let (mut assistant, mut api) = claude_api_fixture(&ctx);
        assistant.request_plugin(&mut api, "status");

        let (status, _) = assistant
            .plugin
            .pending
            .clone()
            .expect("plugin status request");
        api.insert_test_reply(
            status,
            Ok(json!({"action_summary":{"installed":true,"available":true,"enabled":false}})),
        );
        assistant.handle_completions(&mut api);

        assert!(assistant.plugin.pending.is_none());
        assert!(!assistant.plugin.offer);
        assert!(!assistant.plugin.install_confirm);
    }

    #[test]
    fn embedded_editor_keeps_discard_prompt_until_cancelled() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        api.snapshot = json!({"language":"en","revision":1,"domains":{}}).into();
        let file = json!({"name":"test.toml", "exists":true});
        let mut editor = Assistant::default();
        editor.begin_edit(file.clone());
        editor.document.text = "edited = true".into();
        editor.document.token = "test".into();
        let mut frame = |escape| {
            let mut input = egui::RawInput::default();
            if escape {
                input.events.push(egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let result = ctx.run_ui(input, |ui| {
                editor.editor_window(ui, &mut api, "codex", true, &file)
            });
            assert!(editor.editor_open && editor.changed());
            result.shapes.iter().any(|item| matches!(&item.shape, egui::Shape::Text(text) if text.galley.text()=="Keep Editing"))
        };
        frame(false);
        frame(false);
        frame(true);
        frame(false);
        assert!(frame(false));
        frame(true);
        assert!(!frame(false));
    }

    fn run_ui(mut add_contents: impl FnMut(&mut Ui)) {
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| add_contents(ui));
        });
    }

    fn section_colors(job: &egui::text::LayoutJob, needle: &str) -> Vec<(String, Color32)> {
        let start = job.text.find(needle).expect("needle must occur in job");
        let end = start + needle.len();
        job.sections
            .iter()
            .filter_map(|section| {
                let overlap_start = section.byte_range.start.max(start);
                let overlap_end = section.byte_range.end.min(end);
                (overlap_start < overlap_end).then(|| {
                    (
                        job.text[overlap_start..overlap_end].to_owned(),
                        section.format.color,
                    )
                })
            })
            .collect()
    }

    fn assert_sections_cover(job: &egui::text::LayoutJob) {
        let mut cursor = 0;
        for section in &job.sections {
            assert_eq!(section.byte_range.start, cursor);
            assert!(section.byte_range.end >= section.byte_range.start);
            cursor = section.byte_range.end;
        }
        assert_eq!(cursor, job.text.len());
    }

    fn assert_plain(job: &egui::text::LayoutJob, needle: &str) {
        let colors = section_colors(job, needle);
        assert!(
            !colors.is_empty(),
            "expected plain text section for {needle:?}"
        );
        assert!(
            colors.iter().all(|(_, color)| *color == editor_ink()),
            "expected plain editor ink for {needle:?}, got {colors:?}"
        );
    }

    #[test]
    fn editor_language_uses_metadata_then_file_extension() {
        assert_eq!(
            EditorLanguage::from_file(&json!({"language": "json"})),
            EditorLanguage::Json
        );
        assert_eq!(
            EditorLanguage::from_file(&json!({"language": "jsonc"})),
            EditorLanguage::Json
        );
        assert_eq!(
            EditorLanguage::from_file(&json!({"language": "yaml"})),
            EditorLanguage::Yaml
        );
        assert_eq!(
            EditorLanguage::from_file(&json!({"language": "toml"})),
            EditorLanguage::Toml
        );
        assert_eq!(
            EditorLanguage::from_file(&json!({"language": "text"})),
            EditorLanguage::Text
        );
        assert_eq!(
            EditorLanguage::from_file(&json!({"name": "settings.YML"})),
            EditorLanguage::Yaml
        );
        assert_eq!(
            EditorLanguage::from_file(&json!({"display_path": "~/.codex/config.toml"})),
            EditorLanguage::Toml
        );
        assert_eq!(
            EditorLanguage::from_file(&json!({"name": "README.md"})),
            EditorLanguage::Text
        );
    }

    #[test]
    fn json_highlighting_matches_ace_textmate_semantics() {
        let text = r#"{
  "name": "a\n",
  "count": 12,
  "enabled": true
}
// ready
"#;
        let job = syntax_layout_job(text, EditorLanguage::Json, 600.0);
        assert_eq!(job.text, text);
        assert_sections_cover(&job);
        assert_eq!(
            section_colors(&job, r#""name""#),
            vec![(r#""name""#.to_owned(), syntax_color(SyntaxKind::Variable))]
        );
        assert_eq!(
            section_colors(&job, r#""a"#),
            vec![(r#""a"#.to_owned(), syntax_color(SyntaxKind::String))]
        );
        assert_eq!(
            section_colors(&job, r#"\n"#),
            vec![(r#"\n"#.to_owned(), syntax_color(SyntaxKind::Escape))]
        );
        assert_eq!(
            section_colors(&job, "12"),
            vec![("12".to_owned(), syntax_color(SyntaxKind::Number))]
        );
        assert_eq!(
            section_colors(&job, "true"),
            vec![("true".to_owned(), syntax_color(SyntaxKind::Boolean))]
        );
        assert_eq!(
            section_colors(&job, "// ready"),
            vec![("// ready".to_owned(), syntax_color(SyntaxKind::Comment))]
        );
    }

    #[test]
    fn yaml_highlighting_matches_ace_textmate_semantics() {
        let text = "model: \"gpt\"\ncount: 12\nenabled: true\nitems:\n  - alpha\nscript: |\n  echo hi\nnext: ready\n# note\n";
        let job = syntax_layout_job(text, EditorLanguage::Yaml, 600.0);
        assert_eq!(job.text, text);
        assert_sections_cover(&job);
        assert_eq!(
            section_colors(&job, "model"),
            vec![("model".to_owned(), syntax_color(SyntaxKind::MetaTag))]
        );
        assert_eq!(
            section_colors(&job, ":"),
            vec![(":".to_owned(), syntax_color(SyntaxKind::Keyword))]
        );
        assert_eq!(
            section_colors(&job, "\"gpt\""),
            vec![("\"gpt\"".to_owned(), syntax_color(SyntaxKind::String))]
        );
        assert_eq!(
            section_colors(&job, "12"),
            vec![("12".to_owned(), syntax_color(SyntaxKind::Number))]
        );
        assert_eq!(
            section_colors(&job, "true"),
            vec![("true".to_owned(), syntax_color(SyntaxKind::Boolean))]
        );
        assert_eq!(
            section_colors(&job, "-"),
            vec![("-".to_owned(), syntax_color(SyntaxKind::ListMarkup))]
        );
        assert_eq!(
            section_colors(&job, "echo hi"),
            vec![("echo hi".to_owned(), syntax_color(SyntaxKind::String))]
        );
        assert_eq!(
            section_colors(&job, "# note"),
            vec![("# note".to_owned(), syntax_color(SyntaxKind::Comment))]
        );
    }

    #[test]
    fn toml_highlighting_matches_ace_textmate_semantics() {
        let text = "[model_providers.corp]\nbase_url = \"https://example.test/v1\"\ncount = 12\nenabled = true # ready\nwhen = 2026-12-21T08:30:00Z\n";
        let job = syntax_layout_job(text, EditorLanguage::Toml, 600.0);
        assert_eq!(job.text, text);
        assert_sections_cover(&job);
        assert_eq!(
            section_colors(&job, "[model_providers.corp]"),
            vec![(
                "[model_providers.corp]".to_owned(),
                syntax_color(SyntaxKind::Variable)
            )]
        );
        assert_eq!(
            section_colors(&job, "\"https://example.test/v1\""),
            vec![(
                "\"https://example.test/v1\"".to_owned(),
                syntax_color(SyntaxKind::String)
            )]
        );
        assert_eq!(
            section_colors(&job, "12"),
            vec![("12".to_owned(), syntax_color(SyntaxKind::Number))]
        );
        assert_eq!(
            section_colors(&job, "true"),
            vec![("true".to_owned(), syntax_color(SyntaxKind::Boolean))]
        );
        assert_eq!(
            section_colors(&job, "# ready"),
            vec![("# ready".to_owned(), syntax_color(SyntaxKind::Comment))]
        );
        assert_plain(&job, "base_url");
        assert_plain(&job, "2026-12-21T08:30:00Z");
    }

    #[test]
    fn wrapped_rows_map_back_to_logical_gutter_lines() {
        run_ui(|ui| {
            ui.set_max_width(180.0);
            let text = "one two three four five six seven eight nine ten\nsecond\n";
            let job = syntax_layout_job(text, EditorLanguage::Text, 96.0);
            let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
            let rows = logical_line_rows(&galley);
            assert_eq!(rows.len(), 3);
            assert!(galley.rows.len() > rows.len());
            let (first_top, first_bottom) = logical_line_bounds(&galley, &rows, 0);
            let (second_top, _) = logical_line_bounds(&galley, &rows, 1);
            assert!(first_bottom - first_top > editor_line_height());
            assert!((first_bottom - second_top).abs() < 0.01);
            assert_eq!(active_line_index(text, 0), 0);
            assert_eq!(active_line_index(text, 49), 1);
            assert_eq!(editor_gutter_width("one\ntwo"), 48.0);
            assert_eq!(editor_gutter_width(&"x\n".repeat(9)), 56.0);
            assert_eq!(editor_gutter_width(&"x\n".repeat(100)), 64.0);
        });
    }

    #[test]
    fn code_editor_widget_renders_highlighted_content_without_mutating_text() {
        run_ui(|ui| {
            ui.set_max_width(420.0);
            let original = "{\n  \"name\": \"value\",\n  \"count\": 12\n}\n".to_owned();
            let mut text = original.clone();
            let response = code_editor_ui(
                ui,
                &mut text,
                EditorLanguage::Json,
                egui::Id::new("assistant-editor-test"),
                480.0,
                false,
            );
            assert_eq!(text, original);
            assert!(response.rect.width() > 0.0);
            assert!(response.rect.height() >= 24.0 * editor_line_height());
        });
    }

    #[test]
    fn footer_reserves_action_width() {
        assert_eq!(file_footer_reserved_width(107.0, 72.0), 197.0);
    }

    #[test]
    fn a_file_row_names_its_document_and_states_only_a_missing_file() {
        assert_eq!(file_row_note(true, true), None);
        assert_eq!(file_row_note(false, true), None);
        assert_eq!(file_row_note(true, false), Some("Not found"));
        assert_eq!(file_row_note(false, false), Some("未找到"));
        assert_eq!(
            file_row_action_label("Edit file", "~/.codex/config.toml"),
            "Edit file: ~/.codex/config.toml"
        );
        assert_eq!(
            file_row_action_label("在 Finder 中显示", "~/.claude/settings.json"),
            "在 Finder 中显示: ~/.claude/settings.json"
        );
    }
    #[test]
    fn a_missing_file_states_itself_beside_the_row_action() {
        for (exists, expected) in [(true, None), (false, Some("Not found"))] {
            let ctx = egui::Context::default();
            let row = json!({
                "id": "codex-config",
                "name": "config.toml",
                "display_path": "~/.codex/config.toml",
                "path": "/tmp/config.toml",
                "exists": exists,
            });
            let assistant = Assistant::default();
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    assistant.file_row(ui, &row, true, true);
                });
            });
            let painted = output.shapes.iter().any(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => text.galley.text() == "Not found",
                _ => false,
            });
            assert_eq!(painted, expected.is_some());
        }
    }

    #[test]
    fn client_feature_rows_follow_the_snapshot_without_an_editor_document() {
        let snapshot = json!({
            "domains": {
                "codex": {
                    "standalone_search": true,
                    "structured": {"features": {
                        "web_search_use": true,
                        "image_generation_use": false,
                        "custom_surface_use": null,
                        "browser_use": true,
                        "computer_use": true,
                        "plain_setting": true
                    }}
                },
                "claude": {"clients": {"claudeCode": {
                    "nonstream_fallback_enabled": "yes",
                    "auto_mode_enabled": false,
                    "auto_memory_enabled": "off"
                }}}
            }
        });
        let codex = feature_toggle_rows(&snapshot, "codex");
        let rows: Vec<_> = codex
            .iter()
            .map(|(feature, enabled, _, _, _, _)| (feature.as_str(), *enabled))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("standalone_search", true),
                ("custom_surface_use", false),
                ("image_generation_use", false),
                ("web_search_use", true),
            ]
        );
        assert_eq!(codex[1].2, "custom_surface_use");
        assert_eq!(codex[1].3, "custom_surface_use");
        let claude = feature_toggle_rows(&snapshot, "claude");
        let rows: Vec<_> = claude
            .iter()
            .map(|(feature, enabled, _, _, _, _)| (feature.as_str(), *enabled))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("nonstream_fallback", true),
                ("auto_mode", false),
                ("auto_memory", false),
            ]
        );
        assert_eq!(
            feature_toggle_rows(&json!({}), "claude")
                .last()
                .map(|row| row.1),
            Some(true),
            "auto memory defaults on when the snapshot field is absent"
        );
    }

    #[test]
    fn clean_direct_api_form_adopts_an_external_snapshot_change() {
        let original = json!({
            "base_url": "https://old.test/v1",
            "model": "old-model",
            "model_catalog_url": "https://old.test/catalog.json",
            "auth_mode": "bearer",
            "key_configured": true,
            "key_fingerprint": "alpha"
        });
        let mut direct = DirectApi {
            open: true,
            base_url: original["base_url"].as_str().unwrap().into(),
            model: original["model"].as_str().unwrap().into(),
            catalog: original["model_catalog_url"].as_str().unwrap().into(),
            auth_mode: original["auth_mode"].as_str().unwrap().into(),
            baseline_base_url: original["base_url"].as_str().unwrap().into(),
            baseline_model: original["model"].as_str().unwrap().into(),
            baseline_catalog: original["model_catalog_url"].as_str().unwrap().into(),
            baseline_auth_mode: original["auth_mode"].as_str().unwrap().into(),
            baseline_fingerprint: direct_api_connection_fingerprint(&original),
            fitted_height: DIRECT_API_INITIAL_HEIGHT,
            footer_height: DIRECT_API_CHROME_HEIGHT,
            ..DirectApi::default()
        };
        let external = json!({
            "base_url": "https://new.test/v1",
            "model": "new-model",
            "model_catalog_url": "https://new.test/catalog.json",
            "auth_mode": "x-api-key",
            "key_configured": true,
            "key_fingerprint": "beta"
        });
        assert!(direct.adopt_snapshot(&external));
        assert_eq!(direct.base_url, "https://new.test/v1");
        assert_eq!(direct.baseline_model, "new-model");
        assert_eq!(direct.auth_mode, "x-api-key");
        assert!(direct.key_reset);
        assert!(!direct.key_edited);
        assert!(!direct.adopt_snapshot(&external));

        direct.base_url.push_str("/edited");
        let third = json!({
            "base_url": "https://third.test/v1",
            "model": "third-model",
            "model_catalog_url": "https://third.test/catalog.json",
            "auth_mode": "bearer",
            "key_configured": false,
            "key_fingerprint": ""
        });
        assert!(!direct.adopt_snapshot(&third));
        assert_eq!(direct.base_url, "https://new.test/v1/edited");
    }

    #[test]
    fn direct_api_fingerprint_and_fitted_height_cover_dynamic_state() {
        let first = json!({
            "base_url": "https://one.test",
            "model": "m",
            "model_catalog_url": "",
            "auth_mode": "bearer",
            "key_configured": true,
            "key_fingerprint": "one"
        });
        let mut changed = first.clone();
        changed["key_fingerprint"] = json!("two");
        assert_ne!(
            direct_api_connection_fingerprint(&first),
            direct_api_connection_fingerprint(&changed)
        );
        assert_eq!(direct_api_fitted_height(180., 46.), 300.);
        assert_eq!(direct_api_fitted_height(274., 46.), 338.);
        assert_eq!(direct_api_fitted_height(900., 46.), 760.);
        assert_eq!(direct_api_fitted_height(0., 46.), 316.);
    }

    #[test]
    fn plugin_status_signature_tracks_claude_revision_and_file_refresh() {
        let snapshot = json!({"domains": {"claude": {"revision": 7}}});
        assert_eq!(claude_plugin_signature(&snapshot, 2), (7, 2));
        assert_ne!(
            claude_plugin_signature(&snapshot, 2),
            claude_plugin_signature(&snapshot, 3)
        );
        let revised = json!({"domains": {"claude": {"revision": 8}}});
        assert_ne!(
            claude_plugin_signature(&snapshot, 2),
            claude_plugin_signature(&revised, 2)
        );
    }

    #[test]
    fn read_only_code_editor_keeps_selection_and_copy_shortcuts_without_editing() {
        use eframe::egui::{Event, Key, Modifiers, RawInput};

        fn frame(
            ctx: &egui::Context,
            text: &mut String,
            id: egui::Id,
            events: Vec<Event>,
        ) -> egui::FullOutput {
            ctx.run(
                RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(480., 360.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    ctx.memory_mut(|memory| memory.request_focus(id));
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.set_max_width(420.);
                        code_editor_ui(ui, text, EditorLanguage::Text, id, 220., true);
                    });
                },
            )
        }

        let ctx = egui::Context::default();
        let original = "alpha\nbeta\n".to_owned();
        let mut text = original.clone();
        let id = egui::Id::new("read-only-editor-shortcut-test");
        let _ = frame(&ctx, &mut text, id, vec![]);
        let _ = frame(
            &ctx,
            &mut text,
            id,
            vec![Event::Key {
                key: Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
        );
        let state = egui::TextEdit::load_state(&ctx, id).expect("editor state");
        let range = state.cursor.char_range().expect("cursor range");
        assert_eq!(range.as_sorted_char_range(), 0..original.chars().count());
        assert_eq!(text, original);

        let _ = frame(&ctx, &mut text, id, vec![Event::Text("x".to_owned())]);
        assert_eq!(text, original);

        let output = frame(&ctx, &mut text, id, vec![Event::Copy]);
        assert!(output.platform_output.commands.iter().any(|command| {
            matches!(command, egui::OutputCommand::CopyText(copied) if copied == "alpha\n")
        }));

        let _ = frame(
            &ctx,
            &mut text,
            id,
            vec![Event::Key {
                key: Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
        );
        let output = frame(&ctx, &mut text, id, vec![Event::Copy]);
        assert!(output.platform_output.commands.iter().any(|command| {
            matches!(command, egui::OutputCommand::CopyText(copied) if copied == &original)
        }));

        let output = frame(&ctx, &mut text, id, vec![Event::Cut]);
        let copied: Vec<&str> = output
            .platform_output
            .commands
            .iter()
            .filter_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(copied, [original.as_str()]);
        assert_eq!(text, original);
    }

    #[test]
    fn code_editor_copy_text_uses_the_current_line_for_an_empty_selection() {
        use eframe::egui::text::{CCursor, CCursorRange};

        let text = "alpha\nbeta\n";
        let selected = CCursorRange::two(CCursor::new(1), CCursor::new(3));
        assert_eq!(code_editor_copy_text(text, &selected), "lp");
        assert_eq!(
            code_editor_copy_text(text, &CCursorRange::one(CCursor::new(1))),
            "alpha\n"
        );
        assert_eq!(
            code_editor_copy_text(text, &CCursorRange::one(CCursor::new(7))),
            "beta\n"
        );
        assert_eq!(
            code_editor_copy_text("", &CCursorRange::one(CCursor::new(0))),
            "\n"
        );
    }
}
