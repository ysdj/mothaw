//! Only the immutable deployment file supplies executables. Runtime storage holds state by ID.
use super::{CONFLICT, INVALID, MAX_TASKS, STORAGE, Shared, TaskResult, now, runtime_store};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{process::Command, sync::Notify};

pub(super) const PREFIX: &str = "host:";
pub(super) const STANDBY: &str = "Host tasks are read-only in standby.";
const DOCUMENT: &str = "chat-host-tasks.json";
const TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    tasks: Vec<Job>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    id: String,
    title: String,
    interval_minutes: u64,
    executable: PathBuf,
    #[serde(skip)]
    wake: Notify,
}

fn load(path: &Path) -> TaskResult<Vec<Job>> {
    if !path.is_absolute()
        || !path.is_file()
        || fs::metadata(path).map_err(|_| INVALID)?.len() > 131072
    {
        return Err(INVALID);
    }
    let Config { mut tasks } =
        serde_json::from_slice(&fs::read(path).map_err(|_| INVALID)?).map_err(|_| INVALID)?;
    if tasks.len() > MAX_TASKS {
        return Err(INVALID);
    }
    let mut ids = HashSet::new();
    for job in &mut tasks {
        if job.id.is_empty()
            || job.id.len() > 64 - PREFIX.len()
            || !job
                .id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            || !ids.insert(job.id.clone())
            || !super::super::valid_label(&job.title, 160)
            || !(1..=10080).contains(&job.interval_minutes)
            || !job.executable.is_absolute()
            || job
                .executable
                .to_string_lossy()
                .chars()
                .any(char::is_control)
        {
            return Err(INVALID);
        }
        job.id.insert_str(0, PREFIX);
    }
    Ok(tasks)
}

pub(super) struct Runtime {
    jobs: Vec<Job>,
    pub(super) standby: bool,
    instance: String,
}

pub(super) fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| Runtime {
        jobs: env::var_os("YOUNG_ROUTER_HOST_TASKS_FILE").map_or_else(Vec::new, |path| {
            load(Path::new(&path)).unwrap_or_else(|_| {
                eprintln!("Invalid or unreadable host tasks file; host jobs disabled.");
                Vec::new()
            })
        }),
        standby: env::var("YOUNG_ROUTER_STANDBY").as_deref() == Ok("1"),
        instance: uuid::Uuid::new_v4().to_string(),
    })
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Success,
    Failure,
    Timeout,
    SpawnError,
    WaitError,
    Interrupted,
}

#[derive(Serialize, Deserialize)]
struct State {
    revision: u64,
    enabled: bool,
    next_run_at: Option<u64>,
    queued: bool,
    owner: Option<String>,
    last_run_at: Option<u64>,
    last_outcome: Option<Outcome>,
    last_exit_code: Option<i32>,
}

impl Job {
    fn next(&self, at: u64) -> u64 {
        let period = self.interval_minutes * 60;
        at - at % period + period
    }

    fn state(&self, doc: &Map<String, Value>, at: u64) -> TaskResult<State> {
        let Some(value) = doc.get(&self.id) else {
            return Ok(State {
                revision: 1,
                enabled: true,
                next_run_at: Some(self.next(at)),
                queued: true,
                owner: None,
                last_run_at: None,
                last_outcome: None,
                last_exit_code: None,
            });
        };
        let mut state = State::deserialize(value).map_err(|_| STORAGE)?;
        if state
            .owner
            .as_ref()
            .is_some_and(|o| o != &runtime().instance)
        {
            state.owner = None;
            state.last_outcome = Some(Outcome::Interrupted);
            state.last_exit_code = None;
            state.queued = state.enabled;
        }
        Ok(state)
    }
}

impl State {
    fn due(&self, at: u64) -> bool {
        self.owner.is_none()
            && (self.queued || (self.enabled && self.next_run_at.is_some_and(|t| t <= at)))
    }

