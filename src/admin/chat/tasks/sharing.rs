//! One DAV catalog, materialized in the local task document alongside private tasks.
//! Only definitions cross devices. A local edit or pull never imports a scheduler switch.
use super::*;
use crate::webdav::tasks::{self as dav, Dav};
use std::collections::HashSet;
use uuid::Uuid;

pub(super) const UNAVAILABLE: &str =
    "Shared task storage unavailable. Check WebDAV and strong ETag support.";
const PREFIX: &str = "shared:";
const STATUS: &str = "chat-task-devices.json";

#[derive(Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
struct Catalog {
    generation: u64,
    tasks: Vec<Definition>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    id: String,
    revision: u64,
    draft: Draft,
}

fn check_fields(p: &Value, allowed: &[&str]) -> TaskResult<()> {
    super::super::fields(p, allowed).map_err(|_| INVALID)
}

impl Catalog {
    async fn fetch(client: &Dav) -> TaskResult<(Self, Option<String>)> {
        let Some((value, etag)) = client.definitions().await.map_err(|_| UNAVAILABLE)? else {
            return Ok((Self::default(), None));
        };
        let catalog: Self = serde_json::from_value(value).map_err(|_| UNAVAILABLE)?;
        let mut ids = HashSet::new();
        let mut titles = HashSet::new();
        if catalog.generation == 0
            || catalog.tasks.len() > MAX_TASKS
            || catalog.tasks.iter().any(|t| {
                !t.id
                    .strip_prefix(PREFIX)
                    .is_some_and(|s| Uuid::parse_str(s).is_ok_and(|id| id.to_string() == s))
                    || !ids.insert(&t.id)
                    || !titles.insert(&t.draft.title)
                    || !(1..=catalog.generation).contains(&t.revision)
                    || task_definition(&json!(t.draft)).is_err()
                    || t.draft.title.trim() != t.draft.title
            })
        {
            return Err(UNAVAILABLE);
        }
        Ok((catalog, Some(etag)))
    }

    fn edit(&mut self, p: &Value) -> TaskResult<Option<NewTask>> {
        let delete = p["action"] == "delete_shared";
        let id = p.get("id").map(|s| s.as_str().ok_or(INVALID)).transpose()?;
        let generation = self.generation.checked_add(1).ok_or(UNAVAILABLE)?;
        let mut new = None;
        let index = if let Some(id) = id.filter(|id| id.starts_with(PREFIX)) {
            let revision = p["revision"].as_u64().ok_or(INVALID)?;
            Some(
                self.tasks
                    .iter()
                    .position(|t| t.id == id && t.revision == revision)
                    .ok_or(CONFLICT)?,
            )
        } else {
            None
        };
        if delete {
            check_fields(p, &["action", "id", "revision"])?;
            self.tasks.remove(index.ok_or(INVALID)?);
        } else {
            let draft = task_definition(&p["draft"])?;
            if self
                .tasks
                .iter()
                .enumerate()
                .any(|(i, t)| Some(i) != index && t.draft.title == draft.title)
            {
                return Err("A shared task with this title already exists.");
            }
            if let Some(index) = index {
                check_fields(p, &["action", "id", "revision", "draft"])?;
                self.tasks[index].draft = draft;
                self.tasks[index].revision = generation;
            } else {
                if self.tasks.len() >= MAX_TASKS {
                    return Err("Shared task limit reached.");
                }
                let (uuid, enabled, private) = if let Some(id) = id {
                    check_fields(p, &["action", "id", "revision", "draft"])?;
                    (
                        Uuid::parse_str(id).map_err(|_| INVALID)?,
                        false,
                        Some(p.clone()),
                    )
                } else {
                    check_fields(p, &["action", "draft", "enabled"])?;
                    (Uuid::new_v4(), p["enabled"].as_bool().ok_or(INVALID)?, None)
                };
                let id = format!("{PREFIX}{uuid}");
                if self.tasks.iter().any(|t| t.id == id) {
                    return Err(CONFLICT);
                }
                new = Some(NewTask {
                    id: id.clone(),
                    enabled,
                    private,
                });
                self.tasks.push(Definition {
                    id,
                    revision: generation,
                    draft,
                });
            }
        }
        self.generation = generation;
        Ok(new)
    }
}

struct NewTask {
    id: String,
    enabled: bool,
    private: Option<Value>,
}

fn cached(doc: &Map<String, Value>, scope: &str) -> TaskResult<Vec<Task>> {
    if doc.get("scope").and_then(Value::as_str) != Some(scope) {
        return Ok(vec![]);
    }
    task_rows(doc.get("shared"))
}

