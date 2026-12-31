use crate::{App, Shared, core::Failure};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpListener},
    process::Command,
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};
use tokio::runtime::{Handle, RuntimeFlavor};

#[cfg(target_os = "macos")]
pub(crate) mod handoff;

const PORT_OCCUPIED: Failure = (
    "port_occupied",
    "The local port is occupied by another process",
);
const SERVICE_ERROR: Failure = (
    "service_error",
    "The local service could not complete the operation",
);
const PORT_UNIDENTIFIED: Failure = (
    "service_error",
    "The process listening on the local port could not be identified",
);
const STOP_WAIT: Duration = Duration::from_secs(2);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(300);
#[cfg(target_os = "macos")]
const HANDOFF_DRAIN: Duration = Duration::from_secs(15);
const RECLAIM_GRACE: Duration = Duration::from_millis(2500);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
pub(crate) const SUPERVISION_INTERVAL: Duration = Duration::from_secs(15);
pub(crate) const SUPERVISION_INITIAL_DELAY: Duration = Duration::from_secs(5);
const RECOVERY_PATIENCE: Duration = Duration::from_secs(90);
const RECOVERY_RETRY: [u64; 4] = [15, 60, 180, 300];

/// The sockets a gateway listener accepted, closed when the listener is
/// replaced.  The original retires a proxy worker by aborting its live
/// connections: the client reconnects to the replacement worker and the
/// response carries no synthesized terminal.  `axum::serve` spawns each
/// connection into its own task and aborting the accept loop leaves those
/// tasks running, so the socket has to be shut down here.
#[derive(Default)]
struct GatewayConnections {
    streams: Mutex<Vec<(u64, std::net::TcpStream)>>,
    next: std::sync::atomic::AtomicU64,
}

impl GatewayConnections {
    fn register(&self, stream: &tokio::net::TcpStream) -> Option<u64> {
        use std::os::fd::{AsRawFd, FromRawFd};
        // SAFETY: `dup` returns a fresh descriptor owned by the returned
        // `TcpStream`; a negative result is rejected before constructing it.
        let fd = unsafe { libc::dup(stream.as_raw_fd()) };
        if fd < 0 {
            return None;
        }
        let clone = unsafe { std::net::TcpStream::from_raw_fd(fd) };
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.streams.lock().unwrap().push((id, clone));
        Some(id)
    }

    fn remove(&self, id: u64) {
        self.streams.lock().unwrap().retain(|(key, _)| *key != id);
    }

