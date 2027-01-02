//! Ownership regressions through the real delivery body, with in-memory upstreams.
//! These prove deterministic release, not allocator/RSS or installed-app behavior.

use super::{
    AnnouncedResponse, Delivery, StreamingRetry, StreamingRetryCallback, StreamingRetrySlot,
    Timers, deliver,
};
use crate::{Shared, concurrency::Slots, config::Config, wire::Wire};
use axum::{
    body::{Body, Bytes},
    response::IntoResponse,
};
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex, RwLock, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

const MODEL: &str = "memory-fixture";
const ORIGINAL: &str = "memory-original";
const RETRY: &str = "memory-retry";

pub(crate) fn isolated_app() -> (tempfile::TempDir, Shared) {
    // Do not let launcher overrides redirect these fixtures to real user files.
    // No process-global environment or runtime-path configuration is mutated.
    for name in [
        "YOUNG_ROUTER_RUNTIME_SETTINGS_FILE",
        "YOUNG_ROUTER_LANGUAGE_FILE",
        "YOUNG_ROUTER_HOST_PROXY_KEY_FILE",
        crate::launcher_settings::RECENT_REQUESTS_LOG_ENV,
        crate::launcher_settings::DEPLOYMENT_COOLDOWN_FILE_ENV,
        crate::launcher_settings::ROUTE_RECOVERY_STATE_FILE_ENV,
        crate::launcher_settings::SESSION_DEPLOYMENT_AFFINITY_FILE_ENV,
    ] {
        assert!(
            std::env::var_os(name).is_none_or(|value| value.is_empty()),
            "unset {name} before running the isolated delivery tests"
        );
    }
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let raw =
        "general_settings: {master_key: memory-fixture-only}\nproviders: {}\nmodel_list: []\n";
    let config = Config::parse(raw).unwrap();
    let core = crate::core::Core::new(raw.into(), None);
    let core_head = core.head_revision();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let file = path.join("config.yaml");
    // Delivery only needs a Shared and a permit. No listener, managed worker,
    // configured deployment, client reconciliation, or background task is started.
    let app = Arc::new(crate::App {
        config: Arc::new(RwLock::new(Arc::new(config))),
        settings: crate::runtime::Runtime::open(path).unwrap(),
        language: Mutex::new(crate::language::Language::open(path).unwrap()),
        client: client.clone(),
        search_client: client,
        admin: crate::admin::Admin::open(path, None, false).unwrap(),
        activity: crate::activity::Activity::new(path),
        videos: Default::default(),
        resources: crate::resources::Resources::open(path).unwrap(),
        relay_sessions: Default::default(),
        relay_http: crate::relay::remote::RelayHttp::open(&file).unwrap(),
        browser_captures: Default::default(),
        maintenance: Default::default(),
        relay_edits: Default::default(),
        model_list_plugin_edits: Default::default(),
        home: path.join("clients"),
        antigravity_bridge: Mutex::new(crate::antigravity_runtime::Status {
            enabled: false,
            service: String::new(),
        }),
        web_assets: path.join("web"),
        core: crate::core::CoreLock::new(core),
        core_head,
        snapshot_view: RwLock::new(None),
        web_url: Default::default(),
        workbuddy: Default::default(),
        our_free_model: Default::default(),
        provider_auth: crate::provider_auth::Runtime::open(path).unwrap(),
        affinity: crate::affinity::Store::open(path),
        proxy_endpoint: Mutex::new(String::new()),
        service: crate::service::Runtime::new("127.0.0.1".parse().unwrap(), 0),
        gateway_running: false.into(),
        start_failure: Mutex::new(None),
        desktop_control: None,
        #[cfg(feature = "desktop")]
        desktop_shutdown: Default::default(),
        shutdown: Default::default(),
        file,
        runtime: path.to_owned(),
    });
    (root, app)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_authenticated_ipc_replays_one_blocked_core_write() {
    use axum::{
        extract::State,
        http::{HeaderMap, HeaderValue, StatusCode, header},
    };

    let (root, app) = isolated_app();
    std::fs::write(
        &app.file,
        "general_settings: {master_key: memory-fixture-only}\nproviders: {}\nmodel_list: []\n",
    )
    .unwrap();
    let endpoint = root.path().join("endpoint.json");
    app.admin
        .bootstrap(&endpoint, "127.0.0.1:0".parse().unwrap())
        .unwrap();
    let bootstrap: Value = serde_json::from_slice(&std::fs::read(endpoint).unwrap()).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!(
            "Bearer {}",
            bootstrap["bootstrap_token"].as_str().unwrap()
        ))
        .unwrap(),
    );
    let hello = crate::admin::hello(State(app.clone()), headers, Bytes::new()).await;
    assert_eq!(hello.status(), StatusCode::OK);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!(
            "Bearer {}",
            hello.headers()["X-LiteLLM-Core-Session"].to_str().unwrap()
        ))
        .unwrap(),
    );
    let request = Bytes::from(
        serde_json::to_vec(&json!({
            "protocol_version": 1,
            "request_id": "cancelled-authenticated-write",
            "method": "dispatch",
            "params": {
                "revision": 0,
                "action": {
                    "domain": "runtime",
                    "type": "patch",
                    "payload": {"values": {"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS": "21"}}
                }
            }
        }))
        .unwrap(),
    );
    let denied = crate::admin::ipc(State(app.clone()), HeaderMap::new(), request.clone()).await;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    // Block the real Core write, not a mocked journal operation. Polling and
    // dropping the authenticated handler models its HTTP waiter being cancelled.
    let core = app.core.lock().unwrap();
    assert_eq!(core.rev, 0);
    let mut original = Box::pin(crate::admin::ipc(
        State(app.clone()),
        headers.clone(),
        request.clone(),
    ));
    assert!(futures_util::poll!(&mut original).is_pending());
    tokio::task::yield_now().await;
    drop(original);
    let mut retry = Box::pin(crate::admin::ipc(
        State(app.clone()),
        headers.clone(),
        request.clone(),
    ));
    assert!(futures_util::poll!(&mut retry).is_pending());
    drop(core);

    let response = tokio::time::timeout(Duration::from_secs(10), retry)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let first = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let result: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(result["request_id"], "cancelled-authenticated-write");
    assert_eq!(result["ok"], true);
    assert_eq!(result["result"]["revision"], 1);
    assert_eq!(app.core.lock().unwrap().rev, 1);

    let replay = crate::admin::ipc(State(app.clone()), headers, request).await;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(replay.into_body(), 1024 * 1024)
            .await
            .unwrap(),
        first
    );
    assert_eq!(
        app.core.lock().unwrap().rev,
        1,
        "same ID must not repeat the real write"
    );
}