pub(super) fn all(root: &Path) -> TaskResult<Vec<Task>> {
    let doc = runtime_store::read_document(&root.join(DOCUMENT)).map_err(|_| STORAGE)?;
    let mut tasks = rows(&doc)?;
    if let Some(scope) = dav::scope(root) {
        tasks.extend(cached(&doc, &scope)?);
    }
    Ok(tasks)
}

pub(super) fn update_results(
    path: &Path,
    shared: bool,
    edit: impl FnOnce(&mut Vec<Task>) -> TaskResult<()>,
) -> TaskResult<()> {
    if !shared {
        return update(path, edit).map(|_| ());
    }
    runtime_store::update_document(path, |doc| {
        let mut tasks = task_rows(doc.get("shared"))?;
        edit(&mut tasks)?;
        doc.insert("shared".into(), json!(tasks));
        Ok(())
    })
    .map_err(|_| STORAGE)?
}

// Mirror only committed versions. Old GETs cannot resurrect deletions or undo newer writes.
fn install(
    root: &Path,
    scope: &str,
    catalog: Catalog,
    new: Option<NewTask>,
    at: u64,
) -> TaskResult<()> {
    if dav::scope(root).as_deref() != Some(scope) {
        return Err(UNAVAILABLE);
    }
    runtime_store::update_document(&root.join(DOCUMENT), |doc| {
        let same = doc.get("scope").and_then(Value::as_str) == Some(scope);
        let previous = doc.get("generation").and_then(Value::as_u64).unwrap_or(0);
        if same && previous > catalog.generation {
            return Err(CONFLICT);
        }
        if same && previous == catalog.generation && new.is_none() {
            return Ok(());
        }
        let mut local = cached(doc, scope)?;
        let mut private = rows(doc)?;
        let mut next = Vec::new();
        for Definition {
            id,
            revision,
            draft,
        } in catalog.tasks
        {
            let mut old = local
                .iter()
                .position(|t| t.id == id)
                .map(|i| local.swap_remove(i));
            let creating = new.as_ref().filter(|n| n.id == id);
            if let Some(params) = creating.and_then(|n| n.private.as_ref()) {
                old = Some(private.remove(index(&private, params)?));
            }
            let enabled = if let Some(n) = creating.filter(|n| n.private.is_none()) {
                n.enabled
            } else {
                old.as_ref().is_some_and(|t| t.enabled)
            };
            let next_run_at = if enabled {
                old.as_ref()
                    .filter(|t| t.draft.interval_minutes == draft.interval_minutes)
                    .and_then(|t| t.next_run_at)
                    .or(Some(at + draft.interval_minutes * 60))
            } else {
                None
            };
            let prev =
                old.filter(|t| t.draft.prompt == draft.prompt && t.draft.model == draft.model);
            next.push(Task {
                id,
                revision,
                draft,
                enabled,
                next_run_at,
                last_run_at: prev.as_ref().and_then(|t| t.last_run_at),
                last_result: prev.and_then(|t| t.last_result),
            });
        }
        doc.insert("scope".into(), json!(scope));
        doc.insert("generation".into(), json!(catalog.generation));
        doc.insert("shared".into(), json!(next));
        if new.is_some_and(|n| n.private.is_some()) {
            doc.insert("tasks".into(), json!(private));
        }
        Ok(())
    })
    .map_err(|_| STORAGE)?
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> TaskResult<T> + Send + 'static,
) -> TaskResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(|_| STORAGE)?
}

async fn pull(root: &Path, client: &Dav) -> TaskResult<()> {
    let (catalog, _) = Catalog::fetch(client).await?;
    let root = root.to_owned();
    let scope = client.scope.clone();
    blocking(move || install(&root, &scope, catalog, None, now())).await
}

async fn write(root: &Path, client: &Dav, p: &Value) -> TaskResult<()> {
    let (mut catalog, tag) = Catalog::fetch(client).await?;
    let root = root.to_owned();
    let scope = client.scope.clone();
    let new = match catalog.edit(p) {
        Err(CONFLICT) => {
            blocking(move || install(&root, &scope, catalog, None, now())).await?;
            return Err(CONFLICT);
        }
        result => result?,
    };
    let path = root.join(DOCUMENT);
    let key = scope.clone();
    let promotion = new.as_ref().and_then(|n| n.private.clone());
    let generation = catalog.generation;
    blocking(move || {
        let doc = runtime_store::read_document(&path).map_err(|_| STORAGE)?;
        if doc.get("scope") == Some(&json!(key))
            && doc.get("generation").and_then(Value::as_u64).unwrap_or(0) >= generation
        {
            return Err(CONFLICT);
        }
        if let Some(p) = promotion {
            index(&rows(&doc)?, &p)?;
        }
        Ok(())
    })
    .await?;
    if !client
        .replace(&json!(catalog), tag.as_deref())
        .await
        .map_err(|_| UNAVAILABLE)?
    {
        pull(&root, client).await?;
        return Err(CONFLICT);
    }
    blocking(move || install(&root, &scope, catalog, new, now())).await
}

