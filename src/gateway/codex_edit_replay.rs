//! Recognize literal edits in Codex replay records without running the script.

use serde_json::Value;
use std::collections::HashSet;
use std::sync::OnceLock;

pub(super) type Edit = ((String, String), String, String);

const MAX_COMMAND: usize = 8192;

pub(super) struct EditRun {
    target: Option<(String, String)>,
    last: Option<String>,
    seen: HashSet<String>,
    noops: usize,
    revisits: usize,
}

impl EditRun {
    pub(super) fn new() -> Self {
        Self {
            target: None,
            last: None,
            seen: HashSet::new(),
            noops: 0,
            revisits: 0,
        }
    }

    pub(super) fn observe(&mut self, edit: Option<&Edit>) -> usize {
        let Some(((workdir, path), old, new)) = edit else {
            self.target = None;
            self.last = None;
            self.seen.clear();
            self.noops = 0;
            self.revisits = 0;
            return 0;
        };
        let target = (workdir.clone(), path.clone());
        if self.target.as_ref() != Some(&target) {
            self.noops = 0;
        }
        if self.target.as_ref() != Some(&target) || self.last.as_deref() != Some(old.as_str()) {
            self.seen = HashSet::from([old.clone()]);
            self.revisits = 0;
        }
        self.noops = if old == new { self.noops + 1 } else { 0 };
        let revisited = old != new && self.seen.contains(new);
        if revisited {
            self.revisits += 1;
        }
        self.seen.insert(new.clone());
        self.target = Some(target);
        self.last = Some(new.clone());
        if revisited {
            self.noops.max(self.revisits)
        } else {
            self.noops
        }
    }
}

#[derive(Default)]
pub(super) struct AlternatingToolRun {
    previous: Option<(Option<String>, String, String, String)>,
    before_previous: Option<(Option<String>, String, String, String)>,
    length: usize,
    reminded: bool,
}

impl AlternatingToolRun {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn reset(&mut self) {
        self.previous = None;
        self.before_previous = None;
        self.length = 0;
        self.reminded = false;
    }

    pub(super) fn mark_reminded(&mut self) {
        self.reminded = true;
    }

    pub(super) fn observe(&mut self, pair: (Option<String>, String, String, String)) {
        if self.previous.as_ref().is_none_or(|previous| {
            pair.0 == previous.0 && pair.1 == previous.1 && pair.2 == previous.2
        }) {
            self.length = 1;
            self.reminded = false;
        } else if self.before_previous.as_ref() == Some(&pair) {
            self.length += 1;
        } else {
            self.length = 2;
            self.reminded = false;
        }
        self.before_previous = self.previous.take();
        self.previous = Some(pair);
    }

    pub(super) fn just_detected(&self) -> bool {
        self.length == 6 && !self.reminded
    }
}

fn empty_success(text: &str) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(concat!(
                r"\A(?:Process exited with code 0(?:\r?\n)?|",
                r"Chunk ID: [0-9a-fA-F]{6}\r?\n",
                r"Wall time: [0-9]+(?:\.[0-9]+)? seconds\r?\n",
                r"Process exited with code 0\r?\nOriginal token count: 0\r?\nOutput:\r?\n)\z"
            ))
            .unwrap()
        })
        .is_match(text)
}

fn posix_shell(text: &str) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| regex::Regex::new(r"\A(?:(?:/usr)?/bin/)?(?:sh|bash|dash|zsh)\z").unwrap())
        .is_match(text)
}

fn coding_cookie(line: &str) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    let pattern = PATTERN
        .get_or_init(|| regex::Regex::new(r"[ \t\x0c]*#.*?coding[:=][ \t]*[-\w.]+").unwrap());
    pattern.find(line).is_some_and(|found| found.start() == 0)
}

