//! Format-preserving edits for the structured Codex TOML editor.
//!
//! The structured editor changes individual values while leaving unrelated
//! comments, spacing, unknown tables, and raw-only fields untouched.  Parsing
//! and re-serializing the whole document would discard that source text.

use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EditError {
    InvalidValue,
    InlineParent(String),
}

#[derive(Clone, Copy)]
struct Statement {
    start: usize,
    end: usize,
}

fn statement_spans(text: &str) -> Vec<Statement> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut statement_start = None;
    let mut square_depth = 0usize;
    let mut curly_depth = 0usize;
    let mut string_kind = "";
    let mut escaped = false;
    let mut comment = false;
    let mut index = 0usize;

    while index < bytes.len() {
        let character = bytes[index];
        if comment {
            if matches!(character, b'\r' | b'\n') {
                comment = false;
            } else {
                index += 1;
                continue;
            }
        }

        if !string_kind.is_empty() {
            match string_kind {
                "\"" => {
                    if escaped {
                        escaped = false;
                    } else if character == b'\\' {
                        escaped = true;
                    } else if character == b'"' {
                        string_kind = "";
                    }
                }
                "'" => {
                    if character == b'\'' {
                        string_kind = "";
                    }
                }
                "\"\"\"" => {
                    if escaped {
                        escaped = false;
                    } else if character == b'\\' {
                        escaped = true;
                    } else if bytes[index..].starts_with(b"\"\"\"") {
                        string_kind = "";
                        index += 2;
                    }
                }
                "'''" => {
                    if bytes[index..].starts_with(b"'''") {
                        string_kind = "";
                        index += 2;
                    }
                }
                _ => {}
            }
            index += 1;
            continue;
        }

        if character == b'#' {
            comment = true;
            index += 1;
            continue;
        }
        if matches!(character, b' ' | b'\t' | b'\r' | b'\n') && statement_start.is_none() {
            index += 1;
            continue;
        }
        if statement_start.is_none() {
            statement_start = Some(index);
        }

        if bytes[index..].starts_with(b"\"\"\"") {
            string_kind = "\"\"\"";
            index += 3;
            continue;
        }
        if bytes[index..].starts_with(b"'''") {
            string_kind = "'''";
            index += 3;
            continue;
        }
        match character {
            b'"' => string_kind = "\"",
            b'\'' => string_kind = "'",
            b'[' => square_depth += 1,
            b']' => square_depth = square_depth.saturating_sub(1),
            b'{' => curly_depth += 1,
            b'}' => curly_depth = curly_depth.saturating_sub(1),
            b'\r' | b'\n' if square_depth == 0 && curly_depth == 0 => {
                let mut end = index + 1;
                if character == b'\r' && end < bytes.len() && bytes[end] == b'\n' {
                    end += 1;
                    index += 1;
                }
                spans.push(Statement {
                    start: statement_start.expect("statement began"),
                    end,
                });
                statement_start = None;
            }
            _ => {}
        }
        index += 1;
    }
    if let Some(start) = statement_start {
        spans.push(Statement {
            start,
            end: bytes.len(),
        });
    }
    spans
}

fn simple_assignment_key(statement: &str) -> Option<String> {
    let source = statement.trim_start_matches([' ', '\t', '\r', '\n']);
    let bytes = source.as_bytes();
    let mut index = 0usize;
    if matches!(bytes.first(), Some(b'"')) {
        index += 1;
        let mut escaped = false;
        while index < bytes.len() {
            let character = bytes[index];
            if escaped {
                escaped = false;
            } else if character == b'\\' {
                escaped = true;
            } else if character == b'"' {
                index += 1;
                break;
            }
            index += 1;
        }
    } else if matches!(bytes.first(), Some(b'\'')) {
        index += 1;
        while index < bytes.len() && bytes[index] != b'\'' {
            index += 1;
        }
        if index < bytes.len() {
            index += 1;
        }
    } else {
        while index < bytes.len()
            && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'_' | b'-'))
        {
            index += 1;
        }
    }
    if index == 0 || index > source.len() {
        return None;
    }
    let encoded = &source[..index];
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
        index += 1;
    }
    if bytes.get(index) != Some(&b'=') {
        return None;
    }
    let parsed = toml::from_str::<toml::Table>(&format!("{encoded} = 0")).ok()?;
    if parsed.len() != 1 {
        return None;
    }
    let (key, value) = parsed.iter().next()?;
    matches!(value, toml::Value::Integer(0)).then(|| key.clone())
}