fn source(root: &Path) -> TaskResult<String> {
    if let Ok(name) = std::env::var("YOUNG_ROUTER_HOST_TASKS_WEBDAV_SOURCE") {
        return dav::valid_source(&name).then_some(name).ok_or(UNAVAILABLE);
    }
    let path = root.join(STATUS);
    let doc = runtime_store::read_document(&path).map_err(|_| STORAGE)?;
    if let Some(id) = doc.get("device").and_then(Value::as_str) {
        return Ok(id.to_owned());
    }
    runtime_store::update_document(&path, |doc| {
        doc.entry("device")
            .or_insert_with(|| {
                json!(format!(
                    "device-{}",
                    &Uuid::new_v4().simple().to_string()[..12]
                ))
            })
            .as_str()
            .map(str::to_owned)
            .ok_or(STORAGE)
    })
    .map_err(|_| STORAGE)?
}

fn device_rows(tasks: &mut [Value], statuses: &[Value], source: &str, at: u64) {
    for row in tasks {
        row["kind"] = json!("shared_prompt");
        row["source"] = json!(source);
        let mut devices = vec![];
        let mut count = usize::from(row["enabled"] == true);
        for status in statuses.iter().filter(|s| s["source"] != source) {
            let Some(other) = status["tasks"].as_array().and_then(|rows| {
                rows.iter()
                    .find(|r| r["id"] == row["id"] && r["kind"] == "shared_prompt")
            }) else {
                continue;
            };
            let stale = at.abs_diff(status["updated_at"].as_u64().unwrap_or_default()) > 900;
            count += usize::from(!stale && other["enabled"] == true);
            devices.push(json!({"source":status["source"],"enabled":other["enabled"],"stale":stale,"next_run_at":other["next_run_at"],"last_run_at":other["last_run_at"]}));
        }
        row["devices"] = json!(devices);
        row["enabled_instance_count"] = json!(count);
        row["duplicate_enabled_instances"] = json!(count > 1);
    }
}

fn response(root: &Path, at: u64) -> TaskResult<Value> {
    let doc = runtime_store::read_document(&root.join(DOCUMENT)).map_err(|_| STORAGE)?;
    let mut tasks: Vec<Value> = rows(&doc)?.into_iter().map(|t| json!(t)).collect();
    let mut hosts = host::runtime().list(root, at)?;
    let scope = dav::scope(root);
    if let Some(scope) = &scope {
        let name = source(root).unwrap_or_else(|_| "This device".into());
        let devices = runtime_store::read_document(&root.join(STATUS)).unwrap_or_default();
        let statuses = devices
            .get("statuses")
            .and_then(Value::as_array)
            .filter(|_| devices.get("scope").and_then(Value::as_str) == Some(scope))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut shared = cached(&doc, scope)?
            .into_iter()
            .map(|t| json!(t))
            .collect::<Vec<_>>();
        device_rows(&mut shared, statuses, &name, at);
        tasks.extend(shared);
        for row in &mut hosts {
            row["source"] = json!(name);
        }
        let mut other = statuses
            .iter()
            .filter(|s| s["source"] != name)
            .flat_map(|s| remote_task_rows(s, at))
            .collect::<Vec<_>>();
        mark_duplicate_enabled_instances(&mut hosts, &mut other);
        hosts.extend(other);
    }
    tasks.extend(hosts);
    Ok(
        json!({"ok":true,"sharing_available":scope.is_some() && !host::runtime().standby,"tasks":tasks}),
    )
}

fn toggle(root: &Path, p: &Value) -> TaskResult<()> {
    check_fields(p, &["action", "id", "revision", "enabled"])?;
    let enabled = p["enabled"].as_bool().ok_or(INVALID)?;
    let scope = dav::scope(root).ok_or(UNAVAILABLE)?;
    runtime_store::update_document(&root.join(DOCUMENT), |doc| {
        let mut shared = cached(doc, &scope)?;
        let i = index(&shared, p)?;
        let task = &mut shared[i];
        if enabled != task.enabled {
            task.enabled = enabled;
            task.next_run_at = enabled.then(|| now() + task.draft.interval_minutes * 60);
            doc.insert("shared".into(), json!(shared));
        }
        Ok(())
    })
    .map_err(|_| STORAGE)?
}