pub(super) fn literal_edit(call: &Value, output: &Value, codex_client: bool) -> Option<Edit> {
    if !call.is_object() || call.get("type").and_then(Value::as_str) != Some("function_call") {
        return None;
    }
    let completed = |value: &Value| value.is_null() || value.as_str() == Some("completed");
    if !completed(call.get("status").unwrap_or(&Value::Null)) {
        return None;
    }
    let namespace = call.get("namespace");
    match namespace {
        None | Some(Value::Null) => {}
        Some(value) if value.as_str() == Some("functions") => {}
        _ => return None,
    }
    let name = call.get("name").and_then(Value::as_str);
    if !matches!(name, Some("exec_command" | "functions__exec_command")) {
        return None;
    }
    let namespace_is_null = namespace.is_none_or(Value::is_null);
    if namespace_is_null && name == Some("exec_command") && !codex_client {
        return None;
    }
    let Some(output) = output.as_str() else {
        return None;
    };
    if output.chars().count() > 256 || !empty_success(output) {
        return None;
    }

    let arguments = match call.get("arguments") {
        Some(Value::String(text)) => {
            if text.chars().count() > 65_536 {
                return None;
            }
            super::codex_contract::strict_json(text)?
        }
        Some(value) => value.clone(),
        None => return None,
    };
    if !arguments.is_object() {
        return None;
    }
    if let Some(shell) = arguments.get("shell")
        && !shell.is_null()
        && !shell.as_str().is_some_and(posix_shell)
    {
        return None;
    }
    let command = arguments.get("cmd").and_then(Value::as_str)?;
    let workdir = arguments.get("workdir").and_then(Value::as_str)?;
    if workdir.chars().count() > 4096 || workdir.trim().is_empty() || workdir.contains('\0') {
        return None;
    }
    heredoc_edit(command, workdir)
}

fn heredoc_edit(command: &str, workdir: &str) -> Option<Edit> {
    if command.chars().count() > MAX_COMMAND || command.contains('\r') || command.contains('\0') {
        return None;
    }
    let command = command.trim_end_matches('\n');
    let lines: Vec<&str> = command.split('\n').collect();
    if lines.is_empty() {
        return None;
    }
    let delimiter = header_delimiter(lines[0])?;
    if lines.len() < 2 || *lines.last()? != delimiter {
        return None;
    }
    let body = &lines[1..lines.len() - 1];
    if body.iter().any(|line| *line == delimiter) {
        return None;
    }
    if body.iter().take(2).any(|line| coding_cookie(line)) {
        return None;
    }
    let source = format!("{}\n", body.join("\n"));
    let (path, old, new) = parse_heredoc_body(&source)?;
    Some(((workdir.to_owned(), path), old, new))
}

fn header_delimiter(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    let rest = line.get(i..)?;
    if !rest.starts_with("python") {
        return None;
    }
    i += "python".len();
    if bytes.get(i) == Some(&b'3') {
        i += 1;
    }
    let mut j = i;
    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
        j += 1;
    }
    if j > i && bytes.get(j) == Some(&b'-') {
        i = j + 1;
    }
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if !line.get(i..).is_some_and(|rest| rest.starts_with("<<")) {
        return None;
    }
    i += 2;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    let quote = *bytes.get(i)?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    i += 1;
    let start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    let identifier = &line[start..i];
    if identifier.is_empty() || identifier.len() > 64 {
        return None;
    }
    let first = identifier.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    if bytes.get(i) != Some(&quote) {
        return None;
    }
    i += 1;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    (i == bytes.len()).then(|| identifier.to_owned())
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Name(String),
    Str(String),
    Op(char),
    Newline,
    Other,
}

