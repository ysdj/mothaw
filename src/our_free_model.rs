//! Process-local control bridge for the upstream Our Free Model runtime.
use anyhow::Context;
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    env,
    fs::File,
    path::{Path, PathBuf},
    process::Child,
    sync::Mutex,
    time::Duration,
};
use std::{
    process::{Command, Stdio},
    time::Instant,
};

pub const OPEN_CODE: &str = "our-free-model";
pub const KILO: &str = "our-free-model-kilo";
pub const PROVIDERS: &[&str] = &[OPEN_CODE, KILO];

pub struct Runtime {
    child: Mutex<Option<Child>>,
    #[cfg(windows)]
    _job: Option<std::os::windows::io::OwnedHandle>,
    client: reqwest::Client,
    base: Mutex<String>,
    gateway_base: Mutex<String>,
    token: Mutex<String>,
    settings: Mutex<Vec<(String, String)>>,
    runtime_root: PathBuf,
    staged: bool,
}

pub(crate) const AUTH_KIND: &str = "our_free_model_login";
pub(crate) const API_KEY_NAME: &str = "our-free-model-local";

pub(crate) fn provider_for_channel(channel: &str) -> Option<&'static str> {
    match channel.trim().to_ascii_lowercase().as_str() {
        "" => Some(OPEN_CODE),
        "kilo" => Some(KILO),
        _ => None,
    }
}

pub(crate) fn display_name(provider: &str) -> &'static str {
    match provider {
        KILO => "Our Free Model · Kilo",
        _ => "Our Free Model · OpenCode",
    }
}

pub(crate) fn api_base_env(provider: &str) -> &'static str {
    if provider == KILO {
        "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE"
    } else {
        "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE"
    }
}

pub(crate) fn api_key_env(provider: &str) -> &'static str {
    if provider == KILO {
        "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KILO_KEY"
    } else {
        "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KEY"
    }
}

fn runtime_settings(root: &Path) -> Vec<(String, String)> {
    let path = std::env::var_os("YOUNG_ROUTER_RUNTIME_SETTINGS_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let base = if root
                .file_name()
                .is_some_and(|name| name == ".litellm-runtime")
            {
                root.parent().unwrap_or(root)
            } else {
                root
            };
            base.join("runtime-settings.env")
        });
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut values = std::collections::BTreeMap::new();
    for line in raw.lines() {
        let line = line.trim().strip_prefix("export ").unwrap_or(line.trim());
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']);
        let mapped = match key.trim() {
            "YOUNG_ROUTER_OUR_FREE_MODEL_MAX_TOKENS" => "defaultMaxTokens",
            "YOUNG_ROUTER_OUR_FREE_MODEL_EXPOSE_REGION_MODELS" => "exposeRegionModels",
            "YOUNG_ROUTER_OUR_FREE_MODEL_REFRESH_INTERVAL_MINUTES" => "probeIntervalMinutes",
            "YOUNG_ROUTER_OUR_FREE_MODEL_PROBE_ON_REFRESH" => "standaloneProbe",
            "YOUNG_ROUTER_OUR_FREE_MODEL_SOURCE_DIR" => "sourceDir",
            _ => continue,
        };
        values.insert(mapped.to_owned(), value.to_owned());
    }
    values.into_iter().collect()
}

fn expanded_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    let Some(rest) = text.strip_prefix("~/").or((text == "~").then_some("")) else {
        return path;
    };
    let Some(home) = std::env::var_os("HOME") else {
        return path;
    };
    if rest.is_empty() {
        PathBuf::from(home)
    } else {
        PathBuf::from(home).join(rest)
    }
}