// Promotion spans a conditional DAV write. Refuse competing edits of that private
// task without holding a storage or Core lock across the network request.
struct Claim(String);
static CLAIMS: std::sync::LazyLock<std::sync::Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);
impl Drop for Claim {
    fn drop(&mut self) {
        if let Ok(mut set) = CLAIMS.lock() {
            set.remove(&self.0);
        }
    }
}

pub(super) async fn handle(root: &Path, p: &Value) -> TaskResult<Value> {
    let original = p["action"].as_str().ok_or(INVALID)?;
    let mut p = p.clone();
    // WebDAV is a global setting: while it is enabled, every prompt task
    // definition uses the shared catalog. Only its enabled state stays local.
    if dav::scope(root).is_some() {
        if original == "save" && p.get("id").is_none() {
            p["action"] = json!("save_shared");
        }
        if original == "delete" && p["id"].as_str().is_some_and(|id| id.starts_with(PREFIX)) {
            p["action"] = json!("delete_shared");
        }
    }
    let action = p["action"].as_str().ok_or(INVALID)?;
    if action != "list" && host::runtime().standby {
        return Err(host::STANDBY);
    }
    let _claim = if matches!(action, "save" | "delete" | "save_shared")
        && let Some(id) = p["id"]
            .as_str()
            .filter(|s| s.len() <= 64 && !s.starts_with(PREFIX))
    {
        if !CLAIMS.lock().map_err(|_| STORAGE)?.insert(id.to_owned()) {
            return Err(CONFLICT);
        }
        Some(Claim(id.to_owned()))
    } else {
        None
    };
    if matches!(action, "save_shared" | "delete_shared" | "refresh_shared") {
        let dir = root.to_owned();
        let client = blocking(move || Dav::open(&dir).map_err(|_| UNAVAILABLE)).await?;
        if action == "refresh_shared" {
            check_fields(&p, &["action"])?;
            pull(root, &client).await?;
        } else {
            write(root, &client, &p).await?;
        }
    }
    let root = root.to_owned();
    blocking(move || {
        let at = now();
        match p["action"].as_str() {
            Some("list") => check_fields(&p, &["action"])?,
            Some("set_enabled" | "run_now") => {
                host::runtime().request(&root, &p, at)?;
            }
            Some("save_shared" | "delete_shared" | "refresh_shared") => {}
            Some("set_local_enabled") => toggle(&root, &p)?,
            _ => {
                request(&root.join(DOCUMENT), &p, at)?;
            }
        }
        response(&root, at)
    })
    .await
}

async fn observations(root: &Path, client: &Dav) -> TaskResult<()> {
    let dir = root.to_owned();
    let scope = client.scope.clone();
    let (source,rows,previous)=blocking(move ||{
        let doc=runtime_store::read_document(&dir.join(DOCUMENT)).map_err(|_|STORAGE)?;
        let mut rows=host::runtime().list(&dir,now())?;
        rows.extend(cached(&doc,&scope)?.into_iter().map(|t|json!({"kind":"shared_prompt","id":t.id,"enabled":t.enabled,"next_run_at":t.next_run_at,"last_run_at":t.last_run_at})));
        let previous=runtime_store::read_document(&dir.join(STATUS)).map_err(|_|STORAGE)?.get("published")==Some(&json!(scope));
        Ok((source(&dir)?,rows,previous))
    }).await?;
    let mut published = None;
    if (!rows.is_empty() || previous) && client.publish(&source, &rows).await.is_ok() {
        published = Some(!rows.is_empty());
    }
    let statuses = client.statuses().await.ok();
    let dir = root.to_owned();
    let scope = client.scope.clone();
    blocking(move || {
        runtime_store::update_document(&dir.join(STATUS), |doc| {
            if let Some(on) = published {
                doc.insert(
                    "published".into(),
                    if on { json!(scope) } else { Value::Null },
                );
            }
            if let Some(values) = statuses {
                doc.insert("scope".into(), json!(scope));
                doc.insert("statuses".into(), json!(values));
            }
        })
        .map_err(|_| STORAGE)
    })
    .await
}

pub(super) async fn scheduler(app: Shared) {
    let weak = Arc::downgrade(&app);
    drop(app);
    let lane = |definitions: bool| {
        let weak = weak.clone();
        async move {
            while let Some(app) = weak.upgrade() {
                let root = app.runtime.clone();
                drop(app);
                let dir = root.clone();
                if let Ok(client) = blocking(move || Dav::open(&dir).map_err(|_| UNAVAILABLE)).await
                {
                    if definitions {
                        let _ = pull(&root, &client).await;
                    } else {
                        let _ = observations(&root, &client).await;
                    }
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    };
    tokio::join!(lane(true), lane(false));
}
