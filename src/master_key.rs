use serde_json::Value;

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 256
        && key.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'.' | b'_'
                        | b'~'
                        | b'+'
                        | b'/'
                        | b'='
                        | b':'
                        | b'@'
                        | b'!'
                        | b'*'
                        | b'('
                        | b')'
                        | b','
                        | b';'
                        | b'-'
                )
        })
        && serde_yaml::from_str::<Value>(&format!("master_key: {key}"))
            .ok()
            .and_then(|doc| doc["master_key"].as_str().map(str::to_owned))
            .is_some_and(|parsed| parsed == key)
}

fn newline(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else if text.contains('\r') {
        "\r"
    } else {
        "\n"
    }
}

fn line_bounds(text: &str, start: usize) -> (usize, usize, usize) {
    let rest = &text[start..];
    let end = rest
        .find(['\r', '\n'])
        .map_or(text.len(), |offset| start + offset);
    let next = if text[end..].starts_with("\r\n") {
        end + 2
    } else if text[end..].starts_with(['\r', '\n']) {
        end + 1
    } else {
        end
    };
    (start, end, next)
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn mapping_entry<'a>(line: &'a str, key: &str) -> Option<(usize, usize, &'a str)> {
    let indent = indent_of(line);
    let body = line[indent..].trim_end_matches('\r');
    let bytes = body.as_bytes();
    let mut at;
    if matches!(bytes.first(), Some(b'\'' | b'"')) {
        let quote = bytes[0];
        at = 1;
        while at < bytes.len() {
            if bytes[at] == quote {
                if quote == b'\'' && bytes.get(at + 1) == Some(&b'\'') {
                    at += 2;
                    continue;
                }
                if &body[1..at] == key {
                    at += 1;
                    break;
                }
                return None;
            }
            at += 1;
        }
        if at > bytes.len() || bytes.get(at - 1) != Some(&quote) {
            return None;
        }
    } else {
        body.strip_prefix(key)?;
        at = key.len();
    }
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    if bytes.get(at) != Some(&b':') {
        return None;
    }
    let rest = &body[at + 1..];
    Some((indent + at, indent, rest))
}

fn quoted_value(key: &str, quote: char) -> String {
    if quote == '\'' {
        format!("'{key}'", key = key.replace('\'', "''"))
    } else {
        serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""))
    }
}

fn replace_scalar_token(line: &str, colon: usize, key: &str, flow: bool) -> Option<String> {
    let mut at = colon + 1;
    let bytes = line.as_bytes();
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    if at == bytes.len() || matches!(bytes[at], b'#' | b',' | b'}') {
        let rendered = if flow {
            serde_json::to_string(key).ok()?
        } else {
            key.to_owned()
        };
        return Some(format!(
            "{} {}{}",
            &line[..=colon],
            rendered,
            &line[colon + 1..]
        ));
    }
    if bytes.get(at) == Some(&b'&') || bytes.get(at) == Some(&b'!') {
        while bytes
            .get(at)
            .is_some_and(|byte| !byte.is_ascii_whitespace())
        {
            at += 1;
        }
        let anchor_end = at;
        while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        if at == anchor_end {
            return None;
        }
    }
    let start = at;
    let (end, rendered) = match bytes.get(at).copied() {
        Some(b'\'') => {
            at += 1;
            while at < bytes.len() {
                if bytes[at] == b'\'' {
                    if bytes.get(at + 1) == Some(&b'\'') {
                        at += 2;
                        continue;
                    }
                    at += 1;
                    break;
                }
                at += 1;
            }
            let rendered = if flow {
                serde_json::to_string(key).ok()?
            } else {
                quoted_value(key, '\'')
            };
            (at, rendered)
        }
        Some(b'"') => {
            at += 1;
            let mut escaped = false;
            while at < bytes.len() {
                match bytes[at] {
                    b'\\' if !escaped => escaped = true,
                    b'"' if !escaped => {
                        at += 1;
                        break;
                    }
                    _ => escaped = false,
                }
                at += 1;
            }
            let rendered = if flow {
                serde_json::to_string(key).ok()?
            } else {
                quoted_value(key, '"')
            };
            (at, rendered)
        }
        Some(_) => {
            while at < bytes.len()
                && !bytes[at].is_ascii_whitespace()
                && bytes[at] != b','
                && bytes[at] != b'}'
            {
                at += 1;
            }
            let rendered = if flow {
                serde_json::to_string(key).ok()?
            } else {
                key.to_owned()
            };
            (at, rendered)
        }
        None => (
            at,
            if flow {
                serde_json::to_string(key).ok()?
            } else {
                key.to_owned()
            },
        ),
    };
    Some(format!("{}{}{}", &line[..start], rendered, &line[end..]))
}