fn staged_paths(source_override: Option<&str>) -> (PathBuf, PathBuf) {
    let bundle = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let worker = std::env::var_os("YOUNG_ROUTER_OUR_FREE_MODEL_WORKER")
        .map(PathBuf::from)
        .map(expanded_path)
        .or_else(|| {
            bundle
                .as_ref()
                .map(|p| p.join("our_free_model_worker.mjs"))
                .filter(|p| p.is_file())
        })
        .or_else(|| {
            bundle
                .as_ref()
                .map(|p| p.join("../Resources/our_free_model_worker.mjs"))
                .filter(|p| p.is_file())
        })
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/our_free_model_worker.mjs")
        });
    let root = source_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .map(expanded_path)
        .or_else(|| {
            std::env::var_os("YOUNG_ROUTER_OUR_FREE_MODEL_SOURCE_DIR")
                .map(PathBuf::from)
                .map(expanded_path)
        })
        .or_else(|| {
            std::env::var_os("YOUNG_ROUTER_OUR_FREE_MODEL_DIR")
                .map(PathBuf::from)
                .map(expanded_path)
        })
        .or_else(|| {
            worker
                .parent()
                .map(|p| p.join("our-free-model"))
                .filter(|p| p.join("package.json").is_file())
        })
        .or_else(|| {
            bundle
                .as_ref()
                .map(|p| p.join("our-free-model"))
                .filter(|p| p.join("package.json").is_file())
        })
        .or_else(|| {
            bundle
                .as_ref()
                .map(|p| p.join("../Resources/our-free-model"))
                .filter(|p| p.join("package.json").is_file())
        })
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("our-free-model"));
    (root, worker)
}

fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

