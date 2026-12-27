use crate::{config::Route, wire};
use anyhow::{Result as StoreResult, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::{collections::HashMap, sync::Mutex};

#[derive(Clone, Serialize, Deserialize)]
pub struct Binding {
    pub upstream: String,
    account: String,
}
// The account namespace must survive route reordering without persisting
// bearer credentials or depending on the public model name.
fn account(route: &Route) -> String {
    let mut hash = Sha256::new();
    hash.update(wire::endpoint_for(&route.base, "files"));
    hash.update([0]);
    hash.update(&route.key);
    format!("{:x}", hash.finalize())
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
impl Binding {
    pub fn matches(&self, route: &Route) -> bool {
        self.account == account(route)
    }
}
type Entries = HashMap<String, Binding>;
pub struct Resources {
    entries: Mutex<Entries>,
    path: PathBuf,
}
fn prefix(kind: &str) -> &'static str {
    if kind == "files" {
        "file-yr-"
    } else {
        "batch-yr-"
    }
}
impl Resources {
    // Only visit attachment fields in the request schema. Tool arguments,
    // examples, user text and metadata can contain literal IDs.
    pub fn resolve_files(&self, body: &mut Value) -> Result<Option<Binding>, ()> {
        let mut owner: Option<Binding> = None;
        let mut resolve = |part: &mut Value| -> Result<(), ()> {
            let field = match part["type"].as_str() {
                Some("input_file" | "input_image") => part.get_mut("file_id"),
                Some("file") => part.pointer_mut("/file/file_id"),
                _ => None,
            };
            if let Some(field) = field
                && let Some(id) = field.as_str()
                && let Some(binding) = self.lookup("files", id)?
            {
                if owner
                    .as_ref()
                    .is_some_and(|previous| previous.account != binding.account)
                {
                    return Err(());
                }
                *field = binding.upstream.clone().into();
                owner = Some(binding);
            }
            Ok(())
        };
        for key in ["input", "messages"] {
            if let Some(items) = body.get_mut(key).and_then(Value::as_array_mut) {
                for item in items {
                    resolve(item)?;
                    if let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) {
                        for part in parts {
                            resolve(part)?;
                        }
                    }
                }
            }
        }
        Ok(owner)
    }
    // An account can outlive its siblings. Continue returning its existing
    // handles in listings and new batch references after a config change.
    pub fn manages(&self, route: &Route) -> bool {
        let owner = account(route);
        self.entries
            .lock()
            .unwrap()
            .values()
            .any(|entry| entry.account == owner)
    }
    pub fn open(root: &Path) -> StoreResult<Self> {
        let path = root.join("resource-bindings.json");
        ensure!(!path.is_symlink(), "invalid resource store");
        let entries: Entries = if path.try_exists()? {
            serde_json::from_slice(&std::fs::read(&path)?)?
        } else {
            HashMap::new()
        };
        ensure!(
            entries.values().all(|v| valid_id(&v.upstream)),
            "invalid stored resource ID"
        );
        Ok(Self {
            entries: Mutex::new(entries),
            path,
        })
    }
    fn save(&self, entries: &Entries) -> StoreResult<()> {
        crate::config::save(&self.path, &serde_json::to_string(entries)?)
    }
    pub fn lookup(&self, kind: &str, id: &str) -> Result<Option<Binding>, ()> {
        if !id.starts_with("file-yr-") && !id.starts_with("batch-yr-") {
            return Ok(None);
        }
        if !id.starts_with(prefix(kind)) {
            return Err(());
        }
        self.entries
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .map(Some)
            .ok_or(())
    }
    pub fn forget(&self, id: &str) -> StoreResult<()> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(row) = entries.remove(id)
            && let Err(e) = self.save(&entries)
        {
            entries.insert(id.into(), row);
            return Err(e);
        }
        Ok(())
    }
    pub fn rewrite(&self, route: &Route, kind: &str, answer: &mut Value) -> Result<(), ()> {
        let mut entries = self.entries.lock().unwrap();
        let mut additions = Entries::new();
        let account = account(route);
        let mut bind =
            |kind: &str, field: &mut Value| -> Result<(), ()> {
                let Some(id) = field.as_str() else {
                    return Err(());
                };
                if !valid_id(id) {
                    return Err(());
                }
                let prefix = prefix(kind);
                if let Some((local, _)) = entries.iter().chain(additions.iter()).find(|(k, v)| {
                    k.starts_with(prefix) && v.upstream == id && v.account == account
                }) {
                    *field = local.clone().into();
                    return Ok(());
                }
                let local = format!("{prefix}{}", uuid::Uuid::new_v4().simple());
                additions.insert(
                    local.clone(),
                    Binding {
                        upstream: id.into(),
                        account: account.clone(),
                    },
                );
                *field = local.into();
                Ok(())
            };
        let mut row = |value: &mut Value| -> Result<(), ()> {
            if !value.is_object() {
                return Err(());
            }
            bind(kind, &mut value["id"])?;
            if kind == "batches" {
                for k in ["input_file_id", "output_file_id", "error_file_id"] {
                    if !value[k].is_null() {
                        bind("files", &mut value[k])?;
                    }
                }
            }
            Ok(())
        };
        if let Some(list) = answer.get_mut("data").and_then(Value::as_array_mut) {
            for entry in list {
                row(entry)?;
            }
            for key in ["first_id", "last_id"] {
                if !answer[key].is_null() {
                    bind(kind, &mut answer[key])?;
                }
            }
        } else {
            row(answer)?;
        }
        if !additions.is_empty() {
            let mut next = entries.clone();
            next.extend(additions);
            self.save(&next).map_err(|_| ())?;
            *entries = next;
        }
        Ok(())
    }
}