fn matching_flow_end(bytes: &[u8], open: usize, closing: u8) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate().skip(open) {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' && active == b'"' {
                escaped = true;
            } else if *byte == active {
                quote = None;
            }
            continue;
        }
        if matches!(byte, b'\'' | b'"') {
            quote = Some(*byte);
        } else if *byte == b'{' && closing == b'}' {
            depth += 1;
        } else if *byte == b'}' && closing == b'}' {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

fn flow_entry_ranges(line: &str, open: usize, close: usize) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut ranges = Vec::new();
    let mut start = open + 1;
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for index in open + 1..close {
        let byte = bytes[index];
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' && active == b'"' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            continue;
        }
        match byte {
            b'\'' | b'"' => quote = Some(byte),
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                ranges.push((start, index));
                start = index + 1;
            }
            _ => {}
        }
    }
    ranges.push((start, close));
    ranges
}

fn flow_key_colon(line: &str, open: usize, close: usize, key: &str) -> Option<usize> {
    for (start, end) in flow_entry_ranges(line, open, close) {
        let raw = &line[start..end];
        let leading = raw.len() - raw.trim_start().len();
        let entry_start = start + leading;
        if let Some((entry_colon, _, _)) = mapping_entry(&line[entry_start..end], key) {
            return Some(entry_start + entry_colon);
        }
    }
    None
}

fn rewrite_flow_mapping(line: &str, colon: usize, key: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let open = (colon + 1..bytes.len()).find(|index| bytes[*index] == b'{')?;
    let close = matching_flow_end(bytes, open, b'}')?;
    if close <= open {
        return None;
    }
    if let Some(key_colon) = flow_key_colon(line, open, close, "master_key") {
        if let Some(updated) = replace_scalar_token(line, key_colon, key, true) {
            return Some(updated);
        }
    }
    let inner = &line[open + 1..close];
    let entry = format!("master_key: {}", serde_json::to_string(key).ok()?);
    let inserted = if inner.trim().is_empty() {
        entry
    } else {
        format!("{entry}, {inner}")
    };
    Some(format!(
        "{}{{{inserted}}}{}",
        &line[..open],
        &line[close + 1..]
    ))
}

fn rewrite_general_settings_block(
    text: &str,
    header_start: usize,
    next: usize,
    key: &str,
) -> Option<String> {
    let newline = newline(text);
    let (_, header_end, _) = line_bounds(text, header_start);
    let mut child_indent = None;
    let mut key_line = None;
    let mut at = next;
    while at < text.len() {
        let (start, end, following) = line_bounds(text, at);
        let line = &text[start..end];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            at = following;
            continue;
        }
        let indent = indent_of(line);
        if indent == 0 {
            break;
        }
        child_indent = Some(child_indent.map_or(indent, |current: usize| current.min(indent)));
        if indent == child_indent.unwrap() && mapping_entry(line, "master_key").is_some() {
            key_line = Some((start, line));
            break;
        }
        at = following;
    }
    if let Some((start, line)) = key_line {
        let (entry_colon, _, _) = mapping_entry(line, "master_key")?;
        if let Some(updated) = replace_block_scalar(text, start, entry_colon, key) {
            return Some(updated);
        }
        let updated = replace_scalar_token(line, entry_colon, key, false)?;
        return Some(format!(
            "{}{}{}",
            &text[..start],
            updated,
            &text[start + line.len()..]
        ));
    }
    let indent = child_indent.unwrap_or(indent_of(&text[header_start..header_end]) + 2);
    let insertion = format!("{}master_key: {}{}", " ".repeat(indent), key, newline);
    let mut output = String::with_capacity(text.len() + insertion.len() + 2);
    output.push_str(&text[..header_end]);
    if header_end == text.len() {
        output.push_str(newline);
    }
    output.push_str(&text[header_end..next]);
    output.push_str(&insertion);
    output.push_str(&text[next..]);
    Some(output)
}