fn header_path(statement: &str) -> Option<Vec<String>> {
    let source = statement.trim_start_matches([' ', '\t', '\r', '\n']);
    if !source.starts_with('[') || source.starts_with("[[") {
        return None;
    }
    let bytes = source.as_bytes();
    let mut in_string = None;
    let mut escaped = false;
    let mut end = None;
    for (index, character) in bytes.iter().copied().enumerate().skip(1) {
        if let Some(quote) = in_string {
            if quote == b'"' {
                if escaped {
                    escaped = false;
                } else if character == b'\\' {
                    escaped = true;
                } else if character == b'"' {
                    in_string = None;
                }
            } else if character == b'\'' {
                in_string = None;
            }
            continue;
        }
        if matches!(character, b'"' | b'\'') {
            in_string = Some(character);
        } else if character == b']' {
            end = Some(index);
            break;
        }
    }
    let end = end?;
    let parsed = toml::from_str::<toml::Table>(&format!(
        "{}\n__codex_editor_probe__ = 0\n",
        &source[..=end]
    ))
    .ok()?;

    fn find_probe<'a>(value: &'a toml::Value, path: &mut Vec<String>) -> Option<Vec<String>> {
        let table = value.as_table()?;
        if table
            .get("__codex_editor_probe__")
            .is_some_and(|value| matches!(value, toml::Value::Integer(0)))
        {
            return Some(path.clone());
        }
        for (key, child) in table {
            path.push(key.clone());
            let found = find_probe(child, path);
            if found.is_some() {
                return found;
            }
            path.pop();
        }
        None
    }

    find_probe(&toml::Value::Table(parsed), &mut Vec::new())
}

fn is_any_table_header(statement: &str) -> bool {
    statement
        .trim_start_matches([' ', '\t', '\r', '\n'])
        .starts_with('[')
}

#[derive(Clone)]
struct TableSection {
    path: Vec<String>,
    body_start: usize,
    body_end: usize,
}

fn table_sections(text: &str) -> Vec<TableSection> {
    let spans = statement_spans(text);
    let headers: Vec<(Option<Vec<String>>, usize, usize)> = spans
        .iter()
        .filter(|span| is_any_table_header(&text[span.start..span.end]))
        .map(|span| {
            let statement = &text[span.start..span.end];
            (header_path(statement), span.start, span.end)
        })
        .collect();
    let mut sections = Vec::new();
    for (index, (path, _start, end)) in headers.iter().enumerate() {
        let Some(path) = path else {
            continue;
        };
        let body_end = headers
            .get(index + 1)
            .map_or(text.len(), |(_, start, _)| *start);
        sections.push(TableSection {
            path: path.clone(),
            body_start: *end,
            body_end,
        });
    }
    sections
}

fn path_matches(candidate: &[String], path: &[&str]) -> bool {
    candidate.len() == path.len()
        && candidate
            .iter()
            .map(String::as_str)
            .eq(path.iter().copied())
}

fn path_has_prefix(candidate: &[String], path: &[&str]) -> bool {
    candidate.len() >= path.len()
        && candidate
            .iter()
            .take(path.len())
            .map(String::as_str)
            .eq(path.iter().copied())
}

fn find_table_section(text: &str, path: &[&str]) -> Option<TableSection> {
    table_sections(text)
        .into_iter()
        .find(|section| path_matches(&section.path, path))
}

fn replace_ranges(mut text: String, mut replacements: Vec<(usize, usize, String)>) -> String {
    replacements.sort_by(|left, right| right.0.cmp(&left.0).then(right.1.cmp(&left.1)));
    for (start, end, replacement) in replacements {
        text.replace_range(start..end, &replacement);
    }
    text
}

fn newline_for(statement: &str) -> &'static str {
    if statement.ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn first_table_start(text: &str) -> usize {
    statement_spans(text)
        .into_iter()
        .find(|span| is_any_table_header(&text[span.start..span.end]))
        .map_or(text.len(), |span| span.start)
}

fn toml_key(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        value.to_owned()
    } else {
        serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
    }
}

