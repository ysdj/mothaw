mod account_credits;
mod activity;
mod admin;
mod affinity;
mod agent_clients;
mod anthropic_dsml;
#[path = "clients/antigravity_bridge.rs"]
mod antigravity_bridge;
#[path = "clients/antigravity_runtime.rs"]
mod antigravity_runtime;
mod auto_update;
mod catalog;
mod client_model_sync;
mod clients;
mod codex_toml;
mod concurrency;
mod config;
mod core;
#[cfg(feature = "desktop")]
mod desktop;
mod gateway;
mod http_surface;
#[path = "upstream/cam.rs"]
mod image_context;
mod import_current;
mod import_external;
mod language;
#[allow(dead_code)]
mod launcher_settings;
mod log_rotation;
mod login_item;
mod master_key;
mod media;
mod messages_web_search;
mod model_capabilities;
mod model_contexts;
mod model_list_plugin;
mod native_codex_catalog;
mod online_usage;
#[path = "upstream/our_free_model.rs"]
mod our_free_model;
mod package;
#[path = "upstream/probe.rs"]
mod probe;
mod provider_auth;
mod providers;
mod relay;
mod resources;
mod responses_bridge;
mod responses_request;
mod runtime;
mod runtime_paths;
#[allow(dead_code)]
mod runtime_store;
mod search;
mod service;
mod thinking;
mod upstream;
mod webdav;
mod wire;
mod wire_response;
#[path = "upstream/workbuddy.rs"]
mod workbuddy;
use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect},
    routing::{MethodFilter, MethodRouter, get, on, post},
};
use clap::{Parser, ValueEnum};
use config::{Config, save, token};
use std::{
    env, fs,
    future::IntoFuture,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, RwLock},
};
fn parse_parent_pid(value: &str) -> Result<u32, String> {
    match value.parse::<u32>() {
        Ok(pid) if pid > 0 => Ok(pid),
        _ => Err("parent PID must be a positive integer".to_owned()),
    }
}

#[derive(Parser)]
#[command(version)]
struct Args {
    #[arg(value_enum, default_value = "serve")]
    command: Command,
    #[arg(long)]
    manage_service: bool,
    #[arg(long, value_parser = parse_parent_pid)]
    parent_pid: Option<u32>,
    #[arg(long, env = "LITELLM_RUNTIME_ROOT")]
    runtime_root: Option<PathBuf>,
    #[arg(long, env = "LITELLM_CONFIG_FILE")]
    config: Option<PathBuf>,
    #[arg(long)]
    endpoint_file: Option<PathBuf>,
    #[arg(long)]
    metadata: Option<PathBuf>,
    #[arg(long)]
    client_home: Option<PathBuf>,
    #[arg(long, env = "YOUNG_ROUTER_WEB_ASSETS")]
    web_assets: Option<PathBuf>,
    #[arg(long, env = "YOUNG_ROUTER_PROXY_BIND", default_value = "127.0.0.1")]
    address: IpAddr,
    #[arg(long, env = "LITELLM_PORT", default_value_t = 12390)]
    port: u16,
    /// Where `workbuddy-export` writes the plain desktop sign-in.
    #[arg(long)]
    out: Option<PathBuf>,
}
#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Command {
    Serve,
    #[cfg(feature = "desktop")]
    Desktop,
    Check,
    Models,
    ApiKey,
    WebPassword,
    WebdavPush,
    WebdavPull,
    WebdavSync,
    WebdavProbe,
    WebdavStatus,
    ImageContextMcp,
    WorkbuddyExport,
}
struct App {
    config: Arc<RwLock<Arc<Config>>>,
    file: PathBuf,
    runtime: PathBuf,
    settings: runtime::Runtime,
    language: std::sync::Mutex<language::Language>,
    client: reqwest::Client,
    search_client: reqwest::Client,
    admin: admin::Admin,
    activity: activity::Activity,
    videos: media::Videos,
    resources: resources::Resources,
    relay_sessions: relay::remote::Sessions,
    relay_http: relay::remote::RelayHttp,
    browser_captures: tokio::sync::Mutex<
        std::collections::HashMap<
            String,
            (
                String,
                std::sync::Arc<tokio::sync::Mutex<relay::browser::Capture>>,
            ),
        >,
    >,
    maintenance: relay::remote::maintenance::Maintenance,
    relay_edits: tokio::sync::Mutex<()>,
    model_list_plugin_edits: tokio::sync::Mutex<()>,
    home: PathBuf,
    antigravity_bridge: std::sync::Mutex<antigravity_runtime::Status>,
    web_assets: PathBuf,
    core: core::CoreLock,
    core_head: Arc<std::sync::atomic::AtomicU64>,
    snapshot_view: RwLock<Option<Arc<core::CachedSnapshot>>>,
    web_url: std::sync::OnceLock<String>,
    workbuddy: tokio::sync::OnceCell<workbuddy::Runtime>,
    our_free_model: tokio::sync::OnceCell<our_free_model::Runtime>,
    provider_auth: provider_auth::Runtime,
    affinity: affinity::Store,
    proxy_endpoint: std::sync::Mutex<String>,
    service: service::Runtime,
    gateway_running: std::sync::atomic::AtomicBool,
    start_failure: std::sync::Mutex<Option<String>>,
    desktop_control: Option<std::sync::Arc<std::sync::atomic::AtomicU8>>,
    #[cfg(feature = "desktop")]
    desktop_shutdown: Arc<young_router_ui::DesktopShutdown>,
    shutdown: tokio::sync::Notify,
}
type Shared = Arc<App>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ManagedWorkerRequirements {
    pub(crate) workbuddy: bool,
    pub(crate) our_free_model: bool,
}