fn rewrite_flow_root(text: &str, initial: usize, key: &str) -> Option<Option<String>> {
    let offset = text[initial..].find(|character: char| !character.is_whitespace())? + initial;
    if text.as_bytes().get(offset) != Some(&b'{') {
        return Some(None);
    }
    let line_end = text[offset..]
        .find(['\r', '\n'])
        .map_or(text.len(), |relative| offset + relative);
    let line = &text[offset..line_end];
    let close = matching_flow_end(line.as_bytes(), 0, b'}')?;
    if let Some(settings_colon) = flow_key_colon(line, 0, close, "general_settings") {
        let open = (settings_colon + 1..close).find(|index| line.as_bytes()[*index] == b'{')?;
        let settings_close = matching_flow_end(line.as_bytes(), open, b'}')?;
        let inner = &line[open + 1..settings_close];
        let entry = format!("master_key: {}", serde_json::to_string(key).ok()?);
        let inserted = if inner.trim().is_empty() {
            entry
        } else {
            format!("{entry}, {inner}")
        };
        let updated_line = format!(
            "{}{{{inserted}}}{}",
            &line[..open],
            &line[settings_close + 1..]
        );
        return Some(Some(format!(
            "{}{}{}",
            &text[..offset],
            updated_line,
            &text[line_end..]
        )));
    }
    let entry = format!(
        "general_settings: {{master_key: {}}}",
        serde_json::to_string(key).ok()?
    );
    let updated_line = format!("{{{entry}, {}", &line[1..]);
    let updated = format!("{}{}{}", &text[..offset], updated_line, &text[line_end..]);
    Some(if serde_yaml::from_str::<Value>(&updated).is_ok() {
        Some(updated)
    } else {
        None
    })
}

fn anchor_name(rest: &str) -> Option<&str> {
    rest.strip_prefix('*')?
        .split(|character: char| character.is_whitespace() || character == '#')
        .next()
        .filter(|anchor| !anchor.is_empty())
}

