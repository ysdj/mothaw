//! Installation-local, user-reviewed checks. Only the authenticated handler
//! writes definitions; drafting a check compiles it without evaluating it.

use crate::{Shared, runtime_store};
use rhai::{Dynamic, Engine, OptimizationLevel, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::HashSet, path::Path, sync::Arc, time::Duration};

const DOCUMENT: &str = "chat-tasks.json";
const MAX_TASKS: usize = 32;
const MAX_SCRIPT: usize = 4096;
const MAX_RESULT: usize = 1024;
const INVALID: &str = "Invalid task parameters.";
const CONFLICT: &str = "This task changed or was deleted. Refresh the task list.";
const STORAGE: &str = "Task storage is unavailable.";
type TaskResult<T> = Result<T, &'static str>;

pub(super) fn error(message: &'static str) -> super::ChatError {
    use axum::http::StatusCode;
    let (status, code) = match message {
        STORAGE => (StatusCode::SERVICE_UNAVAILABLE, "task_storage_unavailable"),
        CONFLICT => (StatusCode::CONFLICT, "task_revision_conflict"),
        _ => (StatusCode::BAD_REQUEST, "invalid_task"),
    };
    super::ChatError(status, code, message)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    title: String,
    interval_minutes: u64,
    script: String,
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

#[derive(Default)]
struct Inputs {
    gateway_state: &'static str,
    route_count: i64,
    models: Arc<HashSet<String>>,
}

impl Inputs {
    fn snapshot(app: &Shared) -> Self {
        let mut route_count = 0;
        let models = super::chat_choices(&app.current())
            .map(|choice| {
                route_count += choice.deployments.len() as i64;
                choice.id.to_owned()
            })
            .collect();
        Self {
            gateway_state: super::gateway_state(app),
            route_count,
            models: Arc::new(models),
        }
    }

    fn scope(&self) -> Scope<'static> {
        let mut scope = Scope::new();
        scope.push_constant("gateway_state", self.gateway_state);
        scope.push_constant("route_count", self.route_count);
        scope.push_constant("model_count", self.models.len() as i64);
        scope
    }
}

fn engine() -> Engine {
    // Raw has no standard packages, filesystem resolver, print or debug sink.
    // Also remove language built-ins that can execute code or construct calls.
    let mut engine = Engine::new_raw();
    engine
        .set_optimization_level(OptimizationLevel::None)
        .set_strict_variables(true)
        .set_allow_shadowing(false)
        .set_allow_anonymous_fn(false)
        .set_max_operations(2000)
        .set_max_call_levels(4)
        .set_max_expr_depths(16, 8)
        .set_max_variables(24)
        .set_max_string_size(MAX_RESULT)
        .set_max_array_size(8)
        .set_max_map_size(8);
    for symbol in [
        "import",
        "export",
        "::",
        "eval",
        "print",
        "debug",
        "fn",
        "Fn",
        "call",
        "curry",
        "is_def_fn",
        "is_def_var",
        "is_shared",
        "type_of",
        "[",
        "#{",
    ] {
        engine.disable_symbol(symbol);
    }
    engine
}

