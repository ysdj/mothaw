//! Shared definitions and per-device observations have separate write paths.
use super::*;
const DEFINITIONS: &str = "assistant-task-definitions.json";
const MAX_BYTES: usize = 1024 * 1024;
const PREFIX: &str = "assistant-host-tasks-";

pub(crate) struct Dav {
    client: http::Client,
    url: Url,
    pub scope: String,
}

fn config(dir: &Path) -> Result<(Value, Url, String)> {
    ensure!(enabled(dir)?, "WebDAV disabled");
    let s = settings(dir)?;
    let url = endpoint(&s)?;
    let scope = digest(&format!("{}\n{}", url, s["username"]));
    Ok((s, url, scope))
}

pub(crate) fn scope(dir: &Path) -> Option<String> {
    config(dir).ok().map(|(_, _, scope)| scope)
}

impl Dav {
    pub fn open(dir: &Path) -> Result<Self> {
        let (s, url, scope) = config(dir)?;
        let client =
            http::Client::new(&s, sync_timeout(&s)?, &status_path(dir), redacted_url(&url))?;
        Ok(Self { client, url, scope })
    }

    pub async fn definitions(&self) -> Result<Option<(Value, String)>> {
        let url = sibling_url(&self.url, DEFINITIONS)?;
        let reply = self
            .client
            .request_raw("GET", &url, None, &[], MAX_BYTES)
            .await?;
        if reply.status == 404 {
            return Ok(None);
        }
        ensure!(reply.status == 200, "cannot read shared definitions");
        let tag = reply.header("etag").unwrap_or_default().to_owned();
        Ok(Some((strict_json(&reply.body)?, tag)))
    }

    pub async fn replace(&self, value: &Value, etag: Option<&str>) -> Result<bool> {
        let condition = match etag {
            None => ("If-None-Match".into(), "*".into()),
            Some(tag) => {
                ensure!(
                    tag.len() >= 2
                        && tag.starts_with('"')
                        && tag.ends_with('"')
                        && !tag[1..tag.len() - 1].contains('"'),
                    "Strong ETag required"
                );
                ("If-Match".into(), tag.to_owned())
            }
        };
        let bytes = serde_json::to_vec(value)?;
        ensure!(bytes.len() <= MAX_BYTES, "definitions too large");
        let url = sibling_url(&self.url, DEFINITIONS)?;
        let reply = self
            .client
            .request_raw(
                "PUT",
                &url,
                Some(bytes),
                &[
                    condition,
                    ("Content-Type".into(), "application/json".into()),
                ],
                4096,
            )
            .await?;
        if matches!(reply.status, 409 | 412) {
            return Ok(false);
        }
        ensure!(
            matches!(reply.status, 200 | 201 | 204),
            "cannot write shared definitions"
        );
        Ok(true)
    }

    pub async fn publish(&self, source: &str, rows: &[Value]) -> Result<()> {
        ensure!(valid_source(source), "invalid source");
        let tasks: Vec<_> = rows.iter().filter_map(status_row).collect();
        let payload = json!({"source":source,"updated_at":Utc::now().timestamp(),"tasks":tasks});
        let bytes = serde_json::to_vec(&payload)?;
        ensure!(bytes.len() <= 64 * 1024, "device status too large");
        let url = sibling_url(&self.url, &format!("{PREFIX}{source}.json"))?;
        self.client.put(&url, bytes, "application/json").await?;
        Ok(())
    }

    pub async fn statuses(&self) -> Result<Vec<Value>> {
        let client = &self.client;
        let url = &self.url;
        let collection = collection_url(url)?;
        let listing = client
            .request(
                "PROPFIND",
                &collection,
                None,
                &[("Depth".into(), "1".into())],
                256 * 1024,
            )
            .await?;
        let xml = std::str::from_utf8(&listing.body)?;
        let document = roxmltree::Document::parse(xml)?;
        let mut statuses = Vec::new();
        let mut sources = BTreeSet::new();
        let collection_path = collection.path().trim_end_matches('/');
        for response in document.descendants().filter(|node| {
            node.is_element()
                && node.tag_name().namespace() == Some("DAV:")
                && node.tag_name().name() == "response"
        }) {
            let Some(href) = response
                .descendants()
                .find(|node| {
                    node.is_element()
                        && node.tag_name().namespace() == Some("DAV:")
                        && node.tag_name().name() == "href"
                })
                .and_then(|node| node.text())
            else {
                continue;
            };
            let Ok(target) = collection.join(href) else {
                continue;
            };
            if target.origin() != collection.origin() || target.path().contains("..") {
                continue;
            }
            let target_path = target.path().trim_end_matches('/');
            let Some((parent, _)) = target_path.rsplit_once('/') else {
                continue;
            };
            if parent != collection_path || target_path == collection_path {
                continue;
            }
            let Some(name) = target.path_segments().and_then(Iterator::last) else {
                continue;
            };
            let Some(source) = name
                .strip_prefix(PREFIX)
                .and_then(|s| s.strip_suffix(".json"))
            else {
                continue;
            };
            if source.is_empty()
                || source.len() > 32
                || !source
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            {
                continue;
            }
            if !sources.insert(source.to_owned()) || sources.len() > 32 {
                continue;
            }
            let Ok(reply) = client.get(&sibling_url(url, name)?, 64 * 1024).await else {
                continue;
            };
            let Ok(value) = serde_json::from_slice::<Value>(&reply.body) else {
                continue;
            };
            if value["source"] == source
                && value["updated_at"].as_i64().is_some()
                && value["tasks"]
                    .as_array()
                    .is_some_and(|rows| rows.len() <= 64)
            {
                let tasks: Vec<_> = value["tasks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(status_row)
                    .collect();
                statuses
                    .push(json!({"source":source,"updated_at":value["updated_at"],"tasks":tasks}));
            }
        }
        Ok(statuses)
    }
}

pub(crate) fn valid_source(source: &str) -> bool {
    !source.is_empty()
        && source.len() <= 32
        && source
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

// Apply the same allowlist on both sides; never persist model output from another device.
fn status_row(row: &Value) -> Option<Value> {
    let id = row["id"].as_str()?;
    let mut value = json!({"id":id,"enabled":row["enabled"].as_bool()?,"next_run_at":row["next_run_at"].as_u64(),"last_run_at":row["last_run_at"].as_u64()});
    match row["kind"].as_str()? {
        "shared_prompt"
            if id
                .strip_prefix("shared:")
                .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok()) =>
        {
            value["kind"] = json!("shared_prompt")
        }
        "host" if id.starts_with("host:") && id.len() <= 64 => {
            value["kind"] = json!("host");
            value["title"] = json!(row["title"].as_str().filter(|s| s.len() <= 160)?);
            value["interval_minutes"] = json!(row["interval_minutes"].as_u64()?);
            value["revision"] = json!(row["revision"].as_u64().unwrap_or(1));
            value["queued"] = json!(row["queued"] == true);
            value["running"] = json!(row["running"] == true);
            value["last_result"] = json!(row["last_result"].as_str().filter(|s| s.len() <= 128));
        }
        _ => return None,
    }
    Some(value)
}