const WORKBUDDY_BASE_REFERENCES: [&str; 3] = [
    "os.environ/YOUNG_ROUTER_WORKBUDDY_BASE",
    "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE",
    "os.environ/YOUNG_ROUTER_WORKBUDDY_AI_BASE",
];
const OUR_FREE_MODEL_BASE_REFERENCES: [&str; 2] = [
    "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE",
    "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE",
];

fn config_string<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
}

fn config_entry_enabled(value: &serde_json::Value) -> bool {
    value.get("enabled") != Some(&serde_json::Value::Bool(false))
}

fn is_our_free_model_auth_kind(kind: &str) -> bool {
    matches!(
        kind.trim().to_ascii_lowercase().as_str(),
        "our_free_model_login"
            | "opencode2dsh_login"
            | "our_free_model"
            | "our-free-model"
            | "our_free_model_kilo"
            | "our-free-model-kilo"
            | "kilo_login"
    )
}

pub(crate) fn managed_worker_requirements(raw: &str) -> ManagedWorkerRequirements {
    let Ok(document) = serde_yaml::from_str::<serde_json::Value>(raw) else {
        return ManagedWorkerRequirements::default();
    };
    managed_worker_requirements_in_document(&document)
}

pub(crate) fn managed_worker_requirements_in_document(
    document: &serde_json::Value,
) -> ManagedWorkerRequirements {
    let Some(routes) = document
        .get("model_list")
        .and_then(serde_json::Value::as_array)
    else {
        return ManagedWorkerRequirements::default();
    };
    let providers = document
        .get("providers")
        .and_then(serde_json::Value::as_object);
    let adopted_our_free_model: std::collections::HashSet<&str> = providers
        .into_iter()
        .flatten()
        .filter(|(_, provider)| {
            provider.is_object()
                && config_entry_enabled(provider)
                && is_our_free_model_auth_kind(config_string(
                    &provider["x-young-router-provider-auth"],
                    "kind",
                ))
        })
        .map(|(name, _)| name.trim())
        .filter(|name| !name.is_empty())
        .collect();
    let mut required = ManagedWorkerRequirements::default();
    for route in routes {
        if !route.is_object()
            || !config_entry_enabled(route)
            || route["model_info"]["x-young-router-model-enabled"] == false
        {
            continue;
        }
        let provider_name = config_string(&route["model_info"], "provider");
        let provider = providers.and_then(|providers| providers.get(provider_name));
        if provider.is_some_and(|provider| !config_entry_enabled(provider)) {
            continue;
        }
        let route_base = route["litellm_params"]["api_base"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let provider_base = provider
            .and_then(|provider| provider["api_base"].as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let configured_base = route_base.or(provider_base);
        required.workbuddy |=
            configured_base.is_some_and(|base| WORKBUDDY_BASE_REFERENCES.contains(&base));
        required.our_free_model |= configured_base
            .is_some_and(|base| OUR_FREE_MODEL_BASE_REFERENCES.contains(&base))
            || adopted_our_free_model.contains(provider_name);
    }
    required
}

impl App {
    pub(crate) fn remember_snapshot(&self, result: &serde_json::Value) {
        let Some(projected_revision) = result["snapshot"]["projected_revision"].as_u64() else {
            return;
        };
        let cached = core::CachedSnapshot {
            result: result.clone(),
            projected_revision,
        };
        let mut view = self
            .snapshot_view
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if view
            .as_ref()
            .is_some_and(|old| old.projected_revision > projected_revision)
        {
            return;
        }
        let previous = view.replace(Arc::new(cached));
        drop(view);
        drop(previous);
    }

    pub(crate) fn cached_snapshot(&self) -> Option<serde_json::Value> {
        let head = self.core_head.load(std::sync::atomic::Ordering::Acquire);
        let view = self.snapshot_view.try_read().ok()?.clone()?;
        // A cached view may only stand in for a busy Core when it already
        // reflects every committed revision.  Returning an older projection
        // after a successful write makes read-after-write IPC observe stale
        // provider/config state; in that case the caller may safely wait for
        // the Core lock instead.
        view.fallback_if_current(head)
    }

    pub(crate) fn workbuddy_runtime_sync(&self) -> Result<&workbuddy::Runtime, String> {
        if self.workbuddy.get().is_none() {
            let runtime =
                workbuddy::Runtime::start(&self.runtime).map_err(|error| error.to_string())?;
            let _ = self.workbuddy.set(runtime);
        }
        let runtime = self
            .workbuddy
            .get()
            .ok_or_else(|| "The WorkBuddy integration is unavailable".to_owned())?;
        crate::config::bind_runtime_environment(runtime.environment());
        Ok(runtime)
    }

    pub(crate) fn our_free_model_runtime_sync(&self) -> Result<&our_free_model::Runtime, String> {
        if self.our_free_model.get().is_none() {
            let runtime =
                our_free_model::Runtime::start(&self.runtime).map_err(|error| error.to_string())?;
            let _ = self.our_free_model.set(runtime);
        }
        let runtime = self
            .our_free_model
            .get()
            .ok_or_else(|| "The Our Free Model integration is unavailable".to_owned())?;
        crate::config::bind_runtime_environment(runtime.environment());
        Ok(runtime)
    }

    fn ensure_managed_workers(&self, requirements: ManagedWorkerRequirements) {
        if requirements.workbuddy {
            if let Ok(runtime) = self.workbuddy_runtime_sync() {
                crate::config::bind_runtime_environment(runtime.environment());
            }
        }

        if requirements.our_free_model {
            if let Ok(runtime) = self.our_free_model_runtime_sync() {
                let _ = runtime.ensure_started_sync();
                crate::config::bind_runtime_environment(runtime.environment());
            }
        }
    }

    fn reconcile_managed_workers(&self, requirements: ManagedWorkerRequirements) {
        self.ensure_managed_workers(requirements);
        if !requirements.workbuddy
            && let Some(runtime) = self.workbuddy.get()
        {
            runtime.clear_cache();
        }
        if !requirements.our_free_model
            && let Some(runtime) = self.our_free_model.get()
        {
            runtime.stop();
        }
    }

    pub(crate) fn ensure_managed_workers_for_text(&self, raw: &str) {
        let Ok(document) = serde_yaml::from_str::<serde_json::Value>(raw) else {
            return;
        };
        self.ensure_managed_workers(managed_worker_requirements_in_document(&document));
    }

    pub(crate) fn reconcile_managed_workers_for_text(&self, raw: &str) {
        let Ok(document) = serde_yaml::from_str::<serde_json::Value>(raw) else {
            return;
        };
        self.reconcile_managed_workers(managed_worker_requirements_in_document(&document));
    }

    pub(crate) fn reconcile_managed_workers_for_document(&self, document: &serde_json::Value) {
        self.reconcile_managed_workers(managed_worker_requirements_in_document(document));
    }
}

fn core_methods(router: MethodRouter<Shared>) -> MethodRouter<Shared> {
    router
        // `any` marks the MethodRouter so Axum does not synthesize an Allow
        // header after the outer middleware stack has returned.
        .merge(axum::routing::any(admin::core_method_fallback))
        .head(admin::core_head_not_supported)
        .fallback(admin::core_method_fallback)
}

pub(crate) fn gateway_router(app: Shared) -> Router {
    build_router(app, false)
}

fn build_router(app: Shared, local: bool) -> Router {
    let mut router = Router::new()
        .route("/health", get(health))
        .route(
            "/health/liveliness",
            on(MethodFilter::GET, health_liveness).options(health_options),
        )
        .route(
            "/health/liveness",
            on(MethodFilter::GET, health_liveness).options(health_options),
        )
        .route(
            "/health/readiness",
            on(MethodFilter::GET, || async {
                axum::Json(serde_json::json!({"status":"healthy","db":"Not connected"}))
            })
            .options(health_options),
        )
        .route("/", get(http_surface::root))
        .route("/openapi.json", get(http_surface::openapi))
        .route("/routes", on(MethodFilter::GET, http_surface::routes))
        .route(
            "/.well-known/litellm-ui-config",
            on(MethodFilter::GET, http_surface::ui_config),
        )
        .route(
            "/public/endpoints",
            on(MethodFilter::GET, http_surface::public_endpoints),
        )
        .route("/v1/image-context/mcp", post(image_context::handle))
        .route("/image-context/mcp", post(image_context::handle))
        .route(
            "/v1/realtime",
            on(MethodFilter::GET, gateway::realtime::upgrade),
        )
        .route(
            "/v1/responses",
            get(gateway::websocket::upgrade_or_serve).post(gateway::serve),
        )
        .route(
            "/v1/responses/",
            get(gateway::websocket::upgrade_or_serve).post(gateway::serve),
        )
        .route(
            "/responses",
            get(gateway::websocket::upgrade_or_serve).post(gateway::serve),
        )
        .route(
            "/responses/",
            get(gateway::websocket::upgrade_or_serve).post(gateway::serve),
        );
    if local || config::gateway_profile() {
        router = router
            .route(
                "/ui",
                core_methods(on(MethodFilter::GET, || async {
                    Redirect::permanent("/ui/")
                })),
            )
            .route(
                "/ui/young_router_ui.js",
                core_methods(on(MethodFilter::GET, admin::ui_js)),
            )
            .route(
                "/ui/young_router_ui_bg.wasm",
                core_methods(on(MethodFilter::GET, admin::ui_wasm)),
            )
            .route(
                "/ui/NotoSansSC.ttf",
                core_methods(on(MethodFilter::GET, admin::ui_font)),
            )
            .route("/ui/", core_methods(on(MethodFilter::GET, admin::ui)))
            .route(
                "/ipc/web/login",
                core_methods(on(MethodFilter::POST, admin::login)),
            )
            .route(
                "/ipc/web/login/",
                core_methods(on(MethodFilter::POST, admin::login)),
            )
            .route(
                "/ipc/web/logout",
                core_methods(on(MethodFilter::POST, admin::logout)),
            )
            .route(
                "/ipc/web/logout/",
                core_methods(on(MethodFilter::POST, admin::logout)),
            )
            .route("/ipc", core_methods(on(MethodFilter::POST, admin::ipc)))
            .route("/ipc/", core_methods(on(MethodFilter::POST, admin::ipc)))
            .route(
                "/ipc/events",
                core_methods(on(MethodFilter::GET, admin::events)),
            )
            .route(
                "/ipc/events/",
                core_methods(on(MethodFilter::GET, admin::events)),
            )
            .route(
                "/ipc/host/chat/{operation}",
                core_methods(on(MethodFilter::POST, admin::chat::handle))
                    .layer(DefaultBodyLimit::max(admin::chat::MAX_BODY_BYTES)),
            )
            .route(
                "/ipc/host/chat/{operation}/",
                core_methods(on(MethodFilter::POST, admin::chat::handle))
                    .layer(DefaultBodyLimit::max(admin::chat::MAX_BODY_BYTES)),
            )
            .route(
                "/ipc/host/secret/{operation}",
                core_methods(on(MethodFilter::POST, admin::secrets::handle)),
            )
            .route(
                "/ipc/host/secret/{operation}/",
                core_methods(on(MethodFilter::POST, admin::secrets::handle)),
            )
            .route(
                "/ipc/host/file-download",
                core_methods(on(MethodFilter::POST, admin::download)),
            )
            .route(
                "/ipc/host/file-download/",
                core_methods(on(MethodFilter::POST, admin::download)),
            )
            .route(
                "/ipc/host/file-upload",
                core_methods(on(MethodFilter::POST, admin::upload)),
            )
            .route(
                "/ipc/host/file-upload/",
                core_methods(on(MethodFilter::POST, admin::upload)),
            )
            .route(
                "/ipc/host/relay/resources",
                core_methods(on(MethodFilter::POST, relay::remote::resources)),
            )
            .route(
                "/ipc/host/relay/resources/",
                core_methods(on(MethodFilter::POST, relay::remote::resources)),
            )
            .route(
                "/ipc/host/relay/import",
                core_methods(on(MethodFilter::POST, relay::remote::import)),
            )
            .route(
                "/ipc/host/relay/import/",
                core_methods(on(MethodFilter::POST, relay::remote::import)),
            )
            .route(
                "/ipc/host/relay/browser/{operation}",
                core_methods(on(MethodFilter::POST, relay::browser::handle)),
            )
            .route(
                "/ipc/host/relay/browser/{operation}/",
                core_methods(on(MethodFilter::POST, relay::browser::handle)),
            )
            .route(
                "/ipc/host/relay/{operation}",
                core_methods(on(MethodFilter::POST, relay::remote::login::handle)),
            )
            .route(
                "/ipc/host/relay/{operation}/",
                core_methods(on(MethodFilter::POST, relay::remote::login::handle)),
            )
            .route(
                "/ipc/{*path}",
                core_methods(
                    on(MethodFilter::GET, admin::ipc_not_found).post(admin::ipc_not_found),
                ),
            )
            .route(
                "/ui/{*path}",
                core_methods(
                    on(MethodFilter::GET, admin::ipc_not_found).post(admin::ipc_not_found),
                ),
            )
            .route(
                "/ipc/web/launch",
                core_methods(on(MethodFilter::POST, admin::launch)),
            )
            .route(
                "/ipc/web/launch/",
                core_methods(on(MethodFilter::POST, admin::launch)),
            )
            .route(
                "/ipc/hello",
                core_methods(on(MethodFilter::POST, admin::hello)),
            )
            .route(
                "/ipc/hello/",
                core_methods(on(MethodFilter::POST, admin::hello)),
            );
    }
    if local {
        router = router
            .route(
                "/ipc/host/shutdown",
                core_methods(on(MethodFilter::POST, admin::shutdown)),
            )
            .route(
                "/ipc/host/shutdown/",
                core_methods(on(MethodFilter::POST, admin::shutdown)),
            )
            .route(
                "/ipc/host/autostart",
                core_methods(on(MethodFilter::POST, admin::autostart)),
            )
            .route(
                "/ipc/host/autostart/",
                core_methods(on(MethodFilter::POST, admin::autostart)),
            )
            .route(
                "/ipc/host/file-capability",
                core_methods(on(MethodFilter::POST, admin::file_capability)),
            )
            .route(
                "/ipc/host/file-capability/",
                core_methods(on(MethodFilter::POST, admin::file_capability)),
            )
            .route(
                "/ipc/host/desktop/{operation}",
                core_methods(on(MethodFilter::POST, admin::desktop::handle)),
            )
            .route(
                "/ipc/host/desktop/{operation}/",
                core_methods(on(MethodFilter::POST, admin::desktop::handle)),
            );
    }
    router
        .fallback(gateway::serve)
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            admin::origin,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            http_surface::compatibility,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            agent_clients::middleware,
        ))
        .with_state(app)
}