fn read_quoted(chars: &[char], start: usize, raw: bool) -> Option<(String, usize)> {
    let quote = *chars.get(start)?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let triple = chars.get(start + 1) == Some(&quote) && chars.get(start + 2) == Some(&quote);
    let mut i = start + if triple { 3 } else { 1 };
    let mut value = String::new();
    while i < chars.len() {
        let ch = chars[i];
        if ch == quote {
            if triple {
                if chars.get(i + 1) == Some(&quote) && chars.get(i + 2) == Some(&quote) {
                    return Some((value, i + 3));
                }
                value.push(ch);
                i += 1;
                continue;
            }
            return Some((value, i + 1));
        }
        if ch == '\\' {
            let next = *chars.get(i + 1)?;
            if raw {
                value.push('\\');
                value.push(next);
                i += 2;
                continue;
            }
            match next {
                'n' => value.push('\n'),
                't' => value.push('\t'),
                'r' => value.push('\r'),
                '\\' => value.push('\\'),
                '\'' => value.push('\''),
                '"' => value.push('"'),
                'a' => value.push('\x07'),
                'b' => value.push('\x08'),
                'f' => value.push('\x0c'),
                'v' => value.push('\x0b'),
                '0'..='7' => {
                    let mut digits = String::new();
                    digits.push(next);
                    let mut k = i + 2;
                    while k < chars.len() && digits.len() < 3 && ('0'..='7').contains(&chars[k]) {
                        digits.push(chars[k]);
                        k += 1;
                    }
                    value.push(char::from_u32(u32::from_str_radix(&digits, 8).ok()?)?);
                    i = k;
                    continue;
                }
                'x' => {
                    let hex: String = chars.get(i + 2..i + 4)?.iter().collect();
                    value.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                    i += 4;
                    continue;
                }
                'u' => {
                    let hex: String = chars.get(i + 2..i + 6)?.iter().collect();
                    value.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                    i += 6;
                    continue;
                }
                'U' => {
                    let hex: String = chars.get(i + 2..i + 10)?.iter().collect();
                    value.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                    i += 10;
                    continue;
                }
                '\n' => {
                    i += 2;
                    continue;
                }
                other => {
                    value.push('\\');
                    value.push(other);
                }
            }
            i += 2;
            continue;
        }
        if ch == '\n' && !triple {
            return None;
        }
        value.push(ch);
        i += 1;
    }
    None
}

fn try_prefixed_string(chars: &[char], start: usize) -> Option<Option<(String, usize)>> {
    for (prefix, raw, valid) in [
        ("rb", true, false),
        ("br", true, false),
        ("fr", true, false),
        ("rf", true, false),
        ("r", true, true),
        ("u", false, true),
        ("b", false, false),
        ("f", false, false),
    ] {
        let bytes: Vec<char> = prefix.chars().collect();
        if chars.get(start..start + bytes.len()) == Some(bytes.as_slice())
            && chars
                .get(start + bytes.len())
                .is_some_and(|c| *c == '\'' || *c == '"')
        {
            if !valid {
                return Some(None);
            }
            return read_quoted(chars, start + bytes.len(), raw).map(Some);
        }
    }
    None
}

fn tokenize(source: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut depth = 0i32;
    while i < chars.len() {
        let ch = chars[i];
        match ch {
            ' ' | '\t' | '\x0c' => i += 1,
            '\n' => {
                if depth == 0 {
                    tokens.push(Token::Newline);
                }
                i += 1;
            }
            '\\' if chars.get(i + 1) == Some(&'\n') => i += 2,
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '(' | '[' | '{' => {
                depth += 1;
                tokens.push(Token::Op(ch));
                i += 1;
            }
            ')' | ']' | '}' => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
                tokens.push(Token::Op(ch));
                i += 1;
            }
            '\'' | '"' => {
                let (value, next) = read_quoted(&chars, i, false)?;
                tokens.push(Token::Str(value));
                i = next;
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                if let Some(result) = try_prefixed_string(&chars, i) {
                    let (value, next) = result?;
                    tokens.push(Token::Str(value));
                    i = next;
                    continue;
                }
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                tokens.push(Token::Name(chars[start..i].iter().collect()));
            }
            c if c.is_ascii_digit() => {
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                tokens.push(Token::Other);
            }
            _ => {
                tokens.push(if ch.is_ascii_punctuation() {
                    Token::Op(ch)
                } else {
                    Token::Other
                });
                i += 1;
            }
        }
    }
    if depth != 0 {
        return None;
    }
    Some(tokens)
}

