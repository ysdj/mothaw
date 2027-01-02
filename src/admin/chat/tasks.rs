//! Local recurring Assistant tasks. Only explicit user actions save prompts or control host jobs.

mod host;
mod sharing;

use crate::{Shared, runtime_store};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{path::Path, sync::Arc, time::Duration};

const DOCUMENT: &str = "chat-tasks.json";
const MAX_TASKS: usize = 32;
const MAX_PROMPT: usize = 4096;
const MAX_RESULT: usize = 8192;
const INVALID: &str = "Invalid task parameters.";
const CONFLICT: &str = "This task changed or was deleted. Refresh the task list.";
const STORAGE: &str = "Task storage is unavailable.";
type TaskResult<T> = Result<T, &'static str>;

pub(super) fn error(message: &'static str) -> super::ChatError {
    use axum::http::StatusCode;
    let (status, code) = match message {
        STORAGE => (StatusCode::SERVICE_UNAVAILABLE, "task_storage_unavailable"),
        sharing::UNAVAILABLE => (StatusCode::SERVICE_UNAVAILABLE, "task_sharing_unavailable"),
        host::STANDBY => (StatusCode::SERVICE_UNAVAILABLE, "host_tasks_standby"),
        CONFLICT => (StatusCode::CONFLICT, "task_revision_conflict"),
        _ => (StatusCode::BAD_REQUEST, "invalid_task"),
    };
    super::ChatError(status, code, message)
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Draft {
    title: String,
    interval_minutes: u64,
    prompt: String,
    model: String,
}

#[derive(Deserialize, Serialize)]
struct Task {
    id: String,
    // This is the definition revision. A run must not invalidate an open editor.
    revision: u64,
    #[serde(flatten)]
    draft: Draft,
    enabled: bool,
    next_run_at: Option<u64>,
    last_run_at: Option<u64>,
    last_result: Option<String>,
}

fn parse_draft(value: &Value) -> TaskResult<Draft> {
    if !value.is_object() {
        return Err(INVALID);
    }
    let draft = Draft::deserialize(value).map_err(|_| INVALID)?;
    if !super::valid_label(&draft.model, 1024)
        || draft.prompt.len() > MAX_PROMPT
        || draft.prompt.trim().is_empty()
    {
        return Err(INVALID);
    }
    Ok(draft)
}

fn task_definition(value: &Value) -> TaskResult<Draft> {
    let mut draft = parse_draft(value)?;
    if !super::valid_label(&draft.title, 160) || !(1..=10080).contains(&draft.interval_minutes) {
        return Err(INVALID);
    }
    draft.title = draft.title.trim().to_owned();
    Ok(draft)
}

pub(super) fn validate_draft(value: &Value) -> TaskResult<()> {
    task_definition(value).map(|_| ())
}

pub(super) fn listing(app: &Shared) -> TaskResult<Value> {
    let tasks = sharing::all(&app.runtime)?;
    let rows: Vec<Value> = tasks
        .iter()
        .map(|task| {
            json!({

                "id": task.id,
                "revision": task.revision,
                "title": task.draft.title,
                "model": task.draft.model,
                "interval_minutes": task.draft.interval_minutes,
                "enabled": task.enabled,
                "next_run_at": task.next_run_at,
                "last_run_at": task.last_run_at,
                "last_result": task.last_result.as_deref().map(|text| text.chars().take(400).collect::<String>()),

            })
        })
        .collect();
    Ok(json!({"tasks": rows}))
}
fn rows(document: &Map<String, Value>) -> TaskResult<Vec<Task>> {
    task_rows(document.get("tasks"))
}

fn task_rows(value: Option<&Value>) -> TaskResult<Vec<Task>> {
    match value {
        None => Ok(Vec::new()),
        Some(value) if value.as_array().is_some_and(|a| a.len() <= MAX_TASKS) => {
            let tasks = Vec::<Task>::deserialize(value).map_err(|_| STORAGE)?;
            if tasks
                .iter()
                .any(|t| !(1..=10080).contains(&t.draft.interval_minutes))
            {
                return Err(STORAGE);
            }
            Ok(tasks)
        }
        _ => Err(STORAGE),
    }
}

fn read(path: &Path) -> TaskResult<Vec<Task>> {
    rows(&runtime_store::read_document(path).map_err(|_| STORAGE)?)
}

fn update(
    path: &Path,
    edit: impl FnOnce(&mut Vec<Task>) -> TaskResult<()>,
) -> TaskResult<Vec<Task>> {
    runtime_store::update_document(path, |document| {
        let mut tasks = rows(document)?;
        edit(&mut tasks)?;
        document.insert("tasks".into(), json!(tasks));
        Ok(tasks)
    })
    .map_err(|_| STORAGE)?
}

fn index(tasks: &[Task], params: &Value) -> TaskResult<usize> {
    let id = super::text(&params["id"], 64).ok_or(INVALID)?;
    let revision = params["revision"].as_u64().ok_or(INVALID)?;
    if id.starts_with(host::PREFIX) {
        return Err(CONFLICT);
    }
    tasks
        .iter()
        .position(|t| t.id == id && t.revision == revision)
        .ok_or(CONFLICT)
}

fn request(path: &Path, params: &Value, now: u64) -> TaskResult<Value> {
    let tasks = match params["action"].as_str() {
        Some("list") => {
            super::fields(params, &["action"]).map_err(|_| INVALID)?;
            read(path)?
        }
        Some("save") => {
            super::fields(params, &["action", "draft", "enabled", "id", "revision"])
                .map_err(|_| INVALID)?;
            let enabled = params["enabled"].as_bool().ok_or(INVALID)?;
            let draft = task_definition(&params["draft"])?;
            let next_run_at = enabled.then_some(now + draft.interval_minutes * 60);
            update(path, |tasks| {
                let editing = params.get("id").is_some() || params.get("revision").is_some();
                let at = editing.then(|| index(tasks, params)).transpose()?;
                if tasks
                    .iter()
                    .enumerate()
                    .any(|(i, t)| Some(i) != at && t.draft.title == draft.title)
                {
                    return Err("A task with this title already exists.");
                }
                if let Some(at) = at {
                    let task = &mut tasks[at];
                    task.revision = task.revision.checked_add(1).ok_or(STORAGE)?;
                    if task.draft.model != draft.model || task.draft.prompt != draft.prompt {
                        task.last_result = None;
                        task.last_run_at = None;
                    }
                    task.draft = draft;
                    task.enabled = enabled;
                    task.next_run_at = next_run_at;
                } else {
                    if tasks.len() >= MAX_TASKS {
                        return Err("Task limit reached.");
                    }
                    tasks.push(Task {
                        id: uuid::Uuid::new_v4().to_string(),
                        revision: 1,
                        draft,
                        enabled,
                        next_run_at,
                        last_run_at: None,
                        last_result: None,
                    });
                }
                Ok(())
            })?
        }
        Some("delete") => {
            super::fields(params, &["action", "id", "revision"]).map_err(|_| INVALID)?;
            update(path, |tasks| {
                tasks.remove(index(tasks, params)?);
                Ok(())
            })?
        }
        _ => return Err(INVALID),
    };
    Ok(json!({"ok":true, "tasks":tasks}))
}

fn now() -> u64 {
    chrono::Utc::now().timestamp() as u64
}

async fn run(app: &Shared, draft: &Draft) -> TaskResult<String> {
    let selection = super::ModelSelection {
        model: draft.model.clone(),
        deployment_id: None,
        effort: None,
    };
    if !selection.available(&app.current()) {
        return Err("Task model unavailable.");
    }
    let context = super::ToolContext {
        model: draft.model.clone(),
        app: Arc::downgrade(app),
        ids: None,
        proposal: Default::default(),
        task_draft: Default::default(),
    };
    let tools = super::app_tools(context).map_err(|_| INVALID)?;
    let transport = super::GatewayTransport {
        app: Arc::downgrade(app),
        ids: None,
        selection,
    };
    let work = super::run_agent(
        transport,
        &draft.model,
        None,
        super::Message::user(&draft.prompt),
        &[],
        tools,
        super::ToolBudget::default(),
        None,
    );
    let answer = tokio::time::timeout(super::TURN_TIMEOUT, work)
        .await
        .map_err(|_| "Agent timed out.")?
        .map_err(|_| "Agent request failed.")?;
    Ok(answer.output().chars().take(MAX_RESULT).collect())
}
pub(super) async fn handle(app: &Shared, params: &Value) -> TaskResult<Value> {
    if params["action"] == "preview" {
        super::fields(params, &["action", "draft"]).map_err(|_| INVALID)?;
        let draft = parse_draft(&params["draft"])?;
        return Ok(json!({"ok":true,"result":run(app,&draft).await?}));
    }
    sharing::handle(&app.runtime, params).await
}

fn mark_duplicate_enabled_instances(local: &mut [Value], remote: &mut [Value]) {
    let key = |row: &Value| {
        row["task_key"]
            .as_str()
            .or_else(|| row["id"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let mut enabled = std::collections::HashMap::<String, usize>::new();
    for row in local.iter().chain(remote.iter()) {
        if row["enabled"] == true && row["stale"] != true {
            *enabled.entry(key(row)).or_default() += 1;
        }
    }
    for row in local.iter_mut().chain(remote.iter_mut()) {
        let count = enabled.get(&key(row)).copied().unwrap_or_default();
        if let Some(object) = row.as_object_mut() {
            object.remove("task_key");
        }
        row["duplicate_enabled_instances"] = json!(count > 1);
        row["enabled_instance_count"] = json!(count);
    }
}

fn remote_task_rows(remote: &Value, at: u64) -> Vec<Value> {
    let Some(source) = remote["source"].as_str().filter(|source| {
        !source.is_empty()
            && source.len() <= 32
            && source
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
    }) else {
        return vec![];
    };
    let stale = at.abs_diff(remote["updated_at"].as_u64().unwrap_or_default()) > 15 * 60;
    remote["tasks"].as_array().into_iter().flatten().filter_map(|row| {
        let title = row["title"].as_str().filter(|s| !s.is_empty() && s.len() <= 160)?;
        let interval = row["interval_minutes"].as_u64().filter(|n| (1..=10080).contains(n))?;
        let revision = row["revision"].as_u64().unwrap_or(1);
        let enabled = row["enabled"].as_bool().unwrap_or(false);
        if row["kind"] == "host" {
            let id = row["id"].as_str().filter(|id| id.strip_prefix("host:").is_some_and(|suffix| !suffix.is_empty() && suffix.len() <= 59
                && suffix.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))))?;
            return Some(json!({"kind":"remote_host","id":format!("remote:host:{source}:{id}"),"task_key":id,"source":source,
                "title":title,"revision":revision,"enabled":enabled,"interval_minutes":interval,
                "queued":row["queued"].as_bool().unwrap_or(false),"running":row["running"].as_bool().unwrap_or(false),
                "next_run_at":row["next_run_at"].as_u64(),"last_run_at":row["last_run_at"].as_u64(),
                "last_result":row["last_result"].as_str().map(|s|s.chars().take(300).collect::<String>()),"stale":stale}));
        }
        None
    }).collect()
}

#[cfg(test)]
mod remote_host_tests {
    use super::*;

    #[test]
    fn remote_rows_are_read_only_identified_and_expire() {
        let value = json!({"source":"LV","updated_at":1000,"tasks":[{
            "kind":"host", "id":"host:lv-media-sync","title":"Media sync","revision":4,"enabled":true,
            "interval_minutes":60,"queued":false,"running":false,"next_run_at":3600,
            "last_run_at":900,"last_result":"Succeeded (exit 0).","executable":"/private/script"}]});
        let rows = remote_task_rows(&value, 1001);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "remote:host:LV:host:lv-media-sync");
        assert_eq!(rows[0]["kind"], "remote_host");
        assert_eq!(rows[0]["stale"], false);
        assert!(rows[0].get("executable").is_none());
        assert_eq!(remote_task_rows(&value, 2000)[0]["stale"], true);
        let mut local = vec![json!({"kind":"host","id":"host:lv-media-sync","enabled":true})];
        let mut other = remote_task_rows(&value, 1001);
        other[0]["source"] = json!("desktop-2");
        other[0]["id"] = json!("remote:host:desktop-2:host:lv-media-sync");
        mark_duplicate_enabled_instances(&mut local, &mut other);
        assert_eq!(local[0]["enabled_instance_count"], 2);
        assert_eq!(other[0]["duplicate_enabled_instances"], true);
        let mut invalid = value;
        invalid["source"] = "../private".into();
        assert!(remote_task_rows(&invalid, 1001).is_empty());
    }
}
fn publish(path: &Path, now: u64, due: Vec<Task>, retry: bool) -> TaskResult<()> {
    sharing::update_results(
        path,
        due.first()
            .is_some_and(|task| task.id.starts_with("shared:")),
        |tasks| {
            for result in due {
                // Discard late results after edits, deletion or a competing tick.
                if let Some(task) = tasks.iter_mut().find(|t| {
                    t.id == result.id
                        && t.revision == result.revision
                        && t.enabled
                        && t.next_run_at == result.next_run_at
                }) {
                    task.last_result = result.last_result;
                    task.last_run_at = Some(now);
                    // Coalesce downtime into one check and keep the original cadence.
                    let period = task.draft.interval_minutes * 60;
                    let elapsed = now - result.next_run_at.unwrap();
                    task.next_run_at = if retry {
                        Some(now + 300)
                    } else {
                        Some(now + (period - elapsed % period))
                    };
                }
            }
            Ok(())
        },
    )?;
    Ok(())
}

pub(crate) async fn scheduler(app: Shared, gateway_ip: std::net::IpAddr) {
    // Independent lanes: a slow WebDAV read or host process must not hold up the other.
    tokio::join!(
        prompt_scheduler(app.clone()),
        host::scheduler(app.clone(), gateway_ip),
        sharing::scheduler(app),
    );
}

async fn prompt_scheduler(app: Shared) {
    let weak = Arc::downgrade(&app);
    drop(app);
    let mut failed = false;
    while let Some(app) = weak.upgrade() {
        let unavailable = tick(&app).await.is_err();
        drop(app);
        if unavailable && !failed {
            eprintln!("Local scheduled checks unavailable; retrying in 30 seconds.");
        }
        failed = unavailable;
        tokio::time::sleep(Duration::from_secs(if failed { 30 } else { 5 })).await;
    }
}

async fn tick(app: &Shared) -> TaskResult<()> {
    let root = app.runtime.clone();
    let mut due = tokio::task::spawn_blocking(move || sharing::all(&root))
        .await
        .map_err(|_| STORAGE)??;
    let at = now();
    due.retain(|task| task.enabled && task.next_run_at.is_some_and(|t| t <= at));
    use futures_util::StreamExt;
    let mut work = futures_util::stream::iter(due)
        .map(|mut task| async move {
            match run(app, &task.draft).await {
                Ok(result) => {
                    task.last_result = Some(result);
                    (task, false)
                }
                Err(error) => {
                    task.last_result = Some(format!(
                        "Task failed; retry scheduled in 5 minutes: {error}"
                    ));
                    (task, true)
                }
            }
        })
        .buffer_unordered(4);
    while let Some((task, retry)) = work.next().await {
        let path = app.runtime.join(DOCUMENT);
        tokio::task::spawn_blocking(move || publish(&path, now(), vec![task], retry))
            .await
            .map_err(|_| STORAGE)??;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prompt_roundtrip_and_late_results() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(DOCUMENT);
        let draft = json!({"title":"Check","prompt":"Review this code: print(1)","model":"fixture","interval_minutes":1});
        let save = json!({"action":"save","enabled":true,"draft":draft});
        let row = request(&path, &save, 100).unwrap()["tasks"][0].clone();
        assert_eq!(row["next_run_at"], 160);
        assert!(request(&path, &save, 110).is_err());
        let mut due = read(&path).unwrap();
        due[0].last_result = Some("answer".into());
        publish(&path, 285, due, false).unwrap();
        let stale = read(&path).unwrap();
        assert_eq!(stale[0].next_run_at, Some(340));
        let pause =
            json!({"action":"save","id":row["id"],"enabled":false,"revision":1,"draft":draft});
        request(&path, &pause, 300).unwrap();
        publish(&path, 350, stale, false).unwrap();
        assert_eq!(read(&path).unwrap()[0].last_run_at, Some(285));
        assert!(request(&path, &pause, 360).is_err());
        let retry_root = tempfile::tempdir().unwrap();
        let retry_path = retry_root.path().join(DOCUMENT);
        let retry_save = json!({"action":"save","enabled":true,"draft":{"title":"Retry","prompt":"Check","model":"fixture","interval_minutes":1}});
        request(&retry_path, &retry_save, 0).unwrap();
        let retry = read(&retry_path).unwrap();
        publish(&retry_path, 500, retry, true).unwrap();
        assert_eq!(read(&retry_path).unwrap()[0].next_run_at, Some(800));
        assert!(
            validate_draft(&json!({"title":"x","interval_minutes":1,"script":"true"})).is_err()
        );
    }
}