fn replace_block_scalar(text: &str, line_start: usize, colon: usize, key: &str) -> Option<String> {
    let (_, line_end, next) = line_bounds(text, line_start);
    let line = &text[line_start..line_end];
    let bytes = line.as_bytes();
    let mut at = colon + 1;
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    let qualifier_start = at;
    while bytes
        .get(at)
        .is_some_and(|byte| *byte == b'&' || *byte == b'!')
    {
        while at < bytes.len() && !bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
    }
    let indicator = *bytes.get(at)?;
    if !matches!(indicator, b'|' | b'>') {
        return None;
    }
    let mut indicator_end = at + 1;
    while bytes
        .get(indicator_end)
        .is_some_and(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-'))
    {
        indicator_end += 1;
    }
    let comment = line[indicator_end..]
        .find('#')
        .map(|offset| line[indicator_end + offset..].trim_start().to_owned());
    let qualifiers = line[qualifier_start..at].trim();
    let key_indent = indent_of(line);
    let mut at_line = next;
    let mut remove_until = next;
    while at_line < text.len() {
        let (start, end, following) = line_bounds(text, at_line);
        let candidate = &text[start..end];
        if candidate.trim().is_empty() {
            at_line = following;
            continue;
        }
        if indent_of(candidate) <= key_indent {
            break;
        }
        remove_until = following;
        at_line = following;
    }
    let newline = &text[line_end..next];
    let mut updated = String::from(&text[..line_start]);
    updated.push_str(&line[..=colon]);
    if !qualifiers.is_empty() {
        updated.push(' ');
        updated.push_str(qualifiers);
    }
    updated.push(' ');
    updated.push_str(key);
    if let Some(comment) = comment {
        updated.push(' ');
        updated.push_str(&comment);
    }
    updated.push_str(newline);
    updated.push_str(&text[remove_until..]);
    Some(updated)
}

pub fn rewrite_document(text: &str, key: &str) -> Result<String, &'static str> {
    if !valid_key(key) {
        return Err("The API key contains unsupported characters");
    }
    let original_text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let original: Value =
        serde_yaml::from_str(original_text).map_err(|_| "The configuration is invalid")?;
    if !text.trim_start_matches('\u{feff}').trim().is_empty() && !original.is_object() {
        return Err("The configuration is invalid");
    }
    let start = usize::from(text.starts_with('\u{feff}')) * '\u{feff}'.len_utf8();
    if let Some(Some(updated)) = rewrite_flow_root(text, start, key) {
        let updated_text = updated.strip_prefix('\u{feff}').unwrap_or(&updated);
        let parsed: Value =
            serde_yaml::from_str(updated_text).map_err(|_| "The configuration is invalid")?;
        let mut expected = original;
        let root = expected
            .as_object_mut()
            .ok_or("The configuration is invalid")?;
        let mut settings = serde_json::Map::new();
        if let Some(existing) = root.get("general_settings")
            && let Value::Object(existing) = existing
        {
            settings = existing.clone();
        }
        settings.insert("master_key".into(), Value::String(key.to_owned()));
        root.insert("general_settings".into(), Value::Object(settings));
        if parsed != expected || parsed["general_settings"]["master_key"] != key {
            return Err("The configuration is invalid");
        }
        return Ok(updated);
    }
    let mut at = start;
    let mut general = None;
    while at < text.len() {
        let (line_start, line_end, next) = line_bounds(text, at);
        let line = &text[line_start..line_end];
        if let Some((colon, indent, rest)) = mapping_entry(line, "general_settings") {
            if indent == 0 {
                general = Some((line_start, line_end, next, colon, rest.to_owned()));
                break;
            }
        }
        at = next;
    }
    let general_settings_alias = general.as_ref().and_then(|(_, _, _, _, rest)| {
        anchor_name(rest.trim_start()).map(|anchor| anchor.to_owned())
    });
    let updated = if let Some((line_start, line_end, next, colon, rest)) = general {
        let trimmed = rest.trim_start();
        let value = trimmed.split('#').next().unwrap_or_default().trim();
        let anchored_flow = value.strip_prefix('&').is_some_and(|rest| {
            rest.find(char::is_whitespace)
                .is_some_and(|at| rest[at..].trim_start().starts_with('{'))
        });
        if anchored_flow {
            let line = &text[line_start..line_end];
            rewrite_flow_mapping(line, colon, key)
                .map(|value| format!("{}{}{}", &text[..line_start], value, &text[line_end..]))
        } else if trimmed.starts_with('{') {
            let line = &text[line_start..line_end];
            rewrite_flow_mapping(line, colon, key)
                .map(|value| format!("{}{}{}", &text[..line_start], value, &text[line_end..]))
        } else if trimmed.is_empty()
            || trimmed.starts_with('#')
            || (value.starts_with('&') && !value.contains(char::is_whitespace))
        {
            rewrite_general_settings_block(text, line_start, next, key)
        } else if let Some(anchor) = anchor_name(value) {
            let quoted = serde_json::to_string(key).map_err(|_| "The configuration is invalid")?;
            let replacement = format!("{{<<: *{anchor}, master_key: {quoted}}}");
            Some(format!(
                "{}: {}{}",
                &text[..line_start + colon],
                replacement,
                &text[line_end..]
            ))
        } else if matches!(value, "null" | "Null" | "NULL" | "~")
            || (value.starts_with('&') && value.contains(' '))
        {
            let quoted = serde_json::to_string(key).map_err(|_| "The configuration is invalid")?;
            let replacement = format!("{{master_key: {quoted}}}");
            Some(format!(
                "{}: {}{}",
                &text[..line_start + colon],
                replacement,
                &text[line_end..]
            ))
        } else {
            None
        }
    } else {
        let newline = newline(text);
        let mut output = text.to_owned();
        if !output.is_empty() && !output.ends_with(['\r', '\n']) {
            output.push_str(newline);
        }
        output.push_str(&format!(
            "general_settings:{newline}  master_key: {key}{newline}"
        ));
        Some(output)
    }
    .ok_or("The configuration is invalid")?;
    let updated_text = updated.strip_prefix('\u{feff}').unwrap_or(&updated);
    let mut parsed: Value =
        serde_yaml::from_str(updated_text).map_err(|_| "The configuration is invalid")?;
    let mut expected = original;
    let root = expected
        .as_object_mut()
        .ok_or("The configuration is invalid")?;
    if let Some(anchor) = general_settings_alias
        && let Some(defaults) = root.get(anchor.as_str()).and_then(Value::as_object)
    {
        let merged = defaults.clone();
        root.insert("general_settings".into(), Value::Object(merged));
    }
    if let Some(parsed_settings) = parsed
        .get_mut("general_settings")
        .and_then(Value::as_object_mut)
    {
        if let Some(Value::Object(merged)) = parsed_settings.remove("<<") {
            for (field, value) in merged {
                parsed_settings.entry(field).or_insert(value);
            }
        }
    }
    let settings = root
        .entry("general_settings")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !settings.is_object() {
        *settings = Value::Object(serde_json::Map::new());
    }
    settings["master_key"] = Value::String(key.to_owned());
    if parsed != expected || parsed["general_settings"]["master_key"] != key {
        return Err("The configuration is invalid");
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_only_the_key_and_preserves_comments_anchors_and_formatting() {
        let source = "# header\nproviders:\n  primary: &primary\n    api_base: https://example.test/v1\ngeneral_settings:\n  master_key: sk-old\n  ui: true\nrouter_settings: {}\n";
        let updated = rewrite_document(source, "sk-new").unwrap();
        assert_eq!(
            updated,
            source.replace("master_key: sk-old", "master_key: sk-new")
        );
    }

    #[test]
    fn adds_the_section_or_a_key_at_the_existing_indentation() {
        assert_eq!(
            rewrite_document("providers: {}\n", "sk-new").unwrap(),
            "providers: {}\ngeneral_settings:\n  master_key: sk-new\n"
        );
        assert_eq!(
            rewrite_document("general_settings:\n    ui: true\n", "sk-new").unwrap(),
            "general_settings:\n    master_key: sk-new\n    ui: true\n"
        );
    }

    #[test]
    fn handles_flow_mappings_and_refuses_document_reshaping_values() {
        assert_eq!(
            rewrite_document("providers: {}\ngeneral_settings: {ui: true}\n", "sk-new").unwrap(),
            "providers: {}\ngeneral_settings: {master_key: \"sk-new\", ui: true}\n"
        );
        for candidate in ["", "two words", "sk-a\nother: 1", "sk-1#2"] {
            assert!(rewrite_document("general_settings:\n  master_key: old\n", candidate).is_err());
        }
    }

    #[test]
    fn handles_quoted_keys_empty_values_comments_and_block_scalars() {
        assert_eq!(
            rewrite_document(
                "general_settings:\n  \"master_key\": \"sk-old\"\n  ui: true\n",
                "sk-new"
            )
            .unwrap(),
            "general_settings:\n  \"master_key\": \"sk-new\"\n  ui: true\n"
        );
        assert_eq!(
            rewrite_document(
                "general_settings: {\"master_key\": \"sk-old\", ui: true}\n",
                "sk-new"
            )
            .unwrap(),
            "general_settings: {\"master_key\": \"sk-new\", ui: true}\n"
        );
        assert_eq!(
            rewrite_document(
                "general_settings:\n  master_key:   # keep\n  ui: true\n",
                "sk-new"
            )
            .unwrap(),
            "general_settings:\n  master_key: sk-new   # keep\n  ui: true\n"
        );
        assert_eq!(
            rewrite_document(
                "general_settings:\n  master_key: | # keep me\n    sk-old\n  ui: true\n",
                "sk-new"
            )
            .unwrap(),
            "general_settings:\n  master_key: sk-new # keep me\n  ui: true\n"
        );
        assert_eq!(
            rewrite_document(
                "general_settings:\n  master_key: &key >-\n    sk-old\n  ui: true\n",
                "sk-new"
            )
            .unwrap(),
            "general_settings:\n  master_key: &key sk-new\n  ui: true\n"
        );
        assert_eq!(
            rewrite_document(
                "general_settings:\n  master_key: |\n    sk-old\n\n  ui: true\n",
                "sk-new"
            )
            .unwrap(),
            "general_settings:\n  master_key: sk-new\n\n  ui: true\n"
        );
        assert_eq!(
            rewrite_document("general_settings: {master_key: , ui: true}\n", "sk-new").unwrap(),
            "general_settings: {master_key: \"sk-new\" , ui: true}\n"
        );
        assert_eq!(
            rewrite_document("\u{feff}providers: {}\r\n", "sk-new").unwrap(),
            "\u{feff}providers: {}\r\ngeneral_settings:\r\n  master_key: sk-new\r\n"
        );
    }

    #[test]
    fn handles_aliases_and_root_flow_mappings_and_refuses_multiple_documents() {
        assert_eq!(
            rewrite_document(
                "defaults: &defaults\n  ui: true\ngeneral_settings: *defaults\n",
                "sk-new"
            )
            .unwrap(),
            "defaults: &defaults\n  ui: true\ngeneral_settings: {<<: *defaults, master_key: \"sk-new\"}\n"
        );
        assert_eq!(
            rewrite_document("general_settings: &gs {ui: true}\n", "sk-new").unwrap(),
            "general_settings: &gs {master_key: \"sk-new\", ui: true}\n"
        );
        assert_eq!(
            rewrite_document("general_settings: &gs\n  ui: true\n", "sk-new").unwrap(),
            "general_settings: &gs\n  master_key: sk-new\n  ui: true\n"
        );
        assert_eq!(
            rewrite_document("{providers: {}, general_settings: {ui: true}}\n", "sk-new").unwrap(),
            "{providers: {}, general_settings: {master_key: \"sk-new\", ui: true}}\n"
        );
        assert_eq!(
            rewrite_document("{providers: {}}\n", "sk-new").unwrap(),
            "{general_settings: {master_key: \"sk-new\"}, providers: {}}\n"
        );
        assert!(
            rewrite_document(
                "providers: {}\n---\ngeneral_settings:\n  master_key: old\n",
                "sk-new"
            )
            .is_err()
        );
    }
}