fn python_float(value: f64) -> Result<String, EditError> {
    if !value.is_finite() {
        return Err(EditError::InvalidValue);
    }
    let negative = value.is_sign_negative();
    let rendered = ryu::Buffer::new().format_finite(value).to_owned();
    let unsigned = rendered.trim_start_matches('-');
    let (mantissa, explicit_exponent) =
        unsigned
            .split_once(['e', 'E'])
            .map_or((unsigned, 0i32), |(mantissa, exponent)| {
                (
                    mantissa,
                    exponent.parse::<i32>().expect("formatted float exponent"),
                )
            });
    let decimal_at = mantissa.find('.').unwrap_or(mantissa.len()) as i32;
    let digits = mantissa.replace('.', "");
    let Some(first_nonzero) = digits.find(|character| character != '0') else {
        return Ok(if negative { "-0.0" } else { "0.0" }.to_owned());
    };
    let exponent = decimal_at - first_nonzero as i32 - 1 + explicit_exponent;
    let significant = digits[first_nonzero..].trim_end_matches('0');
    let mut output = String::new();
    if negative {
        output.push('-');
    }
    if !(-4..16).contains(&exponent) {
        output.push(significant.as_bytes()[0] as char);
        if significant.len() > 1 {
            output.push('.');
            output.push_str(&significant[1..]);
        }
        output.push('e');
        output.push(if exponent < 0 { '-' } else { '+' });
        output.push_str(&format!("{:02}", exponent.unsigned_abs()));
    } else if exponent < 0 {
        output.push_str("0.");
        output.extend(std::iter::repeat_n('0', (-exponent - 1) as usize));
        output.push_str(significant);
    } else {
        let decimal_at = exponent as usize + 1;
        if significant.len() <= decimal_at {
            output.push_str(significant);
            output.extend(std::iter::repeat_n('0', decimal_at - significant.len()));
            output.push_str(".0");
        } else {
            output.push_str(&significant[..decimal_at]);
            output.push('.');
            output.push_str(&significant[decimal_at..]);
        }
    }
    Ok(output)
}

pub(crate) fn toml_value(value: &toml::Value) -> Result<String, EditError> {
    match value {
        toml::Value::String(value) => {
            serde_json::to_string(value).map_err(|_| EditError::InvalidValue)
        }
        toml::Value::Integer(value) => Ok(value.to_string()),
        toml::Value::Float(value) => python_float(*value),
        toml::Value::Boolean(value) => Ok(if *value { "true" } else { "false" }.to_owned()),
        toml::Value::Array(values) => {
            let values = values
                .iter()
                .map(toml_value)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!("[{}]", values.join(", ")))
        }
        toml::Value::Table(values) => {
            let values = values
                .iter()
                .map(|(key, value)| Ok(format!("{} = {}", toml_key(key), toml_value(value)?)))
                .collect::<Result<Vec<String>, EditError>>()?;
            Ok(format!("{{ {} }}", values.join(", ")))
        }
        toml::Value::Datetime(_) => Err(EditError::InvalidValue),
    }
}

pub(crate) fn set_top_level_value(
    text: &str,
    key: &str,
    value: &toml::Value,
) -> Result<String, EditError> {
    let rendered = toml_value(value)?;
    let limit = first_table_start(text);
    for span in statement_spans(text)
        .into_iter()
        .take_while(|span| span.start < limit)
    {
        let statement = &text[span.start..span.end];
        if simple_assignment_key(statement).as_deref() == Some(key) {
            return Ok(replace_ranges(
                text.to_owned(),
                vec![(
                    span.start,
                    span.end,
                    format!("{} = {}{}", toml_key(key), rendered, newline_for(statement)),
                )],
            ));
        }
    }

    let mut insertion = format!("{} = {}\n", toml_key(key), rendered);
    if limit < text.len() {
        if limit > 0 && !text[..limit].ends_with(['\n', '\r']) {
            insertion.insert(0, '\n');
        }
        insertion.push('\n');
    } else if !text.is_empty() && !text.ends_with(['\n', '\r']) {
        insertion.insert(0, '\n');
    }
    Ok(format!("{}{}{}", &text[..limit], insertion, &text[limit..]))
}

pub(crate) fn remove_top_level_value(text: &str, key: &str) -> String {
    let limit = first_table_start(text);
    let replacements = statement_spans(text)
        .into_iter()
        .take_while(|span| span.start < limit)
        .filter(|span| simple_assignment_key(&text[span.start..span.end]).as_deref() == Some(key))
        .map(|span| (span.start, span.end, String::new()))
        .collect();
    replace_ranges(text.to_owned(), replacements)
}