async fn health(
    State(app): State<Shared>,
    headers: HeaderMap,
) -> impl axum::response::IntoResponse {
    if !app
        .gateway_running
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"status":"stopped"})),
        )
            .into_response();
    }
    let config = app.current();
    if !gateway::authorized(&config, &gateway::auth_value(&headers)) {
        let message = health_auth_error_message(&headers);
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": {
                    "message": message,
                    "type": "auth_error",
                    "param": null,
                    "code": "401"
                }
            })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({"status": "healthy"})),
    )
        .into_response()
}

fn health_auth_error_message(headers: &HeaderMap) -> &'static str {
    const INVALID: &str = "Authentication Error, Invalid proxy server token passed. The key does not match the master key, and no database is configured to look up virtual keys. Set DATABASE_URL to use virtual keys.";
    const MALFORMED: &str =
        "Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix.";
    const MISSING: &str = "Authentication Error, No api key passed in.";

    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(authorization) = authorization {
        let mut parts = authorization.splitn(2, char::is_whitespace);
        let bearer = parts
            .next()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("bearer"));
        let token = parts.next().map(str::trim);
        return if bearer && token.is_none_or(str::is_empty) {
            MALFORMED
        } else {
            INVALID
        };
    }
    if headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.trim().is_empty())
    {
        INVALID
    } else {
        MISSING
    }
}