    fn row(&self, job: &Job) -> Value {
        let result = self.last_outcome.map(|outcome| match outcome {
            Outcome::Success => "Succeeded (exit 0).".into(),
            Outcome::Failure => self.last_exit_code.map_or_else(
                || "Process terminated.".into(),
                |n| format!("Failed (exit {n})."),
            ),
            Outcome::Timeout => "Timed out after 300 seconds.".into(),
            Outcome::SpawnError => "Could not start host job.".into(),
            Outcome::WaitError => "Could not read process status.".into(),
            Outcome::Interrupted => "Interrupted by restart.".into(),
        });
        json!({"kind":"host", "id":job.id, "title":job.title, "revision":self.revision,
            "enabled":self.enabled, "interval_minutes":job.interval_minutes,
            "queued":self.queued, "running":self.owner.is_some(), "next_run_at":self.next_run_at,
            "last_run_at":self.last_run_at, "last_result":result, "last_outcome":self.last_outcome,
            "last_exit_code":self.last_exit_code})
    }
}

impl Runtime {
    fn rows(&self, doc: &Map<String, Value>, at: u64) -> TaskResult<Vec<Value>> {
        self.jobs
            .iter()
            .map(|job| Ok(job.state(doc, at)?.row(job)))
            .collect()
    }

    pub(super) fn list(&self, root: &Path, at: u64) -> TaskResult<Vec<Value>> {
        if self.jobs.is_empty() {
            return Ok(vec![]);
        }
        let doc = runtime_store::read_document(&root.join(DOCUMENT)).map_err(|_| STORAGE)?;
        self.rows(&doc, at)
    }

    pub(super) fn request(&self, root: &Path, params: &Value, at: u64) -> TaskResult<Vec<Value>> {
        if self.standby {
            return Err(STANDBY);
        }
        let enabled = match params["action"].as_str() {
            Some("set_enabled") => {
                super::super::fields(params, &["action", "id", "revision", "enabled"])
                    .map_err(|_| INVALID)?;
                Some(params["enabled"].as_bool().ok_or(INVALID)?)
            }
            Some("run_now") => {
                super::super::fields(params, &["action", "id", "revision"]).map_err(|_| INVALID)?;
                None
            }
            _ => return Err(INVALID),
        };
        let id = super::super::text(&params["id"], 64).ok_or(INVALID)?;
        let revision = params["revision"].as_u64().ok_or(INVALID)?;
        let job = self.jobs.iter().find(|j| j.id == id).ok_or(CONFLICT)?;
        let rows = runtime_store::update_document(&root.join(DOCUMENT), |doc| {
            let mut state = job.state(doc, at)?;
            if state.revision != revision {
                return Err(CONFLICT);
            }
            if let Some(enabled) = enabled {
                state.revision = revision.checked_add(1).ok_or(STORAGE)?;
                state.enabled = enabled;
                state.next_run_at = enabled.then(|| job.next(at));
                if !enabled {
                    state.queued = false;
                }
            } else {
                state.queued = true;
            }
            doc.insert(id.into(), json!(state));
            self.rows(doc, at)
        })
        .map_err(|_| STORAGE)??;
        job.wake.notify_one();
        Ok(rows)
    }
}

async fn execute(path: &Path, timeout: Duration) -> (Outcome, Option<i32>) {
    let Ok(mut child) = Command::new(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return (Outcome::SpawnError, None);
    };
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) if status.success() => (Outcome::Success, status.code()),
        Ok(Ok(status)) => (Outcome::Failure, status.code()),
        Ok(Err(_)) => (Outcome::WaitError, None),
        Err(_) => {
            let _ = child.kill().await;
            (Outcome::Timeout, None)
        }
    }
}

async fn ready(app: &Shared, gateway_ip: std::net::IpAddr, http: &reqwest::Client) -> bool {
    if app.service.owned_state(app) != "running" {
        return false;
    }
    let port = app.service.port();
    let ip = if gateway_ip.is_loopback() {
        gateway_ip
    } else {
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    };
    let address = std::net::SocketAddr::new(ip, port);
    let url = format!("http://{address}/health/readiness");
    let Ok(response) = http.get(url).send().await else {
        return false;
    };
    response.status().is_success()
        && response
            .json::<Value>()
            .await
            .is_ok_and(|v| v["status"] == "healthy")
        && app.service.owned_state(app) == "running"
        && app.service.port() == port
}