pub(crate) fn set_top_level_values(
    text: &str,
    values: &[(&str, toml::Value)],
) -> Result<String, EditError> {
    toml::from_str::<toml::Table>(text).map_err(|_| EditError::InvalidValue)?;
    let mut result = text.to_owned();
    for (key, value) in values {
        result = set_top_level_value(&result, key, value)?;
    }
    let parsed = toml::from_str::<toml::Table>(&result).map_err(|_| EditError::InvalidValue)?;
    for (key, expected) in values {
        if parsed.get(*key) != Some(expected) {
            return Err(EditError::InvalidValue);
        }
    }
    if !result.is_empty() && !result.ends_with('\n') {
        result.push('\n');
    }
    Ok(result)
}

fn table_header(path: &[&str]) -> String {
    format!(
        "[{}]",
        path.iter()
            .map(|part| toml_key(part))
            .collect::<Vec<_>>()
            .join(".")
    )
}

fn top_level_assignment_exists(text: &str, key: &str) -> bool {
    let limit = first_table_start(text);
    statement_spans(text)
        .into_iter()
        .take_while(|span| span.start < limit)
        .any(|span| simple_assignment_key(&text[span.start..span.end]).as_deref() == Some(key))
}

pub(crate) fn set_table_value(
    text: &str,
    path: &[&str],
    key: &str,
    value: &toml::Value,
) -> Result<String, EditError> {
    let rendered = toml_value(value)?;
    let Some(section) = find_table_section(text, path) else {
        if let Some(parent) = path.first()
            && top_level_assignment_exists(text, parent)
        {
            return Err(EditError::InlineParent(path.join(".")));
        }
        let mut prefix = String::new();
        if !text.is_empty() && !text.ends_with(['\n', '\r']) {
            prefix.push('\n');
        }
        if !text.trim().is_empty() {
            prefix.push('\n');
        }
        return Ok(format!(
            "{text}{prefix}{}\n{} = {rendered}\n",
            table_header(path),
            toml_key(key)
        ));
    };

    for span in statement_spans(text) {
        if span.start < section.body_start || span.start >= section.body_end {
            continue;
        }
        let statement = &text[span.start..span.end];
        if simple_assignment_key(statement).as_deref() == Some(key) {
            return Ok(replace_ranges(
                text.to_owned(),
                vec![(
                    span.start,
                    span.end,
                    format!("{} = {}{}", toml_key(key), rendered, newline_for(statement)),
                )],
            ));
        }
    }

    let prefix = if section.body_end == 0 || text[..section.body_end].ends_with(['\n', '\r']) {
        ""
    } else {
        "\n"
    };
    Ok(format!(
        "{}{prefix}{} = {rendered}\n{}",
        &text[..section.body_end],
        toml_key(key),
        &text[section.body_end..]
    ))
}

pub(crate) fn remove_table_value(text: &str, path: &[&str], key: &str) -> String {
    let Some(section) = find_table_section(text, path) else {
        return text.to_owned();
    };
    let replacements = statement_spans(text)
        .into_iter()
        .filter(|span| span.start >= section.body_start && span.start < section.body_end)
        .filter(|span| simple_assignment_key(&text[span.start..span.end]).as_deref() == Some(key))
        .map(|span| (span.start, span.end, String::new()))
        .collect();
    replace_ranges(text.to_owned(), replacements)
}

pub(crate) fn remove_table(text: &str, path: &[&str]) -> String {
    let headers: Vec<(Option<Vec<String>>, usize)> = statement_spans(text)
        .into_iter()
        .filter(|span| is_any_table_header(&text[span.start..span.end]))
        .map(|span| (header_path(&text[span.start..span.end]), span.start))
        .collect();
    let Some(start_index) = headers.iter().position(|(header, _)| {
        header
            .as_deref()
            .is_some_and(|header| path_matches(header, path))
    }) else {
        return text.to_owned();
    };
    let start = headers[start_index].1;
    let mut end = text.len();
    for (header, header_start) in headers.into_iter().skip(start_index + 1) {
        if header
            .as_ref()
            .is_none_or(|header| !path_has_prefix(header, path))
        {
            end = header_start;
            break;
        }
    }
    format!("{}{}", &text[..start], &text[end..])
}

