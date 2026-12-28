use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use tokio::time::Instant;

const LIMIT: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskId {
    RelayLogin,
    RelayGroups,
    RelayNegativeBalance,
    RelaySignedInBalance,
    WebdavSync,
    ClientModelSync,
    ImageContextCleanup,
    ProxySupervision,
}
const TASKS: [TaskId; 8] = [
    TaskId::RelayLogin,
    TaskId::RelayGroups,
    TaskId::RelayNegativeBalance,
    TaskId::RelaySignedInBalance,
    TaskId::WebdavSync,
    TaskId::ClientModelSync,
    TaskId::ImageContextCleanup,
    TaskId::ProxySupervision,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    Partial,
    Failed,
    Skipped,
}

#[derive(Clone, Debug)]
pub struct TaskResult {
    pub outcome: Outcome,
    pub detail: Option<Value>,
}

impl TaskResult {
    pub fn succeeded() -> Self {
        Self {
            outcome: Outcome::Succeeded,
            detail: None,
        }
    }

    pub fn failed(detail: Value) -> Self {
        Self {
            outcome: Outcome::Failed,
            detail: nonempty_detail(detail),
        }
    }

    pub fn skipped() -> Self {
        Self {
            outcome: Outcome::Skipped,
            detail: None,
        }
    }
}

fn nonempty_detail(detail: Value) -> Option<Value> {
    (!detail.is_null() && !detail.as_object().is_some_and(serde_json::Map::is_empty))
        .then_some(detail)
}

#[derive(Clone, Serialize)]
struct Run {
    started_at: String,
    finished_at: String,
    duration_ms: i64,
    outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    succeeded: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issues: Option<Vec<Value>>,
}

#[derive(Default, PartialEq)]
struct Plan {
    interval: Option<Duration>,
    deadline: Option<DateTime<Utc>>,
    blocked: bool,
}

#[derive(Default)]
struct State {
    revision: u64,
    plans: BTreeMap<TaskId, Plan>,
    running: BTreeMap<TaskId, String>,
    history: BTreeMap<TaskId, VecDeque<Run>>,
}

pub struct Scheduled {
    path: PathBuf,
    state: Mutex<State>,
    writer: Mutex<()>,
}

fn now() -> DateTime<Utc> {
    let wall = Utc::now();
    DateTime::from_timestamp_millis(wall.timestamp_millis()).unwrap_or(wall)
}

fn stamp() -> String {
    now().to_rfc3339_opts(SecondsFormat::Millis, false)
}

fn saved_time(value: &Value) -> Option<&str> {
    let value = value.as_str()?;
    (value.chars().count() <= 40 && DateTime::parse_from_rfc3339(value).is_ok()).then_some(value)
}

fn saved_count(row: &serde_json::Map<String, Value>, name: &str) -> Option<u64> {
    row.get(name)?.as_u64()
}

fn saved_outcome(value: &Value) -> Option<Outcome> {
    match value.as_str()? {
        "succeeded" => Some(Outcome::Succeeded),
        "partial" => Some(Outcome::Partial),
        "failed" => Some(Outcome::Failed),
        "skipped" => Some(Outcome::Skipped),
        _ => None,
    }
}

fn safe_detail(value: Option<&Value>) -> Option<Value> {
    let source = value?.as_object()?;
    let mut detail = serde_json::Map::new();
    for (key, value) in source {
        if key.chars().count() > 80
            || !(value.is_string()
                || value.is_boolean()
                || value.as_i64().is_some()
                || value.as_u64().is_some())
        {
            continue;
        }
        detail.insert(key.clone(), value.clone());
    }
    if detail.is_empty() {
        return None;
    }
    let cleaned = super::logs::safe_public_value(&Value::Object(detail));
    (!cleaned.as_object().is_none_or(serde_json::Map::is_empty)).then_some(cleaned)
}

fn safe_issues(value: Option<&Value>) -> Option<Vec<Value>> {
    let issues = value?
        .as_array()?
        .iter()
        .take(8)
        .filter_map(|issue| safe_detail(Some(issue)))
        .collect::<Vec<_>>();
    (!issues.is_empty()).then_some(issues)
}

fn saved_duration(started_at: &str, finished_at: &str) -> Option<i64> {
    let started = DateTime::parse_from_rfc3339(started_at).ok()?;
    let finished = DateTime::parse_from_rfc3339(finished_at).ok()?;
    let micros = finished.signed_duration_since(started).num_microseconds()?;
    Some(if micros <= 0 {
        0
    } else {
        (micros + 500) / 1_000
    })
}