async fn health_liveness() -> Json<&'static str> {
    Json("I'm alive!")
}

async fn health_options() -> StatusCode {
    StatusCode::OK
}

impl App {
    fn current(&self) -> Arc<Config> {
        self.config.read().unwrap().clone()
    }

    fn request_desktop_control(&self, action: u8) {
        if let Some(control) = &self.desktop_control {
            control.store(action, std::sync::atomic::Ordering::Release);
            #[cfg(feature = "desktop")]
            self.desktop_shutdown.wake();
        }
    }
}
#[cfg(unix)]
const PARENT_WATCHDOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(unix)]
fn spawn_parent_watchdog(app: &Shared, parent_pid: u32) -> tokio::task::JoinHandle<()> {
    let app = app.clone();
    tokio::spawn(async move {
        watch_parent(
            parent_pid,
            &app.shutdown,
            PARENT_WATCHDOG_INTERVAL,
            std::os::unix::process::parent_id,
        )
        .await
    })
}

#[cfg(unix)]
async fn watch_parent(
    parent_pid: u32,
    shutdown: &tokio::sync::Notify,
    interval: std::time::Duration,
    mut parent_id: impl FnMut() -> u32,
) {
    loop {
        if parent_id() != parent_pid {
            shutdown.notify_one();
            return;
        }
        tokio::time::sleep(interval).await;
    }
}

