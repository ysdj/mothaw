//! Audio, video and native Gemini images share the history policy. A replay keeps the
//! original wire block, so an explicit request can restore it without a URL fetch.
use super::*;
#[derive(Clone, Copy)]
pub(super) enum Wire {
    Responses,
    Messages,
    Gemini,
}

fn inline(part: &Value, wire: Wire) -> Option<(&'static str, usize)> {
    let kind = part["type"].as_str().unwrap_or_default();
    let mut mime = "";
    let mut data = None;
    for key in [
        "inlineData",
        "inline_data",
        "source",
        "input_audio",
        "input_video",
        "audio",
        "video",
    ] {
        let source = &part[key];
        if let Some(value) = source["data"].as_str() {
            data = Some(value);
            mime = ["mimeType", "mime_type", "media_type"]
                .iter()
                .find_map(|field| source[*field].as_str())
                .unwrap_or(kind);
            break;
        }
    }
    if data.is_none() {
        for key in ["file_data", "audio_url", "video_url", "url", "data", "file"] {
            let field = &part[key];
            if let Some(value) = field
                .as_str()
                .or_else(|| field["url"].as_str())
                .or_else(|| field["file_data"].as_str())
            {
                if let Some((media, encoded)) = value
                    .strip_prefix("data:")
                    .and_then(|s| s.split_once(";base64,"))
                {
                    mime = media;
                    data = Some(encoded);
                    break;
                }
                if key == "data"
                    && matches!(kind, "audio" | "input_audio" | "video" | "input_video")
                {
                    mime = kind;
                    data = Some(value);
                    break;
                }
            }
        }
    }
    let prefix = match mime.split('/').next()? {
        "image" if matches!(wire, Wire::Gemini) => "IMG",
        "audio" | "input_audio" => "AUD",
        "video" | "input_video" => "VID",
        _ => return None,
    };
    let encoded = data?;
    if encoded.is_empty()
        || encoded.len() % 4 == 1
        || !encoded
            .trim_end_matches('=')
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
    {
        return None;
    }
    Some((prefix, encoded.trim_end_matches('=').len() * 3 / 4))
}

fn parts(item: &Value) -> &[Value] {
    ["content", "output", "parts"]
        .iter()
        .find_map(|key| item[*key].as_array())
        .map(Vec::as_slice)
        .unwrap_or_default()
}
fn request_ids(items: &[Value]) -> HashSet<String> {
    let Some(reply) = items
        .iter()
        .rev()
        .find(|item| matches!(item["role"].as_str(), Some("assistant" | "model")))
    else {
        return HashSet::new();
    };
    let mut text = if reply.get("parts").is_some() {
        String::new()
    } else {
        return requested_attachment_ids(&message_text(reply))
            .into_iter()
            .collect();
    };
    for part in parts(reply) {
        if let Some(value) = part["text"].as_str() {
            text.push('\n');
            text.push_str(value);
        }
    }
    requested_attachment_ids(&text).into_iter().collect()
}

struct Policy<'a> {
    wire: Wire,
    options: RewriteOptions,
    selection: &'a ImageSelection,
    automatic: bool,
    current: usize,
    requested: HashSet<String>,
    seen: [usize; 3],
    changed: bool,
}
impl Policy<'_> {
    fn visit(&mut self, part: &mut Value, turn: usize, tool: bool, answered: bool) {
        let function = ["functionResponse", "function_response"]
            .into_iter()
            .find(|k| part.get(*k).is_some());
        if part["type"] == "tool_result" || function.is_some() {
            let inner = if part["type"] == "tool_result" {
                part.get_mut("content")
            } else {
                function
                    .and_then(|name| part.get_mut(name))
                    .and_then(|r| r.get_mut("parts"))
            };
            if let Some(blocks) = inner.and_then(Value::as_array_mut) {
                for block in blocks {
                    self.visit(block, turn, true, answered);
                }
            }
            return;
        }
        let Some((prefix, size)) = inline(part, self.wire) else {
            return;
        };
        let serial = &mut self.seen[match prefix {
            "AUD" => 0,
            "VID" => 1,
            _ => 2,
        }];
        *serial += 1;
        let id = format!("{prefix}-{serial:03}");
        if turn == 0
            || !answered
            || self.requested.contains(&id)
            || self.selection.pinned.contains(&id)
        {
            return;
        }
        if turn == self.current && !(tool && self.options.inside_turn) {
            return;
        }
        let old = self.current.saturating_sub(turn) > self.options.keep_recent;
        if !self.selection.unchecked.contains(&id)
            && !(self.automatic && size >= self.options.min_bytes && (old || turn == self.current))
        {
            return;
        }
        let text = format!(
            "[Attachment {id} | turn {turn} | {size} bytes omitted. To retrieve it on the next replay write \"need {id}\" on its own line.]"
        );
        *part = match self.wire {
            Wire::Responses => json!({"type":"input_text","text":text}),
            Wire::Messages => json!({"type":"text","text":text}),
            Wire::Gemini => json!({"text":text}),
        };
        self.changed = true;
    }
}