fn bun_path() -> String {
    if let Ok(path) = std::env::var("YOUNG_ROUTER_OUR_FREE_MODEL_BUN")
        && !path.trim().is_empty()
    {
        return path;
    }
    let bundle = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let candidates = [
        bundle.as_ref().map(|p| p.join("runtime/bin/bun")),
        bundle
            .as_ref()
            .map(|p| p.join("../Resources/runtime/bin/bun")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if executable(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    if let Some(paths) = env::var_os("PATH") {
        let name = if cfg!(windows) { "bun.exe" } else { "bun" };
        for directory in env::split_paths(&paths) {
            let candidate = directory.join(name);
            if executable(&candidate) {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    String::new()
}

fn executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return path
            .metadata()
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0);
    }
    #[cfg(not(unix))]
    true
}

fn node_path() -> Result<String> {
    if let Ok(path) = env::var("YOUNG_ROUTER_OUR_FREE_MODEL_NODE")
        && !path.trim().is_empty()
    {
        return Ok(path);
    }
    let bundle = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let name = if cfg!(windows) { "node.exe" } else { "node" };
    for candidate in [
        bundle
            .as_ref()
            .map(|path| path.join("runtime/bin").join(name)),
        bundle
            .as_ref()
            .map(|path| path.join("../Resources/runtime/bin").join(name)),
    ]
    .into_iter()
    .flatten()
    {
        if executable(&candidate) {
            return Ok(candidate.to_string_lossy().into_owned());
        }
    }
    if let Some(paths) = env::var_os("PATH") {
        for directory in env::split_paths(&paths) {
            let candidate = directory.join(name);
            if executable(&candidate) {
                return Ok(candidate.to_string_lossy().into_owned());
            }
        }
    }
    anyhow::bail!(
        "Our Free Model requires the bundled Node.js runtime; set YOUNG_ROUTER_OUR_FREE_MODEL_NODE to its executable path"
    )
}

fn upstream_environment(stage: &Path) -> Vec<(String, String)> {
    let mut values = Vec::new();
    let esbuild = env::var("ESBUILD_BINARY_PATH")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(|| {
            let path = stage.join("node_modules").join(".bin").join("esbuild");
            path.is_file().then_some(path)
        });
    if let Some(esbuild) = esbuild {
        values.push((
            "ESBUILD_BINARY_PATH".into(),
            esbuild.to_string_lossy().into_owned(),
        ));
    }
    let bun = bun_path();
    if !bun.is_empty() {
        values.push(("OUR_FREE_MODEL_BUN".into(), bun));
    }
    values
}

fn prune_worker_logs(root: &Path, keep_port: u16) {
    let keep = format!("worker.{keep_port}.log");
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name != keep && name.starts_with("worker.") && name.ends_with(".log") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn worker_failure(root: &Path, port: u16, status: std::process::ExitStatus) -> String {
    let log = std::fs::read_to_string(root.join(format!("worker.{port}.log"))).unwrap_or_default();
    match log.lines().rev().find(|line| !line.trim().is_empty()) {
        Some(line) => format!("Exit {status}: {}", line.trim()),
        None => format!("Exit {status}"),
    }
}

#[cfg(windows)]
fn worker_job() -> Result<std::os::windows::io::OwnedHandle> {
    use std::{
        os::windows::io::{FromRawHandle, RawHandle},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
    };

    let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    anyhow::ensure!(!handle.is_null(), "create Our Free Model worker job object");
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let configured = unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if configured == 0 {
        unsafe { CloseHandle(handle) };
        anyhow::bail!("configure Our Free Model worker job object");
    }
    Ok(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle as RawHandle) })
}

impl Runtime {
    pub fn start(_root: &Path) -> Result<Self> {
        let settings = runtime_settings(_root);
        let source_setting = settings
            .iter()
            .find(|(key, _)| key == "sourceDir")
            .map(|(_, value)| value.as_str());
        let (stage, worker) = staged_paths(source_setting);
        let staged = stage.join("package.json").is_file() && worker.is_file();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()?;
        if !staged {
            return Ok(Self {
                child: Mutex::new(None),
                #[cfg(windows)]
                _job: None,
                client,
                base: Mutex::new(String::new()),
                gateway_base: Mutex::new(String::new()),
                token: Mutex::new(String::new()),
                settings: Mutex::new(settings.clone()),
                runtime_root: _root.to_path_buf(),
                staged,
            });
        }
        let stage = std::fs::canonicalize(stage)?;
        let worker = std::fs::canonicalize(worker)?;
        #[cfg(not(any(unix, windows)))]
        anyhow::bail!("Our Free Model worker hand-off is not supported on this platform");
        #[cfg(any(unix, windows))]
        {
            let port = free_port()?;
            let token = crate::config::token();
            let runtime = _root.join("our-free-model");
            std::fs::create_dir_all(&runtime)?;
            let runtime = std::fs::canonicalize(runtime)?;
            let _ = std::fs::remove_file(runtime.join("online.json"));
            prune_worker_logs(&runtime, port);
            let log = File::options()
                .create(true)
                .write(true)
                .truncate(true)
                .open(runtime.join(format!("worker.{port}.log")))
                .context("open Our Free Model worker log")?;
            let log_err = log.try_clone()?;
            #[cfg(unix)]
            let handoff = tempfile::tempfile_in(&runtime)?;
            #[cfg(unix)]
            let lease = tempfile::tempfile_in(&runtime)?;
            #[cfg(windows)]
            let handoff = tempfile::NamedTempFile::new_in(&runtime)?;
            #[cfg(windows)]
            let lease = tempfile::NamedTempFile::new_in(&runtime)?;
            #[cfg(unix)]
            let (handoff_fd, lease_fd) = {
                use std::os::fd::AsRawFd;
                (handoff.as_raw_fd(), lease.as_raw_fd())
            };
            #[cfg(unix)]
            let (handoff_arg, lease_arg) = { (handoff_fd.to_string(), lease_fd.to_string()) };
            #[cfg(windows)]
            let (handoff_arg, lease_arg) = (
                handoff.path().to_string_lossy().into_owned(),
                lease.path().to_string_lossy().into_owned(),
            );
            let node = node_path()?;
            #[cfg(windows)]
            let job = worker_job()?;
            let mut command = Command::new(node);
            command
                .arg(&worker)
                .args(["--port", &port.to_string(), "--root"])
                .arg(&runtime)
                .args(["--handoff", &handoff_arg, "--lease", &lease_arg, "--entry"])
                .arg(stage.join("package.json"))
                .env("YOUNG_ROUTER_OUR_FREE_MODEL_TOKEN", &token)
                .env("YOUNG_ROUTER_OUR_FREE_MODEL_ROOT", &runtime)
                .env("YOUNG_ROUTER_OUR_FREE_MODEL_SOURCE_DIR", &stage)
                .env("RUNNER_TEMP", &runtime)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log))
                .stderr(Stdio::from(log_err));
            for (key, value) in &settings {
                command.args(["--setting", &format!("{key}={value}")]);
            }
            for (key, value) in upstream_environment(&stage) {
                command.env(key, value);
            }
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                unsafe {
                    command.pre_exec(move || {
                        if libc::setsid() < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        for fd in [handoff_fd, lease_fd] {
                            let flags = libc::fcntl(fd, libc::F_GETFD);
                            if flags < 0
                                || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                            {
                                return Err(std::io::Error::last_os_error());
                            }
                        }
                        Ok(())
                    });
                }
            }
            let mut child = command.spawn().context("start Our Free Model worker")?;
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
                let assigned = unsafe {
                    AssignProcessToJobObject(
                        job.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE,
                        child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE,
                    )
                };
                if assigned == 0 {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!("assign Our Free Model worker to its job object");
                }
            }
            #[cfg(unix)]
            drop(handoff);
            let deadline = Instant::now() + Duration::from_secs(45);
            let mut gateway_port = 0;
            let mut control_port = 0;
            while Instant::now() < deadline {
                if let Ok(raw) = std::fs::read_to_string(runtime.join("online.json"))
                    && let Ok(doc) = serde_json::from_str::<Value>(&raw)
                {
                    gateway_port = doc["gatewayPort"]
                        .as_u64()
                        .and_then(|port| u16::try_from(port).ok())
                        .filter(|port| *port > 0)
                        .unwrap_or(0);
                    control_port = doc["controlPort"]
                        .as_u64()
                        .and_then(|port| u16::try_from(port).ok())
                        .filter(|port| *port > 0)
                        .unwrap_or(0);
                    if gateway_port > 0 && control_port > 0 {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let private = std::fs::metadata(runtime.join("online.json"))
                                .is_ok_and(|metadata| metadata.permissions().mode() & 0o077 == 0);
                            if !private {
                                let _ = child.kill();
                                let _ = child.wait();
                                anyhow::bail!("Our Free Model readiness file is not private");
                            }
                        }
                        break;
                    }
                }
                if let Some(status) = child.try_wait()? {
                    anyhow::bail!(
                        "Our Free Model worker exited during startup with {}",
                        worker_failure(&runtime, port, status)
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if gateway_port == 0 || control_port == 0 {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("Our Free Model worker did not become ready");
            }
            Ok(Self {
                child: Mutex::new(Some(child)),
                #[cfg(windows)]
                _job: Some(job),
                client,
                base: Mutex::new(format!("http://127.0.0.1:{control_port}")),
                gateway_base: Mutex::new(format!("http://127.0.0.1:{gateway_port}/v1")),
                token: Mutex::new(token),
                settings: Mutex::new(settings.clone()),
                runtime_root: _root.to_path_buf(),
                staged,
            })
        }
    }

    #[cfg(test)]
    pub fn disabled() -> Self {
        Self {
            child: Mutex::new(None),
            #[cfg(windows)]
            _job: None,
            client: reqwest::Client::new(),
            base: Mutex::new(String::new()),
            gateway_base: Mutex::new(String::new()),
            token: Mutex::new(String::new()),
            settings: Mutex::new(Vec::new()),
            runtime_root: PathBuf::new(),
            staged: false,
        }
    }

    pub fn environment(&self) -> Vec<(String, String)> {
        if !self.staged || self.gateway_base.lock().unwrap().is_empty() {
            return vec![];
        }
        [OPEN_CODE, KILO]
            .into_iter()
            .map(|provider| {
                let suffix = if provider == KILO { "KILO_" } else { "" };
                (
                    format!("YOUNG_ROUTER_OUR_FREE_MODEL_{suffix}BASE"),
                    self.gateway_base.lock().unwrap().clone(),
                )
            })
            .chain([OPEN_CODE, KILO].into_iter().map(|provider| {
                let suffix = if provider == KILO { "KILO_" } else { "" };
                (
                    format!("YOUNG_ROUTER_OUR_FREE_MODEL_{suffix}KEY"),
                    self.token.lock().unwrap().clone(),
                )
            }))
            .collect()
    }

    /// Whether the committed runtime settings name a different child than the
    /// one this bridge last started.  The settings document is the authority;
    /// comparing against what the worker was launched with keeps an unrelated
    /// apply from cycling it.
    pub fn reload_settings(&self) {
        let settings = runtime_settings(&self.runtime_root);
        let mut applied = self.settings.lock().unwrap();
        if *applied == settings {
            return;
        }
        self.stop();
        *applied = settings;
    }

    /// Drop the running worker so its next operation starts one from the
    /// settings now on disk, exactly as the original bridge does when its
    /// owning settings domain commits a change.
    pub fn stop(&self) {
        let mut child = self.child.lock().unwrap();
        if let Some(mut child) = child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        drop(child);
        self.base.lock().unwrap().clear();
        self.gateway_base.lock().unwrap().clear();
        self.token.lock().unwrap().clear();
        crate::config::unbind_runtime_environment([
            "YOUNG_ROUTER_OUR_FREE_MODEL_BASE",
            "YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE",
            "YOUNG_ROUTER_OUR_FREE_MODEL_KEY",
            "YOUNG_ROUTER_OUR_FREE_MODEL_KILO_KEY",
        ]);
    }

    pub fn ensure_started_sync(&self) -> Result<()> {
        if !self.staged {
            return Ok(());
        }
        let mut child = self.child.lock().unwrap();
        let running = child
            .as_mut()
            .is_some_and(|child| child.try_wait().is_ok_and(|status| status.is_none()));
        if running {
            drop(child);
            crate::config::bind_runtime_environment(self.environment());
            return Ok(());
        }
        if self.runtime_root.as_os_str().is_empty() {
            return Ok(());
        }
        #[cfg(windows)]
        anyhow::bail!("Our Free Model worker restart is unavailable on Windows");
        if let Some(mut dead) = child.take() {
            let _ = dead.wait();
        }
        let mut fresh = Runtime::start(&self.runtime_root)?;
        anyhow::ensure!(
            fresh.staged,
            "The Our Free Model integration is unavailable"
        );
        let fresh_child = fresh.child.get_mut().unwrap().take();
        *child = fresh_child;
        *self.base.lock().unwrap() = fresh.base.get_mut().unwrap().clone();
        *self.gateway_base.lock().unwrap() = fresh.gateway_base.get_mut().unwrap().clone();
        *self.token.lock().unwrap() = fresh.token.get_mut().unwrap().clone();
        *self.settings.lock().unwrap() = fresh.settings.lock().unwrap().clone();
        drop(child);
        crate::config::bind_runtime_environment(self.environment());
        Ok(())
    }

    pub async fn ensure_started(&self) -> Result<()> {
        self.ensure_started_sync()
    }

    pub async fn operation(&self, method: &str, params: &Value) -> Result<Value> {
        if !matches!(method, "our_free_model_status" | "our_free_model_models") {
            anyhow::bail!("unsupported Our Free Model operation");
        }
        if !self.staged {
            return Ok(if method == "our_free_model_status" {
                json!({"operation":method,"available":false,"detail":"integration_unstaged","providers":{}})
            } else {
                let provider = params
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or(OPEN_CODE);
                json!({
                    "operation":method,
                    "provider":provider,
                    "display_name":display_name(provider),
                    "source":"dsh-our-free-model",
                    "available":false,
                    "detail":"integration_unstaged",
                    "models":[]
                })
            });
        }
        let provider = params
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(OPEN_CODE);
        anyhow::ensure!(
            PROVIDERS.contains(&provider),
            "unknown Our Free Model provider"
        );
        self.ensure_started().await?;
        let base = self.base.lock().unwrap().clone();
        let token = self.token.lock().unwrap().clone();
        if method == "our_free_model_status" {
            let doc = self
                .client
                .get(format!("{base}/control/status"))
                .bearer_auth(&token)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            let lane_state = doc["laneState"].as_str().unwrap_or("failed");
            return Ok(
                json!({"operation":method,"available":doc["ok"]==true,"detail":"","providers":{OPEN_CODE:{"provider":OPEN_CODE,"state":if doc["ok"]==true{"ready"}else{"failed"},"version":doc["version"],"laneState":lane_state},KILO:{"provider":KILO,"state":if doc["ok"]==true{"ready"}else{"failed"},"version":doc["version"],"laneState":lane_state}}}),
            );
        }
        let refresh = params["refresh"] == true;
        let url = if refresh {
            format!("{base}/control/refresh")
        } else {
            format!("{base}/control/models")
        };
        let response = if refresh {
            self.client
                .post(url)
                .bearer_auth(&token)
                .json(&json!({"probe":false}))
                .send()
                .await?
        } else {
            self.client.get(url).bearer_auth(&token).send().await?
        };
        let mut doc: Value = response.error_for_status()?.json().await?;
        if refresh && doc["models"].as_array().is_none_or(Vec::is_empty) {
            doc = self
                .client
                .get(format!("{base}/control/models"))
                .bearer_auth(&token)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
        }
        let channels = normalized_channels(&doc["channels"]);
        let models: Vec<_> = doc["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| {
                let id = row["id"].as_str().unwrap_or("").trim();
                channels
                    .get(id)
                    .map(String::as_str)
                    .map_or(Some(OPEN_CODE), provider_for_channel)
                    == Some(provider)
            })
            .cloned()
            .collect();
        doc["operation"] = json!(method);
        doc["provider"] = json!(provider);
        doc["display_name"] = json!(display_name(provider));
        doc["source"] = json!("dsh-our-free-model");
        doc["available"] = json!(doc["ok"] == true);
        doc["models"] = json!(models);
        doc["routes"] = normalized_routes(&doc["routes"]);
        doc["channels"] = json!(channels);
        doc["wires"] = normalized_wires(&doc["wires"]);
        Ok(doc)
    }
}