#[derive(Clone, Default)]
struct UpstreamProbe {
    polls: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
}

struct Upstream {
    frames: VecDeque<Bytes>,
    open: bool,
    probe: UpstreamProbe,
}

impl Stream for Upstream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.probe.polls.fetch_add(1, Ordering::SeqCst);
        match self.frames.pop_front() {
            Some(frame) => Poll::Ready(Some(Ok(frame))),
            None if self.open => Poll::Pending,
            None => Poll::Ready(None),
        }
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.probe.drops.fetch_add(1, Ordering::SeqCst);
    }
}

fn upstream(frames: Vec<Bytes>, open: bool, probe: &UpstreamProbe) -> reqwest::Response {
    let response = axum::http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(reqwest::Body::wrap_stream(Upstream {
            frames: frames.into(),
            open,
            probe: probe.clone(),
        }))
        .unwrap();
    reqwest::Response::from(response)
}

fn frame(value: Value) -> Bytes {
    format!(
        "event: {}\ndata: {value}\n\n",
        value["type"].as_str().unwrap()
    )
    .into()
}

fn visible() -> Bytes {
    frame(json!({
        "type": "response.output_text.delta",
        "item_id": "msg_memory",
        "output_index": 0,
        "content_index": 0,
        "delta": "fixture-visible"
    }))
}

fn messages_tool_use() -> Vec<Bytes> {
    let event = |value: Value| Bytes::from(crate::messages_web_search::sse_block(&value));
    vec![
        event(
            json!({"type":"message_start","message":{"id":"msg_auto","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
        ),
        event(
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_dsml","name":"Bash","input":{}}}),
        ),
        event(
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ls\"}"}}),
        ),
        event(json!({"type":"content_block_stop","index":0})),
        event(
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":3}}),
        ),
        event(json!({"type":"message_stop"})),
    ]
}