    fn shutdown_all(&self) {
        let streams = std::mem::take(&mut *self.streams.lock().unwrap());
        for (_, stream) in streams {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

struct TrackedStream {
    inner: tokio::net::TcpStream,
    id: u64,
    connections: std::sync::Arc<GatewayConnections>,
}

impl tokio::io::AsyncRead for TrackedStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for TrackedStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl Drop for TrackedStream {
    fn drop(&mut self) {
        self.connections.remove(self.id);
    }
}

struct TrackedListener {
    inner: std::sync::Arc<tokio::net::TcpListener>,
    connections: std::sync::Arc<GatewayConnections>,
}

impl axum::serve::Listener for TrackedListener {
    type Io = TrackedStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => {
                    let id = self.connections.register(&stream);
                    return (
                        TrackedStream {
                            inner: stream,
                            id: id.unwrap_or(u64::MAX),
                            connections: self.connections.clone(),
                        },
                        addr,
                    );
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

struct GatewayListener {
    task: tokio::task::JoinHandle<()>,
    drain: tokio::sync::oneshot::Sender<()>,
    drain_timeout: Duration,
    #[cfg(target_os = "macos")]
    socket: std::sync::Arc<tokio::net::TcpListener>,
    done: mpsc::Receiver<()>,
    waitable: bool,
    connections: std::sync::Arc<GatewayConnections>,
}

impl GatewayListener {
    async fn finish(mut self) {
        let _ = self.drain.send(());
        if tokio::time::timeout(self.drain_timeout, &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            self.connections.shutdown_all();
        }
    }

    fn stop(self) {
        self.task.abort();
        self.connections.shutdown_all();
        if !self.waitable {
            return;
        }
        let wait = || {
            let _ = self.done.recv_timeout(STOP_WAIT);
        };
        if let Ok(handle) = Handle::try_current()
            && matches!(handle.runtime_flavor(), RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(wait);
        } else if Handle::try_current().is_err() {
            wait();
        }
        // The accept loop could have registered one more socket between the
        // first pass and its cancellation.
        self.connections.shutdown_all();
    }

    fn is_alive(&self) -> bool {
        !self.task.is_finished()
    }
}

#[derive(Default)]
struct State {
    listener: Option<GatewayListener>,
    prepared: Option<tokio::net::TcpListener>,
    effective_port: u16,
    port_conflict: Option<u16>,
    transitioning: bool,
    foreign_probe: Option<(Instant, bool)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SupervisionAction {
    Start,
    Restart,
}

#[derive(Default)]
struct Supervision {
    unhealthy_since: Option<Instant>,
    failed_attempts: u32,
    retry_at: Option<Instant>,
}

impl Supervision {
    fn reset(&mut self) {
        self.unhealthy_since = None;
        self.failed_attempts = 0;
        self.retry_at = None;
    }

    fn action(&mut self, state: &str, now: Instant) -> Option<SupervisionAction> {
        if state == "running" || state == "starting" {
            self.reset();
            return None;
        }
        if state == "unhealthy" {
            let since = *self.unhealthy_since.get_or_insert(now);
            if now.saturating_duration_since(since) < RECOVERY_PATIENCE {
                return None;
            }
        } else if state != "stopped" {
            self.unhealthy_since = None;
            return None;
        }
        if self.retry_at.is_some_and(|at| now < at) {
            return None;
        }
        Some(if state == "unhealthy" {
            SupervisionAction::Restart
        } else {
            SupervisionAction::Start
        })
    }

    fn succeeded(&mut self) {
        self.reset();
    }

    fn failed(&mut self, now: Instant) {
        self.failed_attempts = self.failed_attempts.saturating_add(1);
        let index = (self.failed_attempts as usize).clamp(1, RECOVERY_RETRY.len()) - 1;
        self.retry_at = Some(now + Duration::from_secs(RECOVERY_RETRY[index]));
        if self.unhealthy_since.is_some() {
            self.unhealthy_since = Some(now);
        }
    }
}

pub(crate) struct Runtime {
    address: IpAddr,
    configured_port: u16,
    state: Mutex<State>,
    supervision: Mutex<Supervision>,
    transition: Mutex<()>,
    #[cfg(target_os = "macos")]
    pub(crate) active_messages: tokio::sync::watch::Sender<()>,
}

impl Runtime {
    pub(crate) fn new(address: IpAddr, configured_port: u16) -> Self {
        Self {
            address,
            configured_port,
            state: Mutex::new(State {
                effective_port: configured_port,
                ..State::default()
            }),
            supervision: Mutex::default(),
            transition: Mutex::new(()),
            #[cfg(target_os = "macos")]
            active_messages: tokio::sync::watch::Sender::new(()),
        }
    }

    pub(crate) fn transition_guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.transition.lock().unwrap()
    }

    pub(crate) fn initialize(&self, app: &Shared, inherited: Option<TcpListener>) {
        let wants_running = app
            .gateway_running
            .load(std::sync::atomic::Ordering::Acquire);
        if let Some(listener) = inherited {
            match to_tokio_listener(listener) {
                Ok(listener) => {
                    let port = listener.local_addr().map(|addr| addr.port()).unwrap_or(0);
                    if port != 0 {
                        self.set_effective_port(app, port);
                    }
                    if wants_running {
                        self.state.lock().unwrap().prepared = Some(listener);
                        let _ = self.start(app);
                    } else {
                        let mut state = self.state.lock().unwrap();
                        state.prepared = Some(listener);
                        state.port_conflict = None;
                    }
                }
                Err(error) => {
                    app.gateway_running
                        .store(false, std::sync::atomic::Ordering::Release);
                    set_failure(app, Some(error.to_string()));
                }
            }
            return;
        }
        if wants_running {
            let _ = self.start(app);
            return;
        }
        if self.configured_port == 0 {
            if let Ok(listener) = TcpListener::bind(SocketAddr::new(self.address, 0)) {
                if let Ok(addr) = listener.local_addr() {
                    self.set_effective_port(app, addr.port());
                }
            }
        } else {
            let _ = self.refresh_port_conflict();
        }
    }

    pub(crate) fn port(&self) -> u16 {
        self.state.lock().unwrap().effective_port
    }

    pub(crate) fn port_conflict(&self) -> Option<u16> {
        self.refresh_port_conflict()
    }

    pub(crate) fn port_conflict_json(&self) -> serde_json::Value {
        match self.port_conflict() {
            Some(port) => serde_json::json!({"port": port}),
            None => serde_json::Value::Null,
        }
    }

    /// State of the gateway owned by this process. Internal callers must not
    /// probe, or mistake an unrelated listener for, the configured gateway.
    pub(crate) fn owned_state(&self, app: &App) -> &'static str {
        self.gateway_state(app, false)
    }

    pub(crate) fn state(&self, app: &App) -> &'static str {
        self.gateway_state(app, true)
    }

    fn gateway_state(&self, app: &App, probe_foreign: bool) -> &'static str {
        let state = self.state.lock().unwrap();
        if state.transitioning {
            return "starting";
        }
        if app
            .gateway_running
            .load(std::sync::atomic::Ordering::Acquire)
        {
            if state
                .listener
                .as_ref()
                .is_some_and(GatewayListener::is_alive)
            {
                "running"
            } else {
                "unhealthy"
            }
        } else if !probe_foreign {
            "stopped"
        } else {
            let now = Instant::now();
            let healthy = if let Some((_, healthy)) = state
                .foreign_probe
                .filter(|(checked, _)| now.duration_since(*checked) < Duration::from_secs(1))
            {
                healthy
            } else {
                let port = state.effective_port;
                drop(state);
                let healthy = port != 0 && foreign_listener_is_healthy(self.address, port);
                self.state.lock().unwrap().foreign_probe = Some((Instant::now(), healthy));
                healthy
            };
            if healthy { "unknown" } else { "stopped" }
        }
    }

    fn refresh_port_conflict(&self) -> Option<u16> {
        let mut state = self.state.lock().unwrap();
        if state.listener.is_some() || state.prepared.is_some() {
            state.port_conflict = None;
            return None;
        }
        let port = state.effective_port;
        if port == 0 {
            state.port_conflict = None;
            return None;
        }
        let conflict = match TcpListener::bind(SocketAddr::new(self.address, port)) {
            Ok(listener) => {
                drop(listener);
                None
            }
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => Some(port),
            Err(_) => state.port_conflict,
        };
        state.port_conflict = conflict;
        conflict
    }

    pub(crate) fn start(&self, app: &Shared) -> Result<(), Failure> {
        let mut state = self.state.lock().unwrap();
        if state
            .listener
            .as_ref()
            .is_some_and(GatewayListener::is_alive)
        {
            state.port_conflict = None;
            set_running(app, true);
            set_failure(app, None);
            return Ok(());
        }
        // A finished server task still leaves its handle in the slot.  It is
        // an unhealthy owned listener, not a reason for `start` to report the
        // old process as already running.
        if state.listener.is_some() {
            state.listener = None;
        }
        let listener = if let Some(prepared) = state.prepared.take() {
            Ok(prepared)
        } else {
            let port = if self.configured_port == 0 {
                state.effective_port
            } else {
                self.configured_port
            };
            bind_tokio(self.address, port)
        };
        let listener = match listener {
            Ok(listener) => listener,
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                let port = if state.effective_port == 0 {
                    self.configured_port
                } else {
                    state.effective_port
                };
                state.port_conflict = Some(port);
                set_running(app, false);
                set_failure(app, None);
                return Err(PORT_OCCUPIED);
            }
            Err(error) => {
                state.port_conflict = None;
                set_running(app, false);
                set_failure(app, Some(error.to_string()));
                return Err(SERVICE_ERROR);
            }
        };
        let port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(error) => {
                set_running(app, false);
                set_failure(app, Some(error.to_string()));
                return Err(SERVICE_ERROR);
            }
        };
        match spawn_listener(app, listener) {
            Ok(listener) => {
                state.listener = Some(listener);
                state.effective_port = port;
                state.port_conflict = None;
                set_running(app, true);
                set_failure(app, None);
                set_endpoint(app, self.address, port);
                Ok(())
            }
            Err(error) => {
                set_running(app, false);
                set_failure(app, Some(error.to_string()));
                Err(SERVICE_ERROR)
            }
        }
    }