fn load_history(document: &Value) -> BTreeMap<TaskId, VecDeque<Run>> {
    let Some(document) = document.as_object() else {
        return BTreeMap::new();
    };
    let mut history = BTreeMap::new();
    for task in TASKS {
        let Some(rows) = document
            .get(
                serde_json::to_value(task)
                    .expect("serializable task id")
                    .as_str()
                    .unwrap(),
            )
            .and_then(Value::as_array)
        else {
            continue;
        };
        let mut cleaned = VecDeque::new();
        for row in rows.iter().take(LIMIT) {
            let Some(row) = row.as_object() else {
                continue;
            };
            let Some(outcome) = row.get("outcome").and_then(saved_outcome) else {
                continue;
            };
            let Some(started_at) = row.get("started_at").and_then(saved_time) else {
                continue;
            };
            let Some(finished_at) = row.get("finished_at").and_then(saved_time) else {
                continue;
            };
            let Some(duration_ms) = saved_duration(started_at, finished_at) else {
                continue;
            };
            cleaned.push_back(Run {
                started_at: started_at.to_owned(),
                finished_at: finished_at.to_owned(),
                duration_ms,
                outcome,
                succeeded: saved_count(row, "succeeded"),
                failed: saved_count(row, "failed"),
                skipped: saved_count(row, "skipped"),
                detail: safe_detail(row.get("detail")),
                issues: safe_issues(row.get("issues")),
            });
        }
        history.insert(task, cleaned);
    }
    history
}