async fn stop_parent_watchdog(handle: Option<tokio::task::JoinHandle<()>>) {
    if let Some(handle) = handle {
        handle.abort();
        let _ = handle.await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    #[cfg(all(target_os = "macos", feature = "desktop"))]
    if let Some(code) = auto_update::handle_helper_invocation() {
        std::process::exit(code);
    }
    #[cfg(feature = "desktop")]
    let restart_args: Vec<std::ffi::OsString> = env::args_os().skip(1).collect();
    let args = Args::parse();
    #[cfg(unix)]
    if let Some(parent_pid) = args.parent_pid
        && std::os::unix::process::parent_id() != parent_pid
    {
        return Ok(());
    }
    #[cfg(feature = "desktop")]
    let desktop = args.command == Command::Desktop
        || (env::args_os().len() == 1
            && (cfg!(target_os = "windows")
                || env::current_exe()?
                    .parent()
                    .is_some_and(|path| path.ends_with("Contents/MacOS"))));
    #[cfg(not(feature = "desktop"))]
    let desktop = false;
    let manages_service =
        desktop || args.manage_service || args.endpoint_file.is_some() || args.parent_pid.is_some();
    let serve = desktop || args.command == Command::Serve;
    #[cfg(feature = "desktop")]
    let desktop_control = desktop.then(|| std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)));
    anyhow::ensure!(
        !desktop || args.address.is_loopback(),
        "desktop requires loopback"
    );
    let install_root = args
        .runtime_root
        .or_else(|| env::var_os("YOUNG_ROUTER_HOME").map(PathBuf::from))
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".young-router")
        });
    runtime_paths::configure(install_root.clone());
    let root = install_root.join(".litellm-runtime");
    search::pages::configure(&root);
    if args.command == Command::ImageContextMcp {
        let cache = image_context::replay_directory(&root);
        image_context::serve_stdio(&cache)?;
        return Ok(());
    }
    if args.command == Command::WebPassword {
        let settings =
            runtime::Runtime::open(&install_root).map_err(|(_, msg)| anyhow::anyhow!(msg))?;
        let password = settings.web_password();
        anyhow::ensure!(
            !password.is_empty(),
            "web password has not been initialized"
        );
        println!("{password}");
        return Ok(());
    }
    if args.command == Command::WorkbuddyExport {
        let out = args.out.context("workbuddy-export needs --out <file>")?;
        println!("{}", workbuddy::export_desktop_credential(&out).await?);
        return Ok(());
    }
    let file = args.config.unwrap_or_else(|| root.join("config.yaml"));
    let action = match args.command {
        Command::WebdavPush => Some("push"),
        Command::WebdavPull => Some("pull"),
        Command::WebdavSync => Some("sync"),
        Command::WebdavProbe => Some("probe"),
        Command::WebdavStatus => Some("status"),
        _ => None,
    };
    if let Some(action) = action {
        println!("{}", webdav::run(&root, &file, action).await?);
        return Ok(());
    }
    if serve && !file.try_exists()? {
        let mut document = serde_json::json!({"providers":{},"model_list":[]});
        if config::host_key()?.is_none() {
            document["general_settings"] =
                serde_json::json!({"master_key": format!("sk-{}", token())});
        }
        save(&file, &serde_yaml::to_string(&document)?)?;
    }
    let raw = fs::read_to_string(&file).context("cannot read configuration")?;
    let requirements = managed_worker_requirements(&raw);
    let workbuddy_runtime = tokio::sync::OnceCell::new();
    if serve && requirements.workbuddy {
        let runtime = workbuddy::Runtime::start(&root)?;
        config::bind_runtime_environment(runtime.environment());
        assert!(
            workbuddy_runtime.set(runtime).is_ok(),
            "empty WorkBuddy runtime cell"
        );
    }
    let our_free_model_runtime = tokio::sync::OnceCell::new();
    if serve && requirements.our_free_model {
        let runtime = our_free_model::Runtime::start(&root)?;
        config::bind_runtime_environment(runtime.environment());
        assert!(
            our_free_model_runtime.set(runtime).is_ok(),
            "empty Our Free Model runtime cell"
        );
    }
    let mut cfg = Config::parse(&raw)?;
    cfg.set_runtime_config(&file);
    match args.command {
        Command::Check => {
            println!("{} active routes", cfg.routes.len());
            return Ok(());
        }
        Command::Models => {
            println!("{}", cfg.listing("/models", false, false));
            return Ok(());
        }
        Command::ApiKey => {
            println!("{}", cfg.key);
            return Ok(());
        }
        _ => (),
    }
    let settings =
        runtime::Runtime::open(&install_root).map_err(|(_, msg)| anyhow::anyhow!(msg))?;
    if serve {
        settings
            .ensure_web_password()
            .map_err(|(_, msg)| anyhow::anyhow!(msg))?;
    }
    let admin = admin::Admin::open(
        &root,
        args.metadata.as_deref(),
        serve && !settings.web_password().is_empty(),
    )?;
    let provider_auth = provider_auth::Runtime::open(&root)?;
    let affinity = affinity::Store::open(&root);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(15));
    let client = if settings.get("LITELLM_USE_SYSTEM_PROXIES").as_deref() == Some("1") {
        client
    } else {
        client.no_proxy()
    }
    .build()?;
    let disabled = core::read_disabled(&file).map_err(|(_, msg)| anyhow::anyhow!(msg))?;
    core::validate_disabled(disabled.as_deref()).map_err(|(_, msg)| anyhow::anyhow!(msg))?;
    let mut core = core::Core::new(raw, disabled);
    let core_head = core.head_revision();
    core.relay
        .recover(&file)
        .map_err(|(_, msg)| anyhow::anyhow!(msg))?;
    let relay_http =
        relay::remote::RelayHttp::open(&file).map_err(|(_, msg)| anyhow::anyhow!(msg))?;
    let home = args
        .client_home
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()));
    let antigravity_bridge = antigravity_runtime::reconcile(&home);
    let app = Arc::new(App {
        config: Arc::new(RwLock::new(Arc::new(cfg))),
        file,
        runtime: root.clone(),
        settings,
        language: std::sync::Mutex::new(
            language::Language::open(&install_root).map_err(|(_, msg)| anyhow::anyhow!(msg))?,
        ),
        client,
        search_client: search::browser_client()?,
        admin,
        home,
        antigravity_bridge: std::sync::Mutex::new(antigravity_bridge),
        web_assets: args.web_assets.unwrap_or_else(|| {
            let beside = env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|p| p.join("web")));
            let bundle = env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|p| p.join("../Resources/web")));
            bundle
                .filter(|p| p.is_dir())
                .or_else(|| beside.filter(|p| p.is_dir()))
                .unwrap_or_else(|| PathBuf::from("ui/dist"))
        }),
        activity: activity::Activity::new(&root),
        videos: Default::default(),
        resources: resources::Resources::open(&root)?,
        relay_sessions: Default::default(),
        relay_http,
        browser_captures: Default::default(),
        maintenance: Default::default(),
        relay_edits: Default::default(),
        model_list_plugin_edits: Default::default(),
        core: core::CoreLock::new(core),
        core_head,
        snapshot_view: RwLock::new(None),
        web_url: std::sync::OnceLock::new(),
        workbuddy: workbuddy_runtime,
        our_free_model: our_free_model_runtime,
        provider_auth,
        affinity,
        proxy_endpoint: std::sync::Mutex::new(format!("http://{}:{}/v1", args.address, args.port)),
        service: service::Runtime::new(args.address, args.port),
        gateway_running: std::sync::atomic::AtomicBool::new(
            !root.join("service-stopped").is_file(),
        ),
        start_failure: std::sync::Mutex::new(None),
        #[cfg(feature = "desktop")]
        desktop_shutdown: Arc::new(young_router_ui::DesktopShutdown::default()),
        desktop_control: {
            #[cfg(feature = "desktop")]
            {
                desktop_control.clone()
            }
            #[cfg(not(feature = "desktop"))]
            {
                None
            }
        },
        shutdown: tokio::sync::Notify::new(),
    });
    #[cfg(unix)]
    let mut parent_watchdog = args
        .parent_pid
        .map(|parent_pid| spawn_parent_watchdog(&app, parent_pid));
    #[cfg(not(unix))]
    let mut parent_watchdog: Option<tokio::task::JoinHandle<()>> = None;
    // A new Core process starts with the transient routing state cleared;
    // deployment cooldowns and route-recovery heartbeats describe the workers
    // this process did not inherit.  Session affinity stays intact.
    app.activity
        .reset_transient_routing_state()
        .map_err(|(_, message)| anyhow::anyhow!(message))?;
    if let Ok(mut core) = app.core.lock() {
        core.initialize_disk_state(&app);
        let _ = core.reconcile_codex_image_context_mcp(&app);
    }
    let browser_reaper = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let expired = {
                let mut captures = browser_reaper.browser_captures.lock().await;
                let ids = captures
                    .iter()
                    .filter_map(|(id, (_, capture))| {
                        capture
                            .try_lock()
                            .ok()
                            .is_some_and(|capture| capture.expired())
                            .then_some(id.clone())
                    })
                    .collect::<Vec<_>>();
                ids.into_iter()
                    .filter_map(|id| captures.remove(&id).map(|(_, capture)| capture))
                    .collect::<Vec<_>>()
            };
            for capture in expired {
                capture.lock().await.close().await;
            }
        }
    });
    let router = build_router(app.clone(), true);
    let inherited = activated_listener(SocketAddr::new(args.address, args.port))?;
    let core_address = if args.address.is_loopback() {
        args.address
    } else {
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    };
    let listener = tokio::net::TcpListener::bind((core_address, 0)).await?;
    let address = listener.local_addr()?;
    app.service.initialize(&app, inherited);
    if address.ip().is_loopback() && !app.admin.launch_token.is_empty() {
        app.web_url
            .set(format!(
                "http://{address}/ui/#launch={}",
                app.admin.launch_token
            ))
            .map_err(|_| anyhow::anyhow!("Web address already initialized"))?;
    }

    if let Some(path) = &args.endpoint_file {
        app.admin.bootstrap(path, listener.local_addr()?)?;
    }
    println!(
        "Young Router listening on http://{}",
        listener.local_addr()?
    );
    println!(
        "Young Router gateway on http://{}",
        SocketAddr::new(args.address, app.service.port())
    );
    let mut background = tokio::task::JoinSet::new();
    if env::var("YOUNG_ROUTER_STANDBY").as_deref() != Ok("1") {
        background.spawn(model_contexts::scheduler(app.file.clone()));
        background.spawn(client_model_sync::scheduler(app.clone()));
        background.spawn(webdav::scheduler(app.clone(), root));
        background.spawn(relay::remote::maintenance::scheduler(app.clone()));
        background.spawn(image_context::cleanup_scheduler(app.clone()));
        background.spawn(account_credits::scheduler(app.clone()));
        background.spawn(admin::chat::tasks::scheduler(app.clone(), args.address));
    }
    let service_supervisor = manages_service.then(|| {
        tokio::spawn(service::supervisor(
            app.clone(),
            if args.manage_service {
                std::time::Duration::ZERO
            } else {
                service::SUPERVISION_INITIAL_DELAY
            },
        ))
    });
    let service = serve_core(listener, router, app.clone());
    #[cfg(feature = "desktop")]
    if desktop {
        anyhow::ensure!(address.ip().is_loopback(), "desktop requires loopback");
        let session = app.admin.desktop_session();
        let worker = tokio::spawn(service);
        #[cfg(target_os = "macos")]
        let _auto_updater = {
            let terminate_app = app.clone();
            auto_update::AutoUpdater::start(
                app.runtime.clone(),
                Arc::new(move || {
                    terminate_app.request_desktop_control(1);
                    terminate_app.shutdown.notify_waiters();
                }),
            )
        };
        let result = desktop::open(
            address,
            session,
            worker,
            args.endpoint_file,
            desktop_control.expect("desktop control"),
            restart_args,
            app.clone(),
        );
        stop_parent_watchdog(parent_watchdog.take()).await;
        if let Some(supervisor) = service_supervisor.as_ref() {
            supervisor.abort();
        }
        service::clear_supervisor_plan(&app);
        app.service.shutdown(&app).await;
        return result;
    }
    service.await?;
    stop_parent_watchdog(parent_watchdog.take()).await;
    if let Some(supervisor) = service_supervisor.as_ref() {
        supervisor.abort();
    }
    service::clear_supervisor_plan(&app);
    app.service.shutdown(&app).await;
    background.shutdown().await;
    if let Some(path) = args.endpoint_file
        && path.exists()
    {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(unix)]