    fn take_listener(&self) -> Option<GatewayListener> {
        let mut state = self.state.lock().unwrap();
        state.prepared.take();
        state.port_conflict = None;
        state.listener.take()
    }

    pub(crate) fn stop_internal(&self, app: &Shared) -> Result<(), Failure> {
        if let Some(listener) = self.take_listener() {
            listener.stop();
        }
        set_running(app, false);
        set_failure(app, None);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(crate) async fn prepare_update(&self, runtime: &std::path::Path) {
        let path = runtime.join(format!("dev-loop-{}.sock", std::process::id()));
        if !path.exists() {
            return;
        }
        let socket = {
            let state = self.state.lock().unwrap();
            let Some(listener) = &state.listener else {
                return;
            };
            listener.socket.clone()
        };
        let offer = tokio::task::spawn_blocking(move || handoff::offer(&path, &socket));
        if let Err(err) = offer.await.expect("listener handoff task panicked") {
            eprintln!("Could not pass the gateway listener to dev-loop: {err}");
            return;
        }
        // Keep accepting requests while Messages bodies finish. Only the final
        // shutdown queues new connections on the shared listening socket.
        let _ = tokio::time::timeout(DRAIN_TIMEOUT - HANDOFF_DRAIN, self.active_messages.closed())
            .await;
        if let Some(listener) = self.state.lock().unwrap().listener.as_mut() {
            listener.drain_timeout = HANDOFF_DRAIN;
        }
    }

    pub(crate) async fn shutdown(&self, app: &Shared) {
        // On process exit the supervisor has stopped. Finish accepted HTTP
        // response bodies, including requests still waiting for a first frame.
        if let Some(listener) = self.take_listener() {
            listener.finish().await;
        }
        set_running(app, false);
        set_failure(app, None);
        crate::core::Core::persist_shutdown_metadata(app, "app_exit");
    }

    pub(crate) fn restart(&self, app: &Shared) -> Result<(), Failure> {
        self.stop_internal(app)?;
        self.start(app)
    }

    pub(crate) fn reclaim(&self, app: &Shared) -> Result<(), Failure> {
        if self.state.lock().unwrap().listener.is_some() {
            return Ok(());
        }
        match self.start(app) {
            Ok(()) => return Ok(()),
            Err(PORT_OCCUPIED) => {}
            Err(error) => return Err(error),
        }
        let port = self.port();
        let pids = listening_pids(port);
        let self_pid = std::process::id();
        let targets = pids
            .as_deref()
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(|pid| *pid > 1 && *pid != self_pid)
            .collect::<Vec<_>>();
        if targets.is_empty() {
            set_running(app, false);
            set_failure(app, None);
            return Err(PORT_UNIDENTIFIED);
        }
        for pid in &targets {
            signal_pid(*pid, libc::SIGTERM);
        }
        if wait_for_port(self, app, RECLAIM_GRACE) {
            return Ok(());
        }
        for pid in &targets {
            signal_pid(*pid, libc::SIGKILL);
        }
        if wait_for_port(self, app, RECLAIM_GRACE) {
            return Ok(());
        }
        set_running(app, false);
        Err(SERVICE_ERROR)
    }

    fn set_effective_port(&self, app: &App, port: u16) {
        self.state.lock().unwrap().effective_port = port;
        set_endpoint(app, self.address, port);
    }
}

fn set_endpoint(app: &App, address: IpAddr, port: u16) {
    *app.proxy_endpoint.lock().unwrap() = format!("http://{}/v1", SocketAddr::new(address, port));
}

/// One supervision pass, matching Core's original recovery policy: a stopped
/// service is started when the persisted intent still says running, while an
/// unhealthy owned listener gets the full 90-second patience before it is
/// replaced. A pause after each failed attempt comes from the shared retry
/// ladder. The in-process gateway replaces the original child process here;
/// the user-visible state and retry rules stay the same.
pub(crate) fn supervise_once(app: &Shared) -> (crate::activity::Outcome, serde_json::Value) {
    use crate::activity::Outcome;
    use serde_json::json;

    let now = Instant::now();
    let mut core = app.core.lock().unwrap();
    let transition = app.service.transition_guard();
    if app.runtime.join("service-stopped").is_file() || core.service_intent_is_stopped() {
        app.service.supervision.lock().unwrap().reset();
        return (Outcome::Skipped, json!({}));
    }
    let previous = app.service.state(app);
    let action = app
        .service
        .supervision
        .lock()
        .unwrap()
        .action(previous, now);
    let Some(action) = action else {
        return (Outcome::Skipped, json!({}));
    };
    let operation = match action {
        SupervisionAction::Start => "start",
        SupervisionAction::Restart => "restart",
    };
    if let Err(error) = app.activity.reset_transient_routing_state() {
        app.service
            .supervision
            .lock()
            .unwrap()
            .failed(Instant::now());
        return (
            Outcome::Failed,
            json!({
                "phase":operation,
                "previous_state":previous,
                "state":previous,
                "message":error.1
            }),
        );
    }

    // Publish the transition before touching the listener.  This is the same
    // snapshot transition the original Core emits from its recovery pass: a
    // window must see `starting` instead of the failure being repaired.
    app.service.state.lock().unwrap().transitioning = true;
    core.advance_projection_revision();
    let transition_revision = core.rev;
    let _ = core.persist_metadata(app);
    drop(core);
    app.activity.publish(transition_revision, "service");

    let result = match action {
        SupervisionAction::Start => app.service.start(app),
        SupervisionAction::Restart => app.service.restart(app),
    };
    app.service.state.lock().unwrap().transitioning = false;
    let (outcome, detail) = match result {
        Ok(()) => {
            app.service.supervision.lock().unwrap().succeeded();
            (
                Outcome::Succeeded,
                json!({"phase":operation,"previous_state":previous,"state":"running"}),
            )
        }
        Err(error) => {
            app.service
                .supervision
                .lock()
                .unwrap()
                .failed(Instant::now());
            (
                Outcome::Failed,
                json!({
                    "phase":operation,
                    "previous_state":previous,
                    "state":app.service.state(app),
                    "message":error.1
                }),
            )
        }
    };
    // Release the transition before taking the Core lock again.  Manual
    // service dispatch takes the Core lock first and then this guard, so
    // keeping the guard here across the re-lock would invert that order.
    drop(transition);
    let mut core = app.core.lock().unwrap();
    core.advance_projection_revision();
    let settled_revision = core.rev;
    let _ = core.persist_metadata(app);
    drop(core);
    app.activity.publish(settled_revision, "service");
    (outcome, detail)
}

pub(crate) async fn supervisor(app: Shared, initial_delay: Duration) {
    use crate::activity::TaskId;

    app.activity.scheduled.plan(
        TaskId::ProxySupervision,
        Some(SUPERVISION_INTERVAL),
        Some(tokio::time::Instant::now() + initial_delay),
    );
    let mut delay = initial_delay;
    loop {
        tokio::time::sleep(delay).await;
        app.activity.scheduled.begin(TaskId::ProxySupervision);
        let (outcome, detail) = supervise_once(&app);
        app.activity
            .scheduled
            .finish(TaskId::ProxySupervision, outcome, detail);
        delay = SUPERVISION_INTERVAL;
        app.activity.scheduled.plan(
            TaskId::ProxySupervision,
            Some(SUPERVISION_INTERVAL),
            Some(tokio::time::Instant::now() + delay),
        );
    }
}

pub(crate) fn clear_supervisor_plan(app: &Shared) {
    app.activity
        .scheduled
        .plan(crate::activity::TaskId::ProxySupervision, None, None);
}

fn set_running(app: &App, running: bool) {
    app.gateway_running
        .store(running, std::sync::atomic::Ordering::Release);
}

fn set_failure(app: &App, failure: Option<String>) {
    if let Ok(mut slot) = app.start_failure.lock() {
        *slot = failure;
    }
}

fn bind_tokio(address: IpAddr, port: u16) -> io::Result<tokio::net::TcpListener> {
    let listener = TcpListener::bind(SocketAddr::new(address, port))?;
    to_tokio_listener(listener)
}

fn to_tokio_listener(listener: TcpListener) -> io::Result<tokio::net::TcpListener> {
    listener.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(listener)
}

fn spawn_listener(app: &Shared, listener: tokio::net::TcpListener) -> io::Result<GatewayListener> {
    let handle = Handle::try_current().map_err(io::Error::other)?;
    let waitable = matches!(handle.runtime_flavor(), RuntimeFlavor::MultiThread);
    let (done_tx, done) = mpsc::channel();
    let router = crate::gateway_router(app.clone());
    let connections = std::sync::Arc::new(GatewayConnections::default());
    let listener = std::sync::Arc::new(listener);
    let tracked = TrackedListener {
        inner: listener.clone(),
        connections: connections.clone(),
    };
    // `ConnectInfo<SocketAddr>` is implemented for the `TapIo` listener
    // wrapper, not for an arbitrary `Listener`.
    let tracked = axum::serve::ListenerExt::tap_io(tracked, |_| {});
    let (drain, shutdown) = tokio::sync::oneshot::channel();
    let task = handle.spawn(async move {
        let _done = done_tx;
        let _ = axum::serve(
            tracked,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown.await;
        })
        .await;
    });
    Ok(GatewayListener {
        task,
        drain,
        drain_timeout: DRAIN_TIMEOUT,
        #[cfg(target_os = "macos")]
        socket: listener,
        done,
        waitable,
        connections,
    })
}