async fn tick(
    job: &'static Job,
    app: &Shared,
    gateway_ip: std::net::IpAddr,
    http: &reqwest::Client,
) -> TaskResult<()> {
    let path = app.runtime.join(DOCUMENT);
    let due = tokio::task::spawn_blocking(move || {
        let doc = runtime_store::read_document(&path).map_err(|_| STORAGE)?;
        let at = now();
        TaskResult::Ok(job.state(&doc, at)?.due(at))
    })
    .await
    .map_err(|_| STORAGE)??;
    if !due || !ready(app, gateway_ip, http).await {
        return Ok(());
    }
    let path = app.runtime.join(DOCUMENT);
    let claimed = tokio::task::spawn_blocking(move || {
        runtime_store::update_document(&path, |doc| {
            let at = now();
            let mut state = job.state(doc, at)?;
            if !state.due(at) {
                return TaskResult::Ok(false);
            }
            state.queued = false;
            state.owner = Some(runtime().instance.clone());
            state.next_run_at = state.enabled.then(|| job.next(at));
            doc.insert(job.id.clone(), json!(state));
            Ok(true)
        })
        .map_err(|_| STORAGE)?
    })
    .await
    .map_err(|_| STORAGE)??;
    if !claimed {
        return Ok(());
    }
    let (outcome, code) = execute(&job.executable, TIMEOUT).await;
    loop {
        let path = app.runtime.join(DOCUMENT);
        let result: TaskResult<()> = tokio::task::spawn_blocking(move || {
            runtime_store::update_document(&path, |doc| {
                let at = now();
                let mut state = job.state(doc, at)?;
                state.owner = None;
                state.last_run_at = Some(at);
                state.last_outcome = Some(outcome);
                state.last_exit_code = code;
                state.next_run_at = state.enabled.then(|| job.next(at));
                doc.insert(job.id.clone(), json!(state));
                Ok(())
            })
            .map_err(|_| STORAGE)?
        })
        .await
        .map_err(|_| STORAGE)?;
        if result.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub(super) async fn scheduler(app: Shared, gateway_ip: std::net::IpAddr) {
    let Ok(hosts) = tokio::task::spawn_blocking(runtime).await else {
        return;
    };
    if hosts.standby || hosts.jobs.is_empty() {
        return;
    }
    let Ok(http) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return;
    };
    let weak = Arc::downgrade(&app);
    drop(app);
    futures_util::future::join_all(hosts.jobs.iter().map(|job| async {
        let mut failed = false;
        while let Some(app) = weak.upgrade() {
            let unavailable = tick(job, &app, gateway_ip, &http).await.is_err();
            drop(app);
            if unavailable && !failed {
                eprintln!("Host task storage unavailable.");
            }
            failed = unavailable;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                _ = job.wake.notified() => {},
            }
        }
    }))
    .await;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn definitions_are_absolute_namespaced_and_epoch_aligned() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("job");
        fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let config = dir.path().join("tasks.json");
        fs::write(&config, json!({"tasks":[{"id":"lv-media-sync","title":"Media sync","interval_minutes":60,"executable":executable}]}).to_string()).unwrap();
        let jobs = load(&config).unwrap();
        assert_eq!(jobs[0].id, "host:lv-media-sync");
        assert_eq!(jobs[0].next(3_601), 7_200);
        assert_eq!(jobs[0].next(3_600), 7_200);
        fs::write(&config, r#"{"tasks":[{"id":"../escape","title":"Bad","interval_minutes":1,"executable":"/bin/true"}]}"#).unwrap();
        assert!(load(&config).is_err());
    }

    #[tokio::test]
    async fn executable_python_wrapper_runs_via_its_shebang() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("job-result.txt");
        let executable = dir.path().join("run-media-sync");
        fs::write(
            &executable,
            format!("#!/usr/bin/python3\nfrom pathlib import Path\nPath({:?}).write_text('provider sync ran')\n", output.display().to_string()),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            execute(&executable, TIMEOUT).await,
            (Outcome::Success, Some(0))
        ));
        assert_eq!(fs::read_to_string(output).unwrap(), "provider sync ran");
    }

    #[tokio::test]
    async fn process_status_is_machine_readable_and_output_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("job");
        fs::write(&executable, "#!/bin/sh\nprintf private-output\nexit 7\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            execute(&executable, Duration::from_secs(3)).await,
            (Outcome::Failure, Some(7))
        ));
    }
}