fn parse_draft(value: &Value) -> TaskResult<Draft> {
    if !value.is_object() {
        return Err(INVALID);
    }
    let draft = Draft::deserialize(value).map_err(|_| INVALID)?;
    if draft.script.len() > MAX_SCRIPT || draft.script.trim().is_empty() {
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

fn compile(engine: &Engine, scope: &Scope, script: &str) -> TaskResult<rhai::AST> {
    if script.len() > MAX_SCRIPT {
        return Err(INVALID);
    }
    engine
        .compile_with_scope(scope, script)
        .map_err(|_| "Invalid or unsupported check script.")
}

pub(super) fn validate_draft(value: &Value) -> TaskResult<()> {
    let draft = task_definition(value)?;
    compile(&engine(), &Inputs::default().scope(), &draft.script).map(|_| ())
}

fn run(script: &str, inputs: &Inputs) -> TaskResult<String> {
    let mut engine = engine();
    let models = inputs.models.clone();
    engine.register_fn("has_model", move |name: &str| models.contains(name));
    let mut scope = inputs.scope();
    let ast = compile(&engine, &scope, script)?;
    let result = engine
        .eval_ast_with_scope::<Dynamic>(&mut scope, &ast)
        .map_err(|_| "Check failed or exceeded its execution limits.")?;
    if let Ok(n) = result.as_int() {
        return Ok(n.to_string());
    }
    if let Ok(b) = result.as_bool() {
        return Ok(b.to_string());
    }
    if let Ok(n) = result.as_float()
        && n.is_finite()
    {
        return Ok(n.to_string());
    }
    result
        .into_string()
        .ok()
        .filter(|text| text.len() <= MAX_RESULT)
        .ok_or("Return a short string, finite number or boolean.")
}

fn rows(document: &Map<String, Value>) -> TaskResult<Vec<Task>> {
    match document.get("tasks") {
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
    tasks
        .iter()
        .position(|t| t.id == id && t.revision == revision)
        .ok_or(CONFLICT)
}

fn request(
    path: &Path,
    params: &Value,
    now: u64,
    inputs: impl FnOnce() -> Inputs,
) -> TaskResult<Value> {
    let tasks = match params["action"].as_str() {
        Some("list") => {
            super::fields(params, &["action"]).map_err(|_| INVALID)?;
            read(path)?
        }
        Some("preview") => {
            super::fields(params, &["action", "draft"]).map_err(|_| INVALID)?;
            let draft = parse_draft(&params["draft"])?;
            let result = run(&draft.script, &inputs())?;
            return Ok(json!({"ok":true, "result":result}));
        }
        Some("save") => {
            super::fields(params, &["action", "draft", "enabled", "id", "revision"])
                .map_err(|_| INVALID)?;
            let enabled = params["enabled"].as_bool().ok_or(INVALID)?;
            let draft = task_definition(&params["draft"])?;
            compile(&engine(), &Inputs::default().scope(), &draft.script)?;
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
                    if task.draft.script != draft.script {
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

pub(super) async fn handle(app: &Shared, params: &Value) -> TaskResult<Value> {
    let app = app.clone();
    let params = params.clone();
    tokio::task::spawn_blocking(move || {
        request(&app.runtime.join(DOCUMENT), &params, now(), || {
            Inputs::snapshot(&app)
        })
    })
    .await
    .map_err(|_| STORAGE)?
}

fn tick(path: &Path, now: u64, inputs: impl FnOnce() -> Inputs) -> TaskResult<()> {
    let mut due = read(path)?;
    due.retain(|task| task.enabled && task.next_run_at.is_some_and(|at| at <= now));
    if due.is_empty() {
        return Ok(());
    }
    // No database transaction or config lock during snapshotting or evaluation.
    let inputs = inputs();
    for task in &mut due {
        task.last_result = Some(run(&task.draft.script, &inputs).unwrap_or_else(str::to_owned));
    }
    update(path, |tasks| {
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
                task.next_run_at = Some(now + (period - elapsed % period));
            }
        }
        Ok(())
    })?;
    Ok(())
}

pub(crate) async fn scheduler(app: Shared) {
    let weak = Arc::downgrade(&app);
    drop(app);
    let mut failed = false;
    while let Some(app) = weak.upgrade() {
        let result = tokio::task::spawn_blocking(move || {
            tick(&app.runtime.join(DOCUMENT), now(), || {
                Inputs::snapshot(&app)
            })
        })
        .await;
        let unavailable = !matches!(result, Ok(Ok(())));
        if unavailable && !failed {
            eprintln!("Local scheduled checks unavailable; retrying in 30 seconds.");
        }
        failed = unavailable;
        tokio::time::sleep(Duration::from_secs(if failed { 30 } else { 5 })).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(script: &str) -> Value {
        json!({"title":"Availability", "interval_minutes":1, "script":script})
    }

    fn inputs() -> Inputs {
        Inputs {
            gateway_state: "running",
            route_count: 3,
            models: Arc::new(HashSet::from(["Public".into(), "A[1m]".into()])),
        }
    }

    #[test]
    fn strict_draft_compiles_without_running() {
        assert!(validate_draft(&json!(["title", 1, "true"])).is_err());
        assert!(validate_draft(&check("1 / 0")).is_ok());
        assert!(validate_draft(&check("if {")).is_err());
        let mut valid = check("gateway_state");
        valid["interval_minutes"] = json!(10080);
        assert!(validate_draft(&valid).is_ok());
        for (key, value) in [
            ("title", json!("  ")),
            ("title", json!("x\ny")),
            ("interval_minutes", json!(0)),
            ("interval_minutes", json!(1.0)),
            ("interval_minutes", json!(10081)),
            ("script", json!(" ")),
            ("script", json!("x".repeat(MAX_SCRIPT + 1))),
            ("enabled", json!(true)),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = value;
            assert!(validate_draft(&invalid).is_err());
        }
    }

    #[test]
    fn public_data_only_and_scalar_results() {
        let data = inputs();
        let script = r#"if gateway_state == "running" && has_model("Public") && !has_model("public") && has_model("A[1m]") { "ok" } else { "missing" }"#;
        assert!(validate_draft(&check(script)).is_ok());
        assert_eq!(run(script, &data).unwrap(), "ok");
        assert_eq!(run("route_count - model_count", &data).unwrap(), "1");
        assert_eq!(run("model_count > 0", &data).unwrap(), "true");
        assert_eq!(run("1.5", &data).unwrap(), "1.5");
        assert!(run("()", &data).is_err());
        assert!(run("gateway_state = 1", &data).is_err());
    }

    #[test]
    fn restricted_calls_and_execution_limits() {
        for script in [
            r#"import "unused" as module; 1"#,
            r#"eval("42")"#,
            r#"Fn("eval").call("42")"#,
            r#"print("unused"); true"#,
            r#"debug("unused"); true"#,
            r#"read_file("unused")"#,
            r#"shell("unused")"#,
            r#"http_get("unused")"#,
            "fn f() { f() } f()",
            "loop {}",
            r#"let x = "0123456789"; loop { x += x; }"#,
        ] {
            assert!(run(script, &inputs()).is_err());
        }
        assert!(validate_draft(&check(&format!("{}1{}", "(".repeat(32), ")".repeat(32)))).is_err());
        assert!(run(&format!("\"{}\"", "x".repeat(MAX_RESULT + 1)), &inputs()).is_err());
    }

    #[test]
    fn preview_checks_script_without_requiring_a_saveable_definition() {
        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join(DOCUMENT);
        let draft = json!({"title":"", "interval_minutes":0, "script":"gateway_state"});
        let preview = json!({"action":"preview", "draft":draft});
        assert_eq!(
            request(path, &preview, 100, inputs).unwrap(),
            json!({"ok":true, "result":"running"})
        );
        for (key, value) in [
            ("script", json!("  ")),
            ("script", json!("x".repeat(MAX_SCRIPT + 1))),
            ("title", Value::Null),
            ("other", json!(true)),
        ] {
            let mut invalid = draft.clone();
            invalid[key] = value;
            let preview = json!({"action":"preview", "draft":invalid});
            assert_eq!(
                request(path, &preview, 100, || panic!("invalid draft")),
                Err(INVALID)
            );
        }
        for (title, minutes) in [("", 60), ("valid", 0), ("valid", 10081)] {
            let draft =
                json!({"title":title, "interval_minutes":minutes, "script":"gateway_state"});
            assert_eq!(validate_draft(&draft), Err(INVALID));
            for enabled in [false, true] {
                let save = json!({"action":"save", "draft":draft, "enabled":enabled});
                assert_eq!(request(path, &save, 100, inputs), Err(INVALID));
            }
        }
        assert!(!runtime_store::has_document(path).unwrap());
    }

    #[test]
    fn preview_never_writes_and_save_rejects_ambiguous_requests() {
        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join(DOCUMENT);
        let draft = check("model_count");
        let preview = json!({"action":"preview", "draft":draft});
        assert_eq!(
            request(path, &preview, 100, inputs).unwrap(),
            json!({"ok":true,"result":"2"})
        );
        assert!(!runtime_store::has_document(path).unwrap());
        let save = json!({"action":"save", "draft":draft, "enabled":true});
        let saved = request(path, &save, 100, inputs).unwrap();
        assert_eq!(saved["tasks"][0]["next_run_at"], 160);
        assert!(request(path, &save, 101, inputs).is_err());
        for key in ["id", "revision", "other"] {
            let mut invalid = save.clone();
            invalid[key] = Value::Null;
            assert!(request(path, &invalid, 101, inputs).is_err());
        }
        assert!(request(path, &json!({"action":"save", "draft":draft}), 101, inputs).is_err());
        assert_eq!(read(path).unwrap().len(), 1);
    }

    #[test]
    fn count_limit_and_failed_checks_do_not_block_other_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join(DOCUMENT);
        let mut save = json!({"action":"save", "draft":check("1 / 0"), "enabled":true});
        request(path, &save, 100, inputs).unwrap();
        save["draft"]["script"] = json!("true");
        for i in 1..MAX_TASKS {
            save["draft"]["title"] = json!(format!("Check {i}"));
            request(path, &save, 100, inputs).unwrap();
        }
        save["draft"]["title"] = json!("Too many");
        assert!(request(path, &save, 100, inputs).is_err());
        tick(path, 160, inputs).unwrap();
        let tasks = read(path).unwrap();
        assert_eq!(tasks.len(), MAX_TASKS);
        assert!(tasks.iter().all(|t| t.next_run_at == Some(220)));
        assert_eq!(
            tasks[0].last_result.as_deref(),
            Some("Check failed or exceeded its execution limits.")
        );
        assert_eq!(tasks[1].last_result.as_deref(), Some("true"));
    }

    #[test]
    fn restart_coalesces_missed_intervals_and_persists_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join(DOCUMENT);
        let save = json!({"action":"save", "draft":check("route_count"), "enabled":true});
        request(path, &save, 100, inputs).unwrap();
        tick(path, 159, || panic!("not due")).unwrap();
        // A different thread gets a new connection and no in-memory state.
        std::thread::scope(|s| s.spawn(|| tick(path, 345, inputs)).join().unwrap().unwrap());
        tick(path, 345, || panic!("did not skip missed intervals")).unwrap();
        let list = request(path, &json!({"action":"list"}), 345, inputs).unwrap();
        let task = &list["tasks"][0];
        assert_eq!(task["revision"], 1);
        assert_eq!(task["last_run_at"], 345);
        assert_eq!(task["last_result"], "3");
        assert_eq!(task["next_run_at"], 400);
        assert_eq!(task["script"], "route_count");
        assert!(!path.exists());
    }

    #[test]
    fn edits_and_deletes_win_over_a_late_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join(DOCUMENT);
        let save = json!({"action":"save", "draft":check("1"), "enabled":true});
        let saved = request(path, &save, 100, inputs).unwrap();
        let id = &saved["tasks"][0]["id"];
        let mut edit =
            json!({"action":"save", "draft":check("2"), "enabled":false, "id":id, "revision":1});
        tick(path, 160, || {
            request(path, &edit, 160, inputs).unwrap();
            inputs()
        })
        .unwrap();
        let task = read(path).unwrap().remove(0);
        assert_eq!(task.revision, 2);
        assert!(task.next_run_at.is_none() && task.last_result.is_none());
        tick(path, 500, || panic!("disabled")).unwrap();
        assert_eq!(request(path, &edit, 500, inputs).unwrap_err(), CONFLICT);
        let mut delete = json!({"action":"delete", "id":id, "revision":1});
        assert_eq!(request(path, &delete, 500, inputs).unwrap_err(), CONFLICT);
        edit["revision"] = json!(2);
        edit["enabled"] = json!(true);
        request(path, &edit, 500, inputs).unwrap();
        delete["revision"] = json!(3);
        tick(path, 560, || {
            request(path, &delete, 560, inputs).unwrap();
            inputs()
        })
        .unwrap();
        assert!(read(path).unwrap().is_empty());
    }
}