fn wait_for_port(runtime: &Runtime, app: &Shared, grace: Duration) -> bool {
    let dead_line = std::time::Instant::now() + grace;
    loop {
        if runtime.start(app).is_ok() {
            return true;
        }
        if runtime.state.lock().unwrap().port_conflict.is_none() {
            return false;
        }
        if std::time::Instant::now() >= dead_line {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn foreign_listener_is_healthy(address: IpAddr, port: u16) -> bool {
    let deadline_connect = Duration::from_millis(150);
    let Ok(mut stream) =
        std::net::TcpStream::connect_timeout(&SocketAddr::new(address, port), deadline_connect)
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(deadline_connect));
    let _ = stream.set_write_timeout(Some(deadline_connect));
    if stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut response = [0_u8; 128];
    let Ok(read) = stream.read(&mut response) else {
        return false;
    };
    let line_end = response[..read]
        .windows(2)
        .position(|window| window == b"\r\n")
        .unwrap_or(read);
    let status = std::str::from_utf8(&response[..line_end]).unwrap_or_default();
    status
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .is_some_and(|code| (200..300).contains(&code))
}

#[cfg(unix)]
fn signal_pid(pid: u32, signal: libc::c_int) {
    // SAFETY: kill only accepts an integer pid and signal; selection is bounded
    // above to processes reported as listening on this installation's port.
    unsafe {
        libc::kill(pid as libc::pid_t, signal);
    }
}

#[cfg(not(unix))]
fn signal_pid(_pid: u32, _signal: i32) {}

#[cfg(unix)]
fn listening_pids(port: u16) -> Option<Vec<u32>> {
    let output = Command::new("lsof")
        .args(["-nP", "-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
        .output()
        .ok()?;
    if !output.status.success() && output.status.code() != Some(1) {
        return None;
    }
    let pids = String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .collect::<Vec<_>>();
    Some(pids)
}

#[cfg(not(unix))]
fn listening_pids(_port: u16) -> Option<Vec<u32>> {
    None
}

#[cfg(test)]
mod supervision_tests {
    use super::*;

    #[test]
    fn unhealthy_requires_the_original_patience_before_restart() {
        let start = Instant::now();
        let mut state = Supervision::default();
        assert_eq!(state.action("unhealthy", start), None);
        assert_eq!(
            state.action("unhealthy", start + Duration::from_secs(89)),
            None
        );
        assert_eq!(
            state.action("unhealthy", start + Duration::from_secs(90)),
            Some(SupervisionAction::Restart)
        );
    }

    #[test]
    fn a_running_probe_clears_patience_attempts_and_retry() {
        let start = Instant::now();
        let mut state = Supervision::default();
        assert_eq!(state.action("unhealthy", start), None);
        assert_eq!(
            state.action("running", start + Duration::from_secs(20)),
            None
        );
        assert!(state.unhealthy_since.is_none());
        assert_eq!(state.failed_attempts, 0);
        assert!(state.retry_at.is_none());
    }

    #[test]
    fn a_foreign_listener_is_left_alone() {
        let now = Instant::now();
        let mut state = Supervision::default();
        assert_eq!(state.action("unknown", now), None);
        assert_eq!(
            state.action("unknown", now + Duration::from_secs(600)),
            None
        );
    }

    #[test]
    fn failed_recovery_uses_the_original_retry_ladder() {
        let start = Instant::now();
        let mut state = Supervision::default();
        assert_eq!(
            state.action("stopped", start),
            Some(SupervisionAction::Start)
        );
        state.failed(start);
        assert_eq!(state.retry_at, Some(start + Duration::from_secs(15)));
        assert_eq!(
            state.action("stopped", start + Duration::from_secs(14)),
            None
        );
        assert_eq!(
            state.action("stopped", start + Duration::from_secs(15)),
            Some(SupervisionAction::Start)
        );
        state.failed(start + Duration::from_secs(15));
        assert_eq!(state.retry_at, Some(start + Duration::from_secs(15 + 60)));
        state.failed(start + Duration::from_secs(75));
        assert_eq!(state.retry_at, Some(start + Duration::from_secs(75 + 180)));
        state.failed(start + Duration::from_secs(255));
        assert_eq!(state.retry_at, Some(start + Duration::from_secs(255 + 300)));
        state.failed(start + Duration::from_secs(555));
        assert_eq!(state.retry_at, Some(start + Duration::from_secs(555 + 300)));
    }

    #[test]
    fn a_failed_replacement_gets_a_fresh_unhealthy_window() {
        let start = Instant::now();
        let due = start + Duration::from_secs(90);
        let mut state = Supervision::default();
        assert_eq!(state.action("unhealthy", start), None);
        assert_eq!(
            state.action("unhealthy", due),
            Some(SupervisionAction::Restart)
        );
        state.failed(due);
        assert_eq!(state.unhealthy_since, Some(due));
        assert_eq!(
            state.action("unhealthy", due + Duration::from_secs(89)),
            None
        );
        assert_eq!(
            state.action("unhealthy", due + Duration::from_secs(90)),
            Some(SupervisionAction::Restart)
        );
    }
}