#[tokio::test]
async fn messages_delivery_answers_claude_server_review_only_when_switched_on() {
    let (_root, app) = isolated_app();
    let permits = Arc::new(Slots::new(Some(4)));
    let _ = std::fs::remove_file(app.home.join(".claude/settings.json"));
    let make = |name: &'static str| -> StreamingRetry {
        Arc::new(move |_route, _payload| {
            Box::pin(async move {
                (
                    axum::http::Response::builder()
                        .status(200)
                        .body(Body::empty())
                        .unwrap(),
                    Some(name.to_owned()),
                )
            })
        })
    };
    for enabled in [true, false] {
        let mut delivery = delivery(
            app.clone(),
            json!({"model": MODEL, "messages": [], "stream": true}),
            &permits,
            ORIGINAL,
            [make(ORIGINAL), make(ORIGINAL)],
        );
        delivery.wire = Wire::Messages;
        delivery.client_wire = Wire::Messages;
        delivery.require_answer = false;
        delivery.claude_server_review = enabled;
        let probe = UpstreamProbe::default();
        let raw = axum::body::to_bytes(
            delivery.body(upstream(messages_tool_use(), false, &probe), Vec::new()),
            1024 * 1024,
        )
        .await
        .unwrap();
        let events = String::from_utf8(raw.to_vec())
            .unwrap()
            .split("\n\n")
            .filter_map(|block| block.lines().find_map(|line| line.strip_prefix("data:")))
            .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
            .collect::<Vec<_>>();
        let delta = events
            .iter()
            .find(|event| event["type"] == "message_delta")
            .unwrap();
        if enabled {
            assert_eq!(
                delta["delta"]["safeguard_results"][0]["status"]["tool_uses"]["toolu_dsml"]["outcome"],
                "not_flagged",
                "{delta}"
            );
        } else {
            assert!(delta["delta"].get("safeguard_results").is_none(), "{delta}");
        }
    }
}

fn completed() -> Bytes {
    frame(json!({
        "type": "response.completed",
        "response": {
            "id": "resp_memory",
            "object": "response",
            "status": "completed",
            "output": [{
                "id": "msg_memory",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": "fixture-visible", "annotations": []}]
            }]
        }
    }))
}

fn delivery(
    app: Shared,
    request: Value,
    permits: &Arc<Slots>,
    route: &str,
    callbacks: [StreamingRetry; 2],
) -> Delivery {
    let [streaming, system_prompt] = callbacks;
    Delivery {
        app,
        request_log: None,
        announced_response: None,
        model: MODEL.into(),
        compact: false,
        order: 0.0,
        wire: Wire::Responses,
        client_wire: Wire::Responses,
        bridge: None,
        permit: permits.try_acquire_owned().unwrap(),
        timers: Timers::default(),
        require_answer: true,
        allow_reasoning: false,
        codex: false,
        codex_desktop: false,
        required_call_choice: None,
        trailing_progress: 0,
        progress_loop_checkpoint: false,
        lifecycle_choices: Default::default(),
        tool_search_recovery: false,
        handoff_trailing: 0,
        handoff_goal_context: false,
        trace_context: json!({"model": MODEL}),
        trace_request: json!({"model": MODEL, "stream": true}),
        route_key: Value::Null,
        fast_tier_service_tier: None,
        web_search_request: request,
        messages_search_blocks: Vec::new(),
        claude_server_review: false,
        affinity_session: None,
        route_id: route.into(),
        replayed_reasoning: Vec::new(),
        tool_history: None,
        input_token_floor: None,
        input_token_upper_bound: None,
        output_budget: None,
        audio: None,
        antigravity: None,
        empty_chat_stop: false,
        streaming_retry: Some(streaming),
        system_prompt: None,
        system_prompt_retry: Some(system_prompt),
        gemini_sse: false,
        native_gemini: false,
        generation: None,
        workbuddy_chat: false,
        workbuddy_paid_notice: None,
    }
}

struct OwnershipProbe {
    app: Weak<crate::App>,
    request: Weak<Value>,
    callbacks: [Weak<StreamingRetryCallback>; 2],
    slots: [Arc<StreamingRetrySlot>; 2],
    permits: [Arc<Slots>; 2],
    calls: [Arc<AtomicUsize>; 2],
    retry_upstream: UpstreamProbe,
}