pub(crate) fn has_table_section(text: &str, path: &[&str]) -> bool {
    find_table_section(text, path).is_some()
}

pub(crate) fn top_level_table_keys(text: &str, table: &str) -> Result<BTreeSet<String>, EditError> {
    let parsed = toml::from_str::<toml::Table>(text).map_err(|_| EditError::InvalidValue)?;
    Ok(parsed
        .get(table)
        .and_then(toml::Value::as_table)
        .map(|rows| rows.keys().cloned().collect())
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(value: &str) -> toml::Value {
        toml::Value::String(value.to_owned())
    }

    #[test]
    fn top_level_edits_preserve_comments_spacing_and_other_tables() {
        let raw = "# top comment\r\nmodel = \"old\"  \r\n\r\n# next section\r\n[agents]\r\nmax_depth = 1\r\n";
        let updated = set_top_level_value(
            &remove_top_level_value(raw, "model"),
            "file_opener",
            &string("cursor"),
        )
        .unwrap();
        assert!(updated.starts_with("# top comment\r\n\r\n# next section\r\n"));
        assert!(updated.contains("file_opener = \"cursor\"\n\n[agents]"));
        assert!(updated.contains("[agents]\r\nmax_depth = 1\r\n"));
    }

    #[test]
    fn table_edits_add_update_and_remove_without_reserializing() {
        let raw = "# keep\n[agents]\n  max_threads = 2  # old\n# between\nunknown = \"keep\"\n\n[history]\npersistence = \"none\"\n";
        let updated =
            set_table_value(raw, &["agents"], "max_threads", &toml::Value::Integer(4)).unwrap();
        assert!(updated.contains("  max_threads = 4\n# between\nunknown = \"keep\""));
        assert!(updated.contains("[history]\npersistence = \"none\"\n"));
        let added =
            set_table_value(&updated, &["agents"], "max_depth", &toml::Value::Integer(3)).unwrap();
        assert!(added.contains("unknown = \"keep\"\n\nmax_depth = 3\n[history]"));
        let removed = remove_table(&added, &["agents"]);
        assert_eq!(removed, "# keep\n[history]\npersistence = \"none\"\n");
    }

    #[test]
    fn inline_parent_error_and_nested_removal_match_source_editing() {
        let raw = "features = { goals = true, custom = \"keep\" }\n";
        assert_eq!(
            set_table_value(raw, &["features"], "goals", &toml::Value::Boolean(false)),
            Err(EditError::InlineParent("features".into()))
        );
        let tables = "model = \"x\"\n[model_providers.demo]\nbase_url = \"a\"\n[model_providers.demo.auth]\ncommand = \"cmd\"\nunrelated = \"drop-with-table\"\n[other]\nkeep = true\n";
        let removed = remove_table(tables, &["model_providers", "demo"]);
        assert_eq!(removed, "model = \"x\"\n[other]\nkeep = true\n");
    }

    #[test]
    fn quoted_headers_and_compact_inline_values_round_trip() {
        let raw = "[plugins.\"demo@marketplace\"]\nenabled = false\n";
        let updated = set_table_value(
            raw,
            &["plugins", "demo@marketplace"],
            "enabled",
            &toml::Value::Boolean(true),
        )
        .unwrap();
        assert_eq!(updated, "[plugins.\"demo@marketplace\"]\nenabled = true\n");
        let value = toml::Value::Table(
            [("command", string("token"))]
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        );
        assert_eq!(toml_value(&value), Ok("{ command = \"token\" }".to_owned()));
    }

    #[test]
    fn value_rendering_matches_python_float_repr_and_object_order() {
        assert_eq!(python_float(1e-7), Ok("1e-07".to_owned()));
        assert_eq!(python_float(1e20), Ok("1e+20".to_owned()));
        assert_eq!(
            python_float(-117139707926458.12),
            Ok("-117139707926458.12".to_owned())
        );
        let value = serde_json::from_value::<toml::Value>(serde_json::json!({
            "z": "last",
            "a": "first",
            "m": {"b": 2, "a": 1}
        }))
        .unwrap();
        assert_eq!(
            toml_value(&value),
            Ok("{ z = \"last\", a = \"first\", m = { b = 2, a = 1 } }".to_owned())
        );
    }
}