fn activated_listener(_address: SocketAddr) -> Result<Option<std::net::TcpListener>> {
    use std::os::fd::FromRawFd;
    #[cfg(target_os = "macos")]
    if let Some(path) = env::var_os(service::handoff::SOCKET_ENV) {
        return Ok(Some(service::handoff::receive(
            &PathBuf::from(path),
            _address,
        )?));
    }
    let Some(count) = env::var_os("LISTEN_FDS") else {
        return Ok(None);
    };
    if count.to_string_lossy() != "1"
        || env::var("LISTEN_PID").ok().as_deref() != Some(&std::process::id().to_string())
        || env::var("LISTEN_FDNAMES")
            .ok()
            .as_deref()
            .is_some_and(|v| v != "gateway")
    {
        anyhow::bail!("invalid inherited gateway listener contract");
    }
    let listener = unsafe { std::net::TcpListener::from_raw_fd(3) };
    listener.set_nonblocking(true)?;
    Ok(Some(listener))
}
#[cfg(not(unix))]
fn activated_listener(_address: SocketAddr) -> Result<Option<std::net::TcpListener>> {
    Ok(None)
}

async fn shutdown_signal(app: Shared) {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = terminate.recv() => {
                    #[cfg(target_os = "macos")]
                    app.service.prepare_update(&app.runtime).await;
                },
                _ = app.shutdown.notified() => {},
            }
            return;
        }
    }
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = app.shutdown.notified() => {},
    }
}