impl OwnershipProbe {
    fn assert_live(&self) {
        assert!(self.app.upgrade().is_some());
        assert!(self.request.upgrade().is_some());
        for (callback, slot) in self.callbacks.iter().zip(&self.slots) {
            assert!(callback.upgrade().is_some());
            assert!(slot.get().is_some());
        }
    }

    fn assert_released(&self, retry_calls: usize) {
        assert_eq!(self.calls[0].load(Ordering::SeqCst), retry_calls);
        assert_eq!(self.calls[1].load(Ordering::SeqCst), 0);
        for (callback, slot) in self.callbacks.iter().zip(&self.slots) {
            assert!(
                callback.upgrade().is_none(),
                "body retained a retry callback"
            );
            assert!(
                slot.get().is_none(),
                "an externally held slot retained its callback"
            );
        }
        assert!(
            self.request.upgrade().is_none(),
            "retry graph retained its request"
        );
        assert!(self.app.upgrade().is_none(), "delivery retained Shared");
        for permits in &self.permits {
            assert_eq!(permits.active_count(), Some(0));
        }
        assert_eq!(
            self.retry_upstream.drops.load(Ordering::SeqCst),
            retry_calls
        );
    }
}

fn delivery_graph(app: &Shared, retry_completes: bool) -> (Delivery, OwnershipProbe) {
    let request = Arc::new(json!({"model": MODEL, "input": "x".repeat(64 * 1024), "stream": true}));
    let slots = std::array::from_fn::<_, 2, _>(|_| Arc::new(StreamingRetrySlot::default()));
    let permits = std::array::from_fn::<_, 2, _>(|_| Arc::new(Slots::new(Some(1))));
    let calls = std::array::from_fn::<_, 2, _>(|_| Arc::new(AtomicUsize::new(0)));
    let retry_upstream = UpstreamProbe::default();
    let make_retry = |index: usize| -> StreamingRetry {
        let app = app.clone();
        let request = request.clone();
        let slots = slots.clone();
        let permits = permits[1].clone();
        let calls = calls[index].clone();
        let probe = retry_upstream.clone();
        Arc::new(move |failed_route, body_override| {
            assert_eq!(failed_route, ORIGINAL, "unexpected additional retry");
            assert!(body_override.is_none());
            calls.fetch_add(1, Ordering::SeqCst);
            // Resolve the production weak slots while the outer Delivery owns
            // the roots, then put both callbacks in another real Delivery body.
            let callbacks = slots.each_ref().map(|slot| slot.get().unwrap());
            let child = delivery(
                app.clone(),
                request.as_ref().clone(),
                &permits,
                RETRY,
                callbacks,
            );
            let mut frames = vec![visible()];
            if retry_completes {
                frames.push(completed());
            }
            let body = child.body(upstream(frames, true, &probe), Vec::new());
            let response = ([("content-type", "text/event-stream")], body).into_response();
            Box::pin(async move { (response, Some(RETRY.into())) })
        })
    };
    let callbacks = [make_retry(0), make_retry(1)];
    for (slot, callback) in slots.iter().zip(&callbacks) {
        assert!(slot.set(callback));
    }
    let ownership = OwnershipProbe {
        app: Arc::downgrade(app),
        // This is the request actually captured by the retry dispatcher. The
        // separate Arc<Value> created inside body() is private to that stream.
        request: Arc::downgrade(&request),
        callbacks: callbacks.each_ref().map(Arc::downgrade),
        slots,
        permits: permits.clone(),
        calls,
        retry_upstream,
    };
    let initial = delivery(
        app.clone(),
        request.as_ref().clone(),
        &permits[0],
        ORIGINAL,
        callbacks,
    );
    (initial, ownership)
}

async fn collect(body: Body) -> String {
    let raw = tokio::time::timeout(
        Duration::from_secs(2),
        axum::body::to_bytes(body, 1024 * 1024),
    )
    .await
    .expect("delivery did not finish at its terminal event")
    .unwrap();
    let text = String::from_utf8(raw.to_vec()).unwrap();
    assert!(text.contains("fixture-visible"));
    assert_eq!(text.matches("event: response.completed\n").count(), 1);
    assert!(!text.contains("event: response.failed\n"));
    text
}