fn normalized_channels(value: &Value) -> std::collections::BTreeMap<String, String> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, channel)| {
            let id = id.trim();
            (!id.is_empty()).then(|| {
                (
                    id.to_owned(),
                    channel.as_str().unwrap_or("").trim().to_owned(),
                )
            })
        })
        .collect()
}

fn normalized_routes(value: &Value) -> Value {
    let mut routes = serde_json::Map::new();
    for (route, ids) in value.as_object().into_iter().flatten() {
        let route = route.trim();
        if route.is_empty() {
            continue;
        }
        let resolved: Vec<_> = ids
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        if !resolved.is_empty() {
            routes.insert(route.to_owned(), json!(resolved));
        }
    }
    Value::Object(routes)
}

fn normalized_wires(value: &Value) -> Value {
    let mut wires = serde_json::Map::new();
    for (id, wire) in value.as_object().into_iter().flatten() {
        let id = id.trim();
        let wire = wire.as_str().unwrap_or("").trim();
        if !id.is_empty() && matches!(wire, "responses" | "chat") {
            wires.insert(id.to_owned(), json!(wire));
        }
    }
    Value::Object(wires)
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Ok(child) = self.child.get_mut()
            && let Some(mut child) = child.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopping_the_runtime_unbinds_both_channel_references() {
        fn config(base: &str, key: &str) -> String {
            format!(
                "general_settings: {{master_key: client}}\nmodel_list:\n  - model_name: free\n    litellm_params: {{model: openai/free, api_base: {base}, api_key: {key}}}\n"
            )
        }

        let open_code = config(
            api_base_env(OPEN_CODE),
            "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KEY",
        );
        let kilo = config(
            api_base_env(KILO),
            "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KILO_KEY",
        );
        let runtime = Runtime::disabled();
        crate::config::bind_runtime_environment([
            (
                "YOUNG_ROUTER_OUR_FREE_MODEL_BASE".into(),
                "http://127.0.0.1:1/v1".into(),
            ),
            (
                "YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE".into(),
                "http://127.0.0.1:2/v1".into(),
            ),
            ("YOUNG_ROUTER_OUR_FREE_MODEL_KEY".into(), "open-key".into()),
            (
                "YOUNG_ROUTER_OUR_FREE_MODEL_KILO_KEY".into(),
                "kilo-key".into(),
            ),
        ]);
        assert!(crate::config::Config::parse(&open_code).is_ok());
        assert!(crate::config::Config::parse(&kilo).is_ok());

        runtime.stop();

        assert!(crate::config::Config::parse(&open_code).is_err());
        assert!(crate::config::Config::parse(&kilo).is_err());
    }

    #[tokio::test]
    async fn unstaged_worker_reports_explicit_unavailable_state() {
        let runtime = Runtime::disabled();
        assert_eq!(
            runtime
                .operation("our_free_model_status", &json!({}))
                .await
                .unwrap()["detail"],
            "integration_unstaged"
        );
        let models = runtime
            .operation("our_free_model_models", &json!({"provider":KILO}))
            .await
            .unwrap();
        assert_eq!(models["provider"], KILO);
        assert_eq!(models["models"], json!([]));
        assert!(runtime.environment().is_empty());
    }

    #[tokio::test]
    async fn unknown_provider_is_rejected() {
        let runtime = Runtime {
            child: Mutex::new(None),
            #[cfg(windows)]
            _job: None,
            client: reqwest::Client::new(),
            base: Mutex::new(String::new()),
            gateway_base: Mutex::new(String::new()),
            token: Mutex::new(String::new()),
            settings: Mutex::new(Vec::new()),
            runtime_root: PathBuf::new(),
            staged: true,
        };
        assert!(
            runtime
                .operation("our_free_model_models", &json!({"provider":"other"}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn model_roster_is_filtered_by_the_upstream_channel_and_refreshes() {
        use axum::{Json, Router, routing::get};
        use std::net::SocketAddr;
        let app = Router::new().route("/control/models", get(|| async {
            Json(json!({"ok":true,"models":[{"id":"free"},{"id":"kilo-auto/free"}],"channels":{"free":"","kilo-auto/free":"kilo"},"routes":{"available":["free"]},"wires":{"free":"chat"}}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let runtime = Runtime {
            child: Mutex::new(None),
            #[cfg(windows)]
            _job: None,
            client: reqwest::Client::new(),
            base: Mutex::new(format!("http://{addr}")),
            gateway_base: Mutex::new(String::new()),
            token: Mutex::new("test-token".into()),
            settings: Mutex::new(Vec::new()),
            runtime_root: PathBuf::new(),
            staged: true,
        };
        let free = runtime
            .operation("our_free_model_models", &json!({"provider":OPEN_CODE}))
            .await
            .unwrap();
        assert_eq!(
            free["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["free"]
        );
        assert_eq!(free["routes"]["available"][0], "free");
        let kilo = runtime
            .operation("our_free_model_models", &json!({"provider":KILO}))
            .await
            .unwrap();
        assert_eq!(kilo["models"][0]["id"], "kilo-auto/free");
        assert_eq!(kilo["wires"]["free"], "chat");
        server.abort();
    }

    #[tokio::test]
    async fn an_empty_refresh_falls_back_to_the_remembered_models_answer() {
        use axum::{
            Json, Router,
            extract::State,
            routing::{get, post},
        };
        use std::{
            net::SocketAddr,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };
        let refreshes = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/control/refresh",
                post(|State(refreshes): State<Arc<AtomicUsize>>| async move {
                    refreshes.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"ok":true,"models":[]}))
                }),
            )
            .route(
                "/control/models",
                get(|| async {
                    Json(json!({
                        "ok":true,
                        "models":[{"id":"remembered"}],
                        "channels":{"remembered":""},
                        "wires":{"remembered":"responses"}
                    }))
                }),
            )
            .with_state(refreshes.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let runtime = Runtime {
            child: Mutex::new(None),
            #[cfg(windows)]
            _job: None,
            client: reqwest::Client::new(),
            base: Mutex::new(format!("http://{addr}")),
            gateway_base: Mutex::new(String::new()),
            token: Mutex::new("test-token".into()),
            settings: Mutex::new(Vec::new()),
            runtime_root: PathBuf::new(),
            staged: true,
        };
        let document = runtime
            .operation(
                "our_free_model_models",
                &json!({"provider":OPEN_CODE,"refresh":true}),
            )
            .await
            .unwrap();
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        assert_eq!(document["models"][0]["id"], "remembered");
        assert_eq!(document["source"], "dsh-our-free-model");
        assert_eq!(document["display_name"], "Our Free Model · OpenCode");
        assert_eq!(document["wires"]["remembered"], "responses");
        server.abort();
    }

    #[test]
    fn worker_log_retention_keeps_only_the_current_transcript() {
        let root = tempfile::tempdir().unwrap();
        for port in [51001, 51002, 51003] {
            std::fs::write(root.path().join(format!("worker.{port}.log")), "x").unwrap();
        }
        std::fs::write(root.path().join("worker.notes.txt"), "x").unwrap();
        prune_worker_logs(root.path(), 51003);
        assert!(root.path().join("worker.51003.log").exists());
        assert!(!root.path().join("worker.51001.log").exists());
        assert!(!root.path().join("worker.51002.log").exists());
        assert!(root.path().join("worker.notes.txt").exists());
    }

    #[test]
    fn runtime_settings_use_the_worker_names_and_source_override() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("runtime-settings.env"),
            "export YOUNG_ROUTER_OUR_FREE_MODEL_MAX_TOKENS=4096\n\
             YOUNG_ROUTER_OUR_FREE_MODEL_EXPOSE_REGION_MODELS=0\n\
             YOUNG_ROUTER_OUR_FREE_MODEL_REFRESH_INTERVAL_MINUTES=30\n\
             YOUNG_ROUTER_OUR_FREE_MODEL_PROBE_ON_REFRESH=1\n\
             YOUNG_ROUTER_OUR_FREE_MODEL_SOURCE_DIR=/tmp/source\n",
        )
        .unwrap();
        assert_eq!(
            runtime_settings(root.path()),
            vec![
                ("defaultMaxTokens".into(), "4096".into()),
                ("exposeRegionModels".into(), "0".into()),
                ("probeIntervalMinutes".into(), "30".into()),
                ("sourceDir".into(), "/tmp/source".into()),
                ("standaloneProbe".into(), "1".into()),
            ]
        );
    }
}