impl Scheduled {
    pub fn open(root: &Path) -> Self {
        let path = root.join("scheduled-task-history.json");
        let history = match fs::read(&path) {
            Ok(raw) => serde_json::from_slice::<Value>(&raw)
                .map(|document| load_history(&document))
                .unwrap_or_else(|_| {
                    eprintln!("scheduled task history could not be decoded");
                    BTreeMap::new()
                }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(_) => {
                eprintln!("scheduled task history could not be read");
                Default::default()
            }
        };
        Self {
            path,
            state: Mutex::new(State {
                history,
                ..State::default()
            }),
            writer: Mutex::new(()),
        }
    }

    pub fn plan(&self, task: TaskId, interval: Option<Duration>, due: Option<Instant>) {
        let wall = Utc::now();
        let deadline = due
            .and_then(|due| {
                chrono::Duration::from_std(due.saturating_duration_since(Instant::now())).ok()
            })
            .and_then(|delay| wall.checked_add_signed(delay))
            .and_then(|at| {
                DateTime::from_timestamp(
                    at.timestamp() + i64::from(at.timestamp_subsec_millis() >= 500),
                    0,
                )
            });
        self.set_plan(
            task,
            Plan {
                interval,
                deadline,
                blocked: false,
            },
        );
    }

    pub fn plan_blocked(&self, task: TaskId, interval: Duration) {
        self.set_plan(
            task,
            Plan {
                interval: Some(interval),
                deadline: None,
                blocked: true,
            },
        );
    }

    fn set_plan(&self, task: TaskId, plan: Plan) {
        let mut state = self.state.lock().unwrap();
        let current = state.plans.entry(task).or_default();
        if *current != plan {
            *current = plan;
            state.revision += 1;
        }
    }

    pub fn begin(&self, task: TaskId) {
        let mut state = self.state.lock().unwrap();
        state.running.insert(task, stamp());
        state.revision += 1;
    }

    pub fn finish(&self, task: TaskId, outcome: Outcome, facts: Value) {
        self.finish_report(task, outcome, None, Some(&facts), Vec::new());
    }

    pub fn finish_with_issues(&self, task: TaskId, outcome: Outcome, issues: Vec<Value>) {
        self.finish_report(task, outcome, None, None, issues);
    }

    /// Summarize a task's per-account outcomes with the same outcome, count,
    /// issue-deduplication and issue-cap rules as the original scheduler.
    pub fn finish_batch(&self, task: TaskId, outcomes: impl IntoIterator<Item = TaskResult>) {
        let mut succeeded = 0u64;
        let mut failed = 0u64;
        let mut skipped = 0u64;
        let mut partial = false;
        let mut issues: Vec<(String, Value, u64)> = Vec::new();
        for result in outcomes {
            match result.outcome {
                Outcome::Succeeded => succeeded += 1,
                Outcome::Skipped => skipped += 1,
                Outcome::Failed | Outcome::Partial => {
                    failed += 1;
                    partial |= result.outcome == Outcome::Partial;
                    let Some(detail) = result.detail else {
                        continue;
                    };
                    let Some(identity) = issue_identity(&detail) else {
                        continue;
                    };
                    if let Some((_, _, accounts)) =
                        issues.iter_mut().find(|(key, _, _)| *key == identity)
                    {
                        *accounts += 1;
                    } else if issues.len() < 8 {
                        issues.push((identity, detail, 1));
                    }
                }
            }
        }
        let outcome = if partial || (succeeded > 0 && (failed > 0 || skipped > 0)) {
            Outcome::Partial
        } else if failed > 0 {
            Outcome::Failed
        } else if succeeded > 0 {
            Outcome::Succeeded
        } else {
            Outcome::Skipped
        };
        let issues = issues
            .into_iter()
            .map(|(_, mut detail, accounts)| {
                if let Some(object) = detail.as_object_mut() {
                    object.insert("accounts".into(), accounts.into());
                }
                detail
            })
            .collect();
        self.finish_report(
            task,
            outcome,
            Some((succeeded, failed, skipped)),
            None,
            issues,
        );
    }

    fn finish_report(
        &self,
        task: TaskId,
        outcome: Outcome,
        counts: Option<(u64, u64, u64)>,
        detail: Option<&Value>,
        issues: Vec<Value>,
    ) {
        let finished_at = now();
        let _writer = self.writer.lock().unwrap();
        let history = {
            let mut state = self.state.lock().unwrap();
            let Some(started_at) = state.running.remove(&task) else {
                return;
            };
            let finished = finished_at.to_rfc3339_opts(SecondsFormat::Millis, false);
            let rows = state.history.entry(task).or_default();
            let (succeeded, failed, skipped) = counts
                .map(|(succeeded, failed, skipped)| (Some(succeeded), Some(failed), Some(skipped)))
                .unwrap_or((None, None, None));
            let issues = safe_issues(Some(&Value::Array(issues)));
            rows.push_front(Run {
                duration_ms: saved_duration(&started_at, &finished).unwrap_or(0),
                started_at,
                finished_at: finished,
                outcome,
                succeeded,
                failed,
                skipped,
                detail: detail.and_then(|detail| safe_detail(Some(detail))),
                issues,
            });
            rows.truncate(LIMIT);
            state.revision += 1;
            state.history.clone()
        };
        let data = serde_json::to_string(&history).expect("serializable scheduled task history");
        if crate::config::save(&self.path, &data).is_err() {
            eprintln!("scheduled task history could not be written");
        }
    }

    pub(super) fn metadata(&self) -> Value {
        json!({"tab":"scheduled-tasks","available":true,"paused":false,"filter":"","limit":LIMIT,"line_count":TASKS.len()})
    }

    pub fn view(&self, known_revision: &Value) -> Value {
        let state = self.state.lock().unwrap();
        let revision = state.revision;
        let changed = known_revision != revision;
        let log = if changed {
            let records: Vec<_> = TASKS
                .iter()
                .map(|task| {
                    let plan = state.plans.get(task);
                    let started = state.running.get(task);
                    let deadline = plan.and_then(|plan| plan.deadline).filter(|_| started.is_none());
                    let history = state.history.get(task);
                    let planned_state = if plan.is_some_and(|plan| plan.blocked) {
                        "blocked"
                    } else if deadline.is_some() {
                        "waiting"
                    } else {
                        "idle"
                    };
                    json!({
                        "id":task,
                        "state":if started.is_some() { "running" } else { planned_state },
                        "interval_seconds":plan.and_then(|plan| plan.interval).map(|d| d.as_secs_f64()),
                        "next_run_at":deadline.map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, false)),
                        "running_since":started.cloned(),
                        "history":history.map_or_else(|| json!([]), |rows| json!(rows)),
                    })
                })
                .collect();
            let mut log = self.metadata();
            log["records"] = Value::Array(records);
            log
        } else {
            Value::Null
        };
        json!({"revision":revision,"changed":changed,"log":log})
    }
}

fn issue_identity(detail: &Value) -> Option<String> {
    detail.as_object()?;
    serde_json::to_string(&sorted_keys(detail)).ok()
}