fn statements(tokens: Vec<Token>) -> Vec<Vec<Token>> {
    let mut result = Vec::new();
    let mut current = Vec::new();
    for token in tokens {
        match token {
            Token::Newline => {
                if !current.is_empty() {
                    result.push(std::mem::take(&mut current));
                }
            }
            Token::Op(';') => {
                if !current.is_empty() {
                    result.push(std::mem::take(&mut current));
                }
            }
            token => current.push(token),
        }
    }
    if !current.is_empty() {
        result.push(current);
    }
    result
}

fn name_of(token: &Token) -> Option<&str> {
    match token {
        Token::Name(name) => Some(name),
        _ => None,
    }
}

fn op_at(tokens: &[Token], index: usize, expected: char) -> bool {
    tokens.get(index) == Some(&Token::Op(expected))
}

fn str_at(tokens: &[Token], index: usize) -> Option<&str> {
    match tokens.get(index) {
        Some(Token::Str(value)) => Some(value),
        _ => None,
    }
}

fn parse_heredoc_body(source: &str) -> Option<(String, String, String)> {
    let tokens = tokenize(source)?;
    let statements = statements(tokens);
    if statements.len() != 5 {
        return None;
    }

    let import = &statements[0];
    if import.len() != 4
        || name_of(&import[0]) != Some("from")
        || name_of(&import[1]) != Some("pathlib")
        || name_of(&import[2]) != Some("import")
        || name_of(&import[3]) != Some("Path")
    {
        return None;
    }

    let assign_path = &statements[1];
    if assign_path.len() < 6 || !op_at(assign_path, 1, '=') {
        return None;
    }
    let Some(Token::Name(p)) = assign_path.first() else {
        return None;
    };
    if name_of(&assign_path[2]) != Some("Path") || !op_at(assign_path, 3, '(') {
        return None;
    }
    let path = str_at(assign_path, 4)?;
    let mut index = 5;
    if op_at(assign_path, index, ',') {
        index += 1;
    }
    if !op_at(assign_path, index, ')') || index + 1 != assign_path.len() {
        return None;
    }

    let read_text = &statements[2];
    if read_text.len() != 7
        || !op_at(read_text, 1, '=')
        || !op_at(read_text, 3, '.')
        || name_of(&read_text[2]) == None
        || name_of(&read_text[4]) != Some("read_text")
        || !op_at(read_text, 5, '(')
        || !op_at(read_text, 6, ')')
    {
        return None;
    }
    let Some(Token::Name(t)) = read_text.first() else {
        return None;
    };
    let Some(Token::Name(reader)) = read_text.get(2) else {
        return None;
    };

    let replace = &statements[3];
    if replace.len() < 10
        || !op_at(replace, 1, '=')
        || !op_at(replace, 3, '.')
        || name_of(&replace[4]) != Some("replace")
        || !op_at(replace, 5, '(')
        || !op_at(replace, 7, ',')
    {
        return None;
    }
    let Some(Token::Name(dst)) = replace.first() else {
        return None;
    };
    let Some(Token::Name(src)) = replace.get(2) else {
        return None;
    };
    let old = str_at(replace, 6)?.to_owned();
    let new = str_at(replace, 8)?.to_owned();
    let mut index = 9;
    if op_at(replace, index, ',') {
        index += 1;
    }
    if !op_at(replace, index, ')') || index + 1 != replace.len() {
        return None;
    }

    let write_text = &statements[4];
    if write_text.len() != 6
        || !op_at(write_text, 1, '.')
        || name_of(&write_text[2]) != Some("write_text")
        || !op_at(write_text, 3, '(')
        || !op_at(write_text, 5, ')')
    {
        return None;
    }
    let Some(Token::Name(writer)) = write_text.first() else {
        return None;
    };
    let Some(Token::Name(text)) = write_text.get(4) else {
        return None;
    };

    let same = p == reader && reader == writer && t == src && src == dst && dst == text;
    if !same || p == t || path.is_empty() || path.contains('\0') {
        return None;
    }
    Some((path.to_owned(), old, new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn edit_call(old: &str, new: &str) -> (Value, Value) {
        let cmd = format!(
            "python3 - <<'PY'\nfrom pathlib import Path\np = Path('draft.txt')\nt = p.read_text()\nt = t.replace({old:?}, {new:?})\np.write_text(t)\nPY"
        );
        (
            json!({
                "type": "function_call",
                "name": "exec_command",
                "namespace": "functions",
                "call_id": "call-edit",
                "status": "completed",
                "arguments": json!({"cmd": cmd, "workdir": "/repo"}).to_string(),
            }),
            json!({"type": "function_call_output", "call_id": "call-edit", "output": "Process exited with code 0"}),
        )
    }

    #[test]
    fn literal_edit_recognizes_the_heredoc_replace_shape() {
        let (call, output_item) = edit_call("A", "B");
        let output = &output_item["output"];
        let edit = literal_edit(&call, output, true).unwrap();
        assert_eq!(edit.0, ("/repo".to_owned(), "draft.txt".to_owned()));
        assert_eq!(edit.1, "A");
        assert_eq!(edit.2, "B");
        assert!(literal_edit(&call, output, false).is_some()); // namespace functions bypasses codex_client.
    }

    #[test]
    fn literal_edit_rejects_non_matching_scripts_and_outputs() {
        let (call, output_item) = edit_call("A", "B");
        let output = &output_item["output"];
        let mut wrong = call.clone();
        wrong["arguments"] = json!(json!({"cmd": "echo hi", "workdir": "/repo"}).to_string());
        assert!(literal_edit(&wrong, output, true).is_none());
        let mut wrong_name = call.clone();
        wrong_name["name"] = json!("exec_command2");
        assert!(literal_edit(&wrong_name, output, true).is_none());
        assert!(literal_edit(&call, &json!("Process exited with code 1"), true).is_none());
        let mut no_namespace = call.clone();
        no_namespace.as_object_mut().unwrap().remove("namespace");
        assert!(literal_edit(&no_namespace, output, false).is_none());
        assert!(literal_edit(&no_namespace, output, true).is_some());
    }

    #[test]
    fn edit_run_counts_revisits_and_noop_streaks() {
        let mut run = EditRun::new();
        let target = ("/repo".to_owned(), "draft.txt".to_owned());
        let mut seen = 0;
        for (old, new) in [
            ("A", "B"),
            ("B", "C"),
            ("C", "A"),
            ("A", "D"),
            ("D", "A"),
            ("A", "E"),
            ("E", "A"),
        ] {
            seen = run.observe(Some(&(target.clone(), old.to_owned(), new.to_owned())));
        }
        assert_eq!(seen, 3);
        let mut noops = EditRun::new();
        let mut final_noops = 0;
        for value in ["A", "B", "C"] {
            final_noops =
                noops.observe(Some(&(target.clone(), value.to_owned(), value.to_owned())));
        }
        assert_eq!(final_noops, 3);
    }

    #[test]
    fn alternating_tool_run_detects_six_pair_cycle_once() {
        let mut run = AlternatingToolRun::new();
        let pair = |index: usize| {
            (
                None,
                "exec_command".to_owned(),
                format!(
                    "{{\"cmd\":\"read {}\"}}",
                    if index % 2 == 0 { "A" } else { "B" }
                ),
                if index % 2 == 0 {
                    "A".to_owned()
                } else {
                    "B".to_owned()
                },
            )
        };
        for index in 0..6 {
            run.observe(pair(index));
        }
        assert!(run.just_detected());
        run.mark_reminded();
        assert!(!run.just_detected());
    }
}