async fn serve_core(
    listener: tokio::net::TcpListener,
    router: Router,
    app: Shared,
) -> std::io::Result<()> {
    let mut server = Box::pin(
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    tokio::select! {
        result = &mut server => result,
        _ = shutdown_signal(app) => {
            drop(server);
            Ok(())
        }
    }
}

#[cfg(test)]
mod health_auth_tests {
    use super::health_auth_error_message;
    use axum::http::HeaderMap;

    #[test]
    fn matches_young_router_auth_failure_reasons() {
        let mut headers = HeaderMap::new();
        assert_eq!(
            health_auth_error_message(&headers),
            "Authentication Error, No api key passed in."
        );

        headers.insert("x-api-key", "placeholder".parse().unwrap());
        assert!(health_auth_error_message(&headers).contains("Invalid proxy server token"));

        headers.remove("x-api-key");
        headers.insert("authorization", "Bearer ".parse().unwrap());
        assert!(health_auth_error_message(&headers).contains("Malformed API Key"));

        headers.insert("authorization", "Bearer placeholder".parse().unwrap());
        assert!(health_auth_error_message(&headers).contains("Invalid proxy server token"));
    }
}

#[cfg(test)]
mod managed_worker_requirements_tests {
    use super::{
        ManagedWorkerRequirements, managed_worker_requirements,
        managed_worker_requirements_in_document,
    };

    fn requirements(raw: &str) -> ManagedWorkerRequirements {
        managed_worker_requirements(raw)
    }

    #[test]
    fn comments_and_provider_only_documents_do_not_start_managed_workers() {
        let workbuddy = r#"
# os.environ/YOUNG_ROUTER_WORKBUDDY_BASE workbuddy_login
providers:
  workbuddy:
    enabled: true
    api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_BASE
    api_keys: [{name: workbuddy-local, value: os.environ/YOUNG_ROUTER_WORKBUDDY_KEY}]
    x-young-router-provider-auth: {kind: workbuddy_login}
model_list: []
"#;
        assert_eq!(
            requirements(workbuddy),
            ManagedWorkerRequirements::default()
        );

        let our_free_model = r#"
providers:
  free:
    enabled: true
    api_base: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE
    api_keys: [{name: our-free-model-local, value: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KEY}]
    x-young-router-provider-auth: {kind: our_free_model_login}
model_list: []
"#;
        assert_eq!(
            requirements(our_free_model),
            ManagedWorkerRequirements::default()
        );

        let workbuddy_route_config = r#"general_settings: {master_key: client}
providers:
  "WorkBuddy QA":
    enabled: true
    api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_BASE
    api_keys:
      - name: WorkBuddy
        value: os.environ/YOUNG_ROUTER_WORKBUDDY_KEY
    x-young-router-provider-auth: {kind: workbuddy_login, credential_ref: workbuddy}
    auth_accounts: [{ref: workbuddy, label: WorkBuddy, enabled: true}]
model_list: []
"#;
        assert_eq!(
            requirements(workbuddy_route_config),
            ManagedWorkerRequirements::default()
        );
    }

    #[test]
    fn workbuddy_routes_select_only_their_own_worker() {
        let inherited = r#"
providers:
  cn:
    api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_BASE
model_list:
  - model_name: chat
    litellm_params: {model: openai/glm}
    model_info: {provider: cn}
"#;
        assert_eq!(
            requirements(inherited),
            ManagedWorkerRequirements {
                workbuddy: true,
                our_free_model: false,
            }
        );

        let direct_global = r#"
model_list:
  - model_name: global
    litellm_params:
      model: openai/glm
      api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE
"#;
        assert_eq!(
            requirements(direct_global),
            ManagedWorkerRequirements {
                workbuddy: true,
                our_free_model: false,
            }
        );
    }

    #[test]
    fn our_free_model_requires_an_enabled_route_or_direct_base_reference() {
        let provider_only = r#"
providers:
  free:
    api_base: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE
    x-young-router-provider-auth: {kind: our_free_model_login}
model_list: []
"#;
        assert_eq!(
            requirements(provider_only),
            ManagedWorkerRequirements::default()
        );

        let adopted = r#"
providers:
  free:
    api_base: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE
    x-young-router-provider-auth: {kind: our_free_model_login}
model_list:
  - model_name: free-model
    litellm_params: {model: openai/free}
    model_info: {provider: free}
"#;
        assert_eq!(
            requirements(adopted),
            ManagedWorkerRequirements {
                workbuddy: false,
                our_free_model: true,
            }
        );

        let direct = r#"
model_list:
  - model_name: free-model
    litellm_params:
      model: openai/free
      api_base: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE
"#;
        assert_eq!(
            requirements(direct),
            ManagedWorkerRequirements {
                workbuddy: false,
                our_free_model: true,
            }
        );
    }

    #[test]
    fn disabled_providers_and_routes_do_not_require_a_worker() {
        let disabled_provider = r#"
providers:
  free:
    enabled: false
    api_base: os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_BASE
    x-young-router-provider-auth: {kind: our_free_model_login}
model_list:
  - model_name: free-model
    litellm_params: {model: openai/free}
    model_info: {provider: free}
"#;
        assert_eq!(
            requirements(disabled_provider),
            ManagedWorkerRequirements::default()
        );

        let document: serde_json::Value = serde_json::json!({
            "providers": {
                "workbuddy": {
                    "api_base": "os.environ/YOUNG_ROUTER_WORKBUDDY_BASE"
                }
            },
            "model_list": [{
                "model_name": "disabled",
                "enabled": false,
                "litellm_params": {"model": "openai/glm"},
                "model_info": {"provider": "workbuddy"}
            }]
        });
        assert_eq!(
            managed_worker_requirements_in_document(&document),
            ManagedWorkerRequirements::default()
        );
    }

    #[test]
    fn retired_auth_kind_and_workbuddy_ai_reference_still_select_their_workers() {
        let adopted = r#"
providers:
  free:
    enabled: true
    api_base: os.environ/YOUNG_ROUTER_OPENCODE2DSH_BASE
    x-young-router-provider-auth: {kind: opencode2dsh_login}
model_list:
  - model_name: free-model
    litellm_params: {model: openai/free}
    model_info: {provider: free}
"#;
        assert_eq!(
            requirements(adopted),
            ManagedWorkerRequirements {
                workbuddy: false,
                our_free_model: true,
            }
        );

        let workbuddy = r#"
providers:
  global:
    enabled: true
    api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_AI_BASE
model_list:
  - model_name: workbuddy-model
    litellm_params: {model: openai/workbuddy}
    model_info: {provider: global}
"#;
        assert_eq!(
            requirements(workbuddy),
            ManagedWorkerRequirements {
                workbuddy: true,
                our_free_model: false,
            }
        );
    }
}

#[cfg(test)]
mod parent_watchdog_tests {
    use super::*;
    #[cfg(unix)]
    use futures_util::FutureExt;

    #[test]
    fn core_parent_pid_must_be_positive() {
        let args = Args::try_parse_from(["young-router", "--parent-pid", "4321"]).unwrap();
        assert_eq!(args.parent_pid, Some(4321));
        assert!(Args::try_parse_from(["young-router", "--parent-pid", "0"]).is_err());
        assert!(Args::try_parse_from(["young-router", "--parent-pid", "-1"]).is_err());
        assert!(Args::try_parse_from(["young-router", "--parent-pid", "abc"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn parent_watchdog_checks_once_a_second() {
        assert_eq!(PARENT_WATCHDOG_INTERVAL, std::time::Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_watchdog_stops_after_direct_parent_changes() {
        let shutdown = tokio::sync::Notify::new();
        let mut checks = 0;
        watch_parent(4321, &shutdown, std::time::Duration::ZERO, || {
            checks += 1;
            if checks == 1 { 4321 } else { 9876 }
        })
        .await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), shutdown.notified())
                .await
                .is_ok()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_watchdog_runs_ordered_shutdown() {
        let shutdown = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = shutdown.clone();
        let task = tokio::spawn(async move {
            watch_parent(4321, &signal, std::time::Duration::ZERO, || 9876).await;
        });
        tokio::time::timeout(std::time::Duration::from_millis(50), shutdown.notified())
            .await
            .unwrap();
        task.await.unwrap();
        // The watcher only raises the same shutdown notification the signal
        // path uses; the main shutdown path then performs its ordered cleanup.
        assert!(shutdown.notified().now_or_never().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_parent_watchdog_aborts_and_joins() {
        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        stop_parent_watchdog(Some(handle)).await;
    }
}