pub(super) fn rewrite(
    items: &mut [Value],
    wire: Wire,
    starts: &HashSet<usize>,
    options: RewriteOptions,
    automatic: bool,
    selection: &ImageSelection,
) -> bool {
    if starts.is_empty() {
        return false;
    }
    let last_answer = items
        .iter()
        .rposition(|item| matches!(item["role"].as_str(), Some("assistant" | "model")));
    let mut policy = Policy {
        wire,
        options,
        selection,
        automatic,
        current: starts.len(),
        requested: request_ids(items),
        seen: [0; 3],
        changed: false,
    };
    let mut turn = 0;
    for (index, item) in items.iter_mut().enumerate() {
        turn += usize::from(starts.contains(&index));
        if matches!(
            item["role"].as_str(),
            Some("assistant" | "model" | "developer" | "system")
        ) {
            continue;
        }
        let tool = !starts.contains(&index);
        if tool
            && item["role"] != "tool"
            && item["role"] != "user"
            && !(matches!(wire, Wire::Gemini) && item.get("role").is_none())
            && !matches!(
                item["type"].as_str(),
                Some("function_call_output" | "custom_tool_call_output")
            )
        {
            continue;
        }
        for field in ["content", "output", "parts"] {
            if let Some(blocks) = item.get_mut(field).and_then(Value::as_array_mut) {
                for block in blocks {
                    policy.visit(
                        block,
                        turn,
                        tool,
                        last_answer.is_some_and(|last| index < last),
                    );
                }
            }
        }
    }
    policy.changed
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gemini_replay_handles_mixed_attachments_and_nested_tool_results() {
        let mut items = vec![
            json!({"role":"user","parts":[{"inlineData":{"mimeType":"image/png","data":"QUJD"}},{"inlineData":{"mimeType":"audio/mp3","data":"QUJD"}}]}),
            json!({"role":"model","parts":[{"functionCall":{"name":"fetch"}}]}),
            json!({"role":"user","parts":[{"function_response":{"name":"fetch","parts":[{"inline_data":{"mime_type":"video/mp4","data":"REVG"}}]}}]}),
            json!({"role":"model","parts":[{"text":"需要 AUD-001"}]}),
            json!({"role":"user","parts":[{"text":"next"}]}),
        ];
        assert!(rewrite(
            &mut items,
            Wire::Gemini,
            &HashSet::from([0, 4]),
            options(),
            true,
            &ImageSelection::default()
        ));
        assert!(
            items[0]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains("IMG-001")
        );
        assert_eq!(items[0]["parts"][1]["inlineData"]["data"], "QUJD");
        assert!(
            items[2]["parts"][0]["function_response"]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains("VID-001")
        );
    }
    fn options() -> RewriteOptions {
        RewriteOptions {
            visible_pictures: 2,
            visible_tokens: 30000,
            inside_turn: true,
            keep_recent: 0,
            min_bytes: 3,
            forced: false,
        }
    }
    #[test]
    fn replay_keeps_current_uploads_links_small_files_and_requested_audio() {
        let old = json!({"role":"user","type":"message","content":[{"type":"input_audio","input_audio":{"data":"QUJD","format":"wav"}},{"type":"input_video","video_url":"data:video/mp4;base64,QUJD"},{"type":"video_url","video_url":{"url":"https://example.org/video"}},{"type":"input_file","file_data":"data:audio/mpeg;base64,QQ=="}]});
        let mut items = vec![
            old.clone(),
            json!({"role":"assistant","content":"need AUD-001"}),
            old.clone(),
        ];
        let starts = HashSet::from([0, 2]);
        assert!(rewrite(
            &mut items,
            Wire::Responses,
            &starts,
            options(),
            true,
            &ImageSelection::default()
        ));
        assert_eq!(items[0]["content"][1]["type"], "input_text");
        assert!(
            items[0]["content"][1]["text"]
                .as_str()
                .unwrap()
                .contains("VID-001")
        );
        for i in [0, 2, 3] {
            assert_eq!(items[0]["content"][i], old["content"][i]);
        }
        assert_eq!(items[2], old);
    }
    #[test]
    fn messages_and_gemini_share_policy_and_keep_the_wire() {
        let starts = HashSet::from([0, 2]);
        let mut items = vec![
            json!({"role":"user","content":[{"type":"audio","source":{"media_type":"audio/wav","data":"QUJD"}}]}),
            json!({"role":"assistant","content":"ok"}),
            json!({"role":"user","content":"next"}),
        ];
        let mut keep = options();
        keep.keep_recent = 1;
        assert!(!rewrite(
            &mut items,
            Wire::Messages,
            &starts,
            keep,
            true,
            &ImageSelection::default()
        ));
        assert!(rewrite(
            &mut items,
            Wire::Messages,
            &starts,
            options(),
            true,
            &ImageSelection::default()
        ));
        assert_eq!(items[0]["content"][0]["type"], "text");
        let mut items = vec![
            json!({"role":"user","parts":[{"inlineData":{"mimeType":"video/mp4","data":"QUJD"}}]}),
            json!({"role":"model","parts":[{"text":"ok"}]}),
            json!({"role":"user","parts":[{"text":"next"}]}),
        ];
        let mut selection = ImageSelection::default();
        assert!(!rewrite(
            &mut items,
            Wire::Gemini,
            &starts,
            options(),
            false,
            &selection
        ));
        selection.unchecked.insert("VID-001".into());
        assert!(rewrite(
            &mut items,
            Wire::Gemini,
            &starts,
            options(),
            false,
            &selection
        ));
        assert!(items[0]["parts"][0]["text"].is_string());
        assert!(items[0]["parts"][0].get("type").is_none());
    }
}