fn sorted_keys(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut keys = object.keys().collect::<Vec<_>>();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), sorted_keys(&object[key])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_keys).collect()),
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_is_bounded_and_restored_in_reverse_order() {
        let root = tempfile::tempdir().unwrap();
        let task = TaskId::ImageContextCleanup;
        let scheduled = Scheduled::open(root.path());
        let interval = Duration::from_secs(60);
        let due = Instant::now() + interval;
        scheduled.plan(task, Some(interval), Some(due));
        let planned = scheduled.view(&Value::Null);
        scheduled.plan(task, Some(interval), Some(due));
        assert_eq!(scheduled.view(&planned["revision"])["changed"], false);
        for i in 0..LIMIT + 3 {
            scheduled.begin(task);
            if i == 0 {
                let v = scheduled.view(&Value::Null);
                let row = &v["log"]["records"][6];
                assert_eq!(row["state"], "running");
                assert!(row["next_run_at"].is_null());
                assert!(row["running_since"].is_string());
            }
            scheduled.finish(task, Outcome::Succeeded, json!({"removed":i}));
        }
        let restored = Scheduled::open(root.path());
        let view = restored.view(&Value::Null);
        let history = view["log"]["records"][6]["history"].as_array().unwrap();
        assert_eq!(history.len(), LIMIT);
        assert_eq!(history[0]["detail"]["removed"], LIMIT + 2);
        assert_eq!(history[LIMIT - 1]["detail"]["removed"], 3);
    }

    #[test]
    fn old_failures_keep_their_duration_without_inventing_detail() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("scheduled-task-history.json"),
            serde_json::to_vec(&json!({
                "image-context-cleanup": [{
                    "started_at": "2026-01-01T00:00:00.000+00:00",
                    "finished_at": "2026-01-01T00:00:00.125+00:00",
                    "outcome": "failed",
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let restored = Scheduled::open(root.path());
        let view = restored.view(&Value::Null);
        let row = &view["log"]["records"][6];
        let run = &row["history"][0];
        assert_eq!(run["duration_ms"], 125);
        assert_eq!(run["outcome"], "failed");
        assert!(run.get("detail").is_none());
        assert!(run.get("issues").is_none());
        assert_eq!(row["state"], "idle");
        assert!(row["next_run_at"].is_null());
    }

    #[test]
    fn blocked_plan_keeps_its_interval_without_a_deadline() {
        let root = tempfile::tempdir().unwrap();
        let scheduled = Scheduled::open(root.path());
        let interval = Duration::from_secs(1800);
        scheduled.plan_blocked(TaskId::WebdavSync, interval);
        let planned = scheduled.view(&Value::Null);
        let row = &planned["log"]["records"][4];
        assert_eq!(row["state"], "blocked");
        assert_eq!(row["interval_seconds"], 1800.0);
        assert!(row["next_run_at"].is_null());
        assert_eq!(
            scheduled.view(&planned["revision"])["changed"],
            Value::Bool(false)
        );
        scheduled.plan(TaskId::WebdavSync, None, None);
        let unblocked = scheduled.view(&planned["revision"]);
        assert_eq!(unblocked["log"]["records"][4]["state"], "idle");
    }

    #[test]
    fn invalid_rows_are_skipped_and_saved_details_are_filtered_and_redacted() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("scheduled-task-history.json"),
            serde_json::to_vec(&json!({
                "image-context-cleanup": [
                    "not-an-object",
                    {
                        "started_at": "2026-01-01T00:00:00+00:00",
                        "finished_at": "2026-01-01T00:00:00.100+00:00",
                        "outcome": "unknown",
                    },
                    {
                        "started_at": "2026-01-01T00:00:00+00:00",
                        "finished_at": "2026-01-01T00:00:00.125+00:00",
                        "outcome": "failed",
                        "succeeded": -1,
                        "failed": 2,
                        "skipped": true,
                        "detail": {
                            "phase": "sweep",
                            "message": "token=fixture-only-token",
                            "float": 1.5,
                            "nested": {"hidden": true},
                        },
                        "issues": [
                            {"account_id":"one","message":"token=fixture-only-token"},
                            {"phase":"second"},
                            "ignored"
                        ],
                    }
                ],
                "unknown-task": [{
                    "started_at": "2026-01-01T00:00:00+00:00",
                    "finished_at": "2026-01-01T00:00:00.125+00:00",
                    "outcome": "failed",
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let restored = Scheduled::open(root.path());
        let view = restored.view(&Value::Null);
        let history = view["log"]["records"][6]["history"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        let run = &history[0];
        assert_eq!(run["duration_ms"], 125);
        assert_eq!(run["failed"], 2);
        assert!(run.get("succeeded").is_none());
        assert!(run.get("skipped").is_none());
        assert_eq!(run["detail"]["phase"], "sweep");
        assert_eq!(run["detail"]["message"], "token=configured");
        assert!(run["detail"].get("float").is_none());
        assert!(run["detail"].get("nested").is_none());
        assert_eq!(run["issues"].as_array().unwrap().len(), 2);
        assert_eq!(run["issues"][0]["message"], "token=configured");
    }

    #[test]
    fn finish_batch_summarizes_counts_and_dedupes_identical_issues() {
        let root = tempfile::tempdir().unwrap();
        let scheduled = Scheduled::open(root.path());
        let task = TaskId::RelayGroups;
        scheduled.begin(task);
        scheduled.finish_batch(
            task,
            [
                TaskResult::failed(json!({
                    "phase": "read_groups",
                    "message": "Relay is unavailable"
                })),
                TaskResult::succeeded(),
                TaskResult::failed(json!({
                    "message": "Relay is unavailable",
                    "phase": "read_groups"
                })),
                TaskResult::skipped(),
                TaskResult {
                    outcome: Outcome::Partial,
                    detail: Some(json!({
                        "phase": "apply_groups",
                        "pending_operations": 1
                    })),
                },
            ],
        );

        let restored = Scheduled::open(root.path());
        let view = restored.view(&Value::Null);
        let run = &view["log"]["records"][1]["history"][0];
        assert_eq!(run["outcome"], "partial");
        assert_eq!(run["succeeded"], 1);
        assert_eq!(run["failed"], 3);
        assert_eq!(run["skipped"], 1);
        assert!(run.get("detail").is_none());
        assert_eq!(
            run["issues"],
            json!([
                {
                    "phase": "read_groups",
                    "message": "Relay is unavailable",
                    "accounts": 2
                },
                {
                    "phase": "apply_groups",
                    "pending_operations": 1,
                    "accounts": 1
                }
            ])
        );
    }

    #[test]
    fn finish_batch_limits_distinct_issues_and_handles_skipped_only_batches() {
        let root = tempfile::tempdir().unwrap();
        let scheduled = Scheduled::open(root.path());
        let task = TaskId::RelayNegativeBalance;

        scheduled.begin(task);
        scheduled.finish_batch(
            task,
            (0..10).map(|index| TaskResult::failed(json!({"message": format!("failure-{index}")}))),
        );
        let view = scheduled.view(&Value::Null);
        let run = &view["log"]["records"][2]["history"][0];
        assert_eq!(run["outcome"], "failed");
        assert_eq!(run["succeeded"], 0);
        assert_eq!(run["failed"], 10);
        assert_eq!(run["skipped"], 0);
        assert_eq!(run["issues"].as_array().unwrap().len(), 8);
        assert_eq!(run["issues"][0]["message"], "failure-0");
        assert_eq!(run["issues"][7]["accounts"], 1);

        scheduled.begin(task);
        scheduled.finish_batch(
            task,
            [
                TaskResult::skipped(),
                TaskResult::skipped(),
                TaskResult::succeeded(),
            ],
        );
        let view = scheduled.view(&Value::Null);
        let run = &view["log"]["records"][2]["history"][0];
        assert_eq!(run["outcome"], "partial");
        assert_eq!(run["succeeded"], 1);
        assert_eq!(run["failed"], 0);
        assert_eq!(run["skipped"], 2);
        assert!(run.get("issues").is_none());

        scheduled.begin(task);
        scheduled.finish_batch(task, std::iter::empty());
        let view = scheduled.view(&Value::Null);
        let run = &view["log"]["records"][2]["history"][0];
        assert_eq!(run["outcome"], "skipped");
        assert_eq!(run["succeeded"], 0);
        assert_eq!(run["failed"], 0);
        assert_eq!(run["skipped"], 0);
        assert!(run.get("detail").is_none());
        assert!(run.get("issues").is_none());
    }

    #[test]
    fn finish_with_issues_redacts_without_inventing_detail() {
        let root = tempfile::tempdir().unwrap();
        let scheduled = Scheduled::open(root.path());
        let task = TaskId::ClientModelSync;
        scheduled.begin(task);
        scheduled.finish_with_issues(
            task,
            Outcome::Failed,
            vec![json!({
                "phase": "refresh_client_models",
                "message": "token=fixture-only-token",
                "float": 1.5
            })],
        );
        let view = scheduled.view(&Value::Null);
        let run = &view["log"]["records"][5]["history"][0];
        assert_eq!(run["outcome"], "failed");
        assert!(run.get("detail").is_none());
        assert_eq!(run["issues"][0]["phase"], "refresh_client_models");
        assert_eq!(run["issues"][0]["message"], "token=configured");
        assert!(run["issues"][0].get("float").is_none());
    }
}
