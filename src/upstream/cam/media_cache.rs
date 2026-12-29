use super::*;

pub(super) const TOOL: &str = "view_attachment_by_id";

pub(super) fn definition() -> Value {
    json!({"name": TOOL, "title":"Retrieve an omitted audio or video attachment",
        "description":"Read original audio or video for this task by the threadId and IDs printed in the placeholders. For a large file request one ID with offset=0, then follow nextOffset in decoded bytes.",
        "inputSchema":{"type":"object","properties":{"threadId":{"type":"string"},"ids":{"type":"array","items":{"type":"string"},"minItems":1},"offset":{"type":"integer","minimum":0}},"required":["threadId","ids"]},
        "annotations":{"readOnlyHint":true}})
}

#[derive(Clone, Debug)]
pub(super) struct Cache {
    pub tool: bool,
    pub client: &'static str,
    pub root: std::path::PathBuf,
    pub thread: String,
}

impl Cache {
    pub fn new(root: &Path, thread: &str) -> Option<Self> {
        let thread = safe_thread_id(thread)?;
        if !thread
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        {
            return None;
        }
        Some(Self {
            tool: true,
            client: "codex",
            root: root.join("media"),
            thread: thread.to_owned(),
        })
    }
    fn path(&self) -> std::path::PathBuf {
        self.root.join(format!("{}.json", self.thread))
    }
    pub fn session(app: &Shared, client: &'static str, thread: Option<&str>) -> Option<Self> {
        let mut cache = Self::new(&cache_root(app), thread?)?;
        cache.client = client;
        cache.tool = false;
        cache.root = cache.root.join(client);
        Some(cache)
    }
    pub fn read(&self) -> Option<Value> {
        let data: Value =
            serde_json::from_reader(std::io::BufReader::new(fs::File::open(self.path()).ok()?))
                .ok()?;
        (data["threadId"] == self.thread
            && now_seconds().saturating_sub(data["at"].as_u64()?) <= MAX_AGE_SECONDS)
            .then_some(data)
    }
    pub fn write(&self, mut records: serde_json::Map<String, Value>) -> std::io::Result<()> {
        fs::create_dir_all(&self.root)?;
        let now = now_seconds();
        for value in records.values_mut() {
            value["at"] = now.into();
        }
        if let Some(mut old) = self.read()
            && let Value::Object(previous) = old["media"].take()
        {
            for (key, record) in previous {
                if now.saturating_sub(record["at"].as_u64().unwrap_or(0)) <= MAX_AGE_SECONDS {
                    records.entry(key).or_insert(record);
                }
            }
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&self.root)?;
        let document =
            json!({"threadId":self.thread,"at":now_seconds(),"media":Value::Object(records)});
        serde_json::to_writer(&mut tmp, &document)?;
        tmp.persist(self.path())?;
        sweep(&self.root);
        Ok(())
    }
}

fn unavailable(id: Value) -> Value {
    result(
        id,
        json!({"isError":true,"content":[{"type":"text","text":"Attachment unavailable in this thread or invalid byte range."}]}),
    )
}

pub(super) fn fetch(root: &Path, message: &Value) -> Value {
    let id = message["id"].clone();
    let args = &message["params"]["arguments"];
    let Some(doc) = args["threadId"]
        .as_str()
        .and_then(|thread| Cache::new(root, thread))
        .and_then(|cache| cache.read())
    else {
        return unavailable(id);
    };
    let Some(ids) = args["ids"].as_array().filter(|a| !a.is_empty()) else {
        return unavailable(id);
    };
    let offset = match args.get("offset") {
        None => None,
        Some(n) if ids.len() == 1 && n.is_u64() => n.as_u64().and_then(|x| usize::try_from(x).ok()),
        _ => return unavailable(id),
    };
    let mut content = Vec::new();
    let mut bytes = 0;
    let mut page = None;
    for key in ids {
        let Some(key) = key.as_str().map(str::to_ascii_uppercase) else {
            return unavailable(id);
        };
        let record = &doc["media"][&key];
        if now_seconds().saturating_sub(record["at"].as_u64().unwrap_or(0)) > MAX_AGE_SECONDS {
            return unavailable(id);
        }
        let (Some(mime), Some(encoded)) = (record["mime"].as_str(), record["data"].as_str()) else {
            return unavailable(id);
        };
        let uri = format!("attachment://{}/{key}", doc["threadId"].as_str().unwrap());
        let attachment = if let Some(offset) = offset {
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
                return unavailable(id);
            };
            if offset >= raw.len() {
                return unavailable(id);
            }
            let end = (offset + LINE_LIMIT / 2).min(raw.len());
            page = Some(
                json!({"mimeType":mime,"offset":offset,"nextOffset":(end<raw.len()).then_some(end),"totalBytes":raw.len()}),
            );
            json!({"type":"resource","resource":{"uri":format!("{uri}?offset={offset}"),"mimeType":"application/octet-stream","blob":base64::engine::general_purpose::STANDARD.encode(&raw[offset..end])}})
        } else {
            bytes += encoded.len() + 512;
            if bytes >= LINE_LIMIT {
                return result(
                    id,
                    json!({"isError":true,"structuredContent":{"status":"too_large"},"content":[{"type":"text","text":"Fetch each ID separately using offset=0 and follow nextOffset."}]}),
                );
            }
            if key.starts_with("AUD-") {
                json!({"type":"audio","mimeType":mime,"data":encoded})
            } else {
                json!({"type":"resource","resource":{"uri":uri,"mimeType":mime,"blob":encoded}})
            }
        };
        content.push(json!({"type":"text","text":format!("[Attachment {key} fetched original]")}));
        content.push(attachment);
    }
    let mut answer = json!({"content":content,"isError":false});
    if let Some(page) = page {
        answer["structuredContent"] = page;
    }
    result(id, answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_byte_ranges_and_rejects_expired_or_foreign_records() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::new(root.path(), "demo").unwrap();
        let mut data = serde_json::Map::new();
        data.insert(
            "VID-001".into(),
            json!({"data":"QUJDREVG","mime":"video/mp4"}),
        );
        cache.write(data).unwrap();
        let request = |thread: &str, offset: u64| {
            fetch(
                root.path(),
                &json!({"id":2,"params":{"arguments":{"threadId":thread,"ids":["vid-001"],"offset":offset}}}),
            )
        };
        let result = request("demo", 3);
        assert_eq!(result["result"]["content"][1]["resource"]["blob"], "REVG");
        assert_eq!(result["result"]["structuredContent"]["totalBytes"], 6);
        assert!(result["result"]["structuredContent"]["nextOffset"].is_null());
        for (thread, offset) in [("demo", 6), ("foreign", 0), ("../demo", 0)] {
            assert_eq!(request(thread, offset)["result"]["isError"], true);
        }
        let mut doc = cache.read().unwrap();
        doc["media"]["VID-001"]["at"] = 0.into();
        fs::write(cache.path(), doc.to_string()).unwrap();
        assert_eq!(request("demo", 0)["result"]["isError"], true);
    }
}