#[tokio::test]
async fn unpolled_delivery_releases_request_and_callbacks() {
    let (_root, app) = isolated_app();
    let (delivery, ownership) = delivery_graph(&app, true);
    let probe = UpstreamProbe::default();
    let body = delivery.body(
        upstream(vec![visible(), completed()], true, &probe),
        Vec::new(),
    );
    drop(app);
    ownership.assert_live();
    assert_eq!(ownership.permits[0].active_count(), Some(1));
    assert_eq!(probe.polls.load(Ordering::SeqCst), 0);
    drop(body);
    ownership.assert_released(0);
    assert_eq!(probe.drops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn terminal_delivery_releases_request_and_callbacks() {
    let (_root, app) = isolated_app();
    let (delivery, ownership) = delivery_graph(&app, true);
    let probe = UpstreamProbe::default();
    let body = delivery.body(
        upstream(vec![visible(), completed()], true, &probe),
        Vec::new(),
    );
    drop(app);
    ownership.assert_live();
    collect(body).await;
    ownership.assert_released(0);
    // The fixture never produces EOF: the real wire terminal must end delivery.
    assert_eq!(probe.polls.load(Ordering::SeqCst), 2);
    assert_eq!(probe.drops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelled_delivery_releases_request_and_callbacks() {
    let (_root, app) = isolated_app();
    let (delivery, ownership) = delivery_graph(&app, false);
    let probe = UpstreamProbe::default();
    let mut body = delivery
        .body(upstream(vec![visible()], true, &probe), Vec::new())
        .into_data_stream();
    drop(app);
    let first = tokio::time::timeout(Duration::from_secs(2), body.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("fixture-visible"));
    assert!(futures_util::poll!(body.next()).is_pending());
    ownership.assert_live();
    assert_eq!(probe.polls.load(Ordering::SeqCst), 2);
    drop(body);
    ownership.assert_released(0);
    assert_eq!(probe.drops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn retry_delivery_releases_nested_bodies_after_terminal() {
    let (_root, app) = isolated_app();
    let (delivery, ownership) = delivery_graph(&app, true);
    let original = UpstreamProbe::default();
    let body = delivery.body(upstream(Vec::new(), false, &original), Vec::new());
    drop(app);
    ownership.assert_live();
    collect(body).await;
    ownership.assert_released(1);
    assert_eq!(original.drops.load(Ordering::SeqCst), 1);
    assert_eq!(ownership.retry_upstream.polls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn retry_delivery_releases_nested_bodies_on_cancellation() {
    let (_root, app) = isolated_app();
    let (delivery, ownership) = delivery_graph(&app, false);
    let original = UpstreamProbe::default();
    let mut body = delivery
        .body(upstream(Vec::new(), false, &original), Vec::new())
        .into_data_stream();
    drop(app);
    let first = tokio::time::timeout(Duration::from_secs(2), body.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("fixture-visible"));
    assert!(futures_util::poll!(body.next()).is_pending());
    ownership.assert_live();
    assert_eq!(ownership.calls[0].load(Ordering::SeqCst), 1);
    assert_eq!(ownership.permits[1].active_count(), Some(1));
    drop(body);
    ownership.assert_released(1);
    assert_eq!(original.drops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn announced_deferred_delivery_releases_unpolled_body_on_drop() {
    let (_root, app) = isolated_app();
    let (delivery, ownership) = delivery_graph(&app, true);
    let probe = UpstreamProbe::default();
    let body = delivery.body(
        upstream(vec![visible(), completed()], true, &probe),
        Vec::new(),
    );
    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    let dispatch = async move {
        wait.await.unwrap();
        ([("content-type", "text/event-stream")], body).into_response()
    };
    let announced = Arc::new(Mutex::new(AnnouncedResponse::default()));
    announced.lock().unwrap().reach_announcement_point();
    let response = deliver(
        Timers::default(),
        Wire::Responses,
        Some(announced),
        MODEL,
        dispatch,
    )
    .await;
    drop(app);
    ownership.assert_live();
    assert_eq!(probe.polls.load(Ordering::SeqCst), 0);
    drop(response);
    assert!(
        release.send(()).is_err(),
        "deferred dispatch survived body disposal"
    );
    ownership.assert_released(0);
    assert_eq!(probe.drops.load(Ordering::SeqCst), 1);
}
