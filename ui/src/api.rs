use eframe::egui;
use serde_json::{Value, json};
use std::time::Duration;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

type Reply = Result<Value, String>;
#[derive(Clone, Copy, Debug, PartialEq)]
enum Purpose {
    Call,
    LiveWrite(u64),
    #[cfg(not(target_arch = "wasm32"))]
    OpenWebPage,
    Language,
    Snapshot,
    Dispatch,
    DispatchNoReply,
    Login,
    Logout,
    Commit,
    Reload,
    Subscribe,
    Event,
}
struct Completion {
    id: u64,
    purpose: Purpose,
    unauthorized: bool,
    subscription_expired: bool,
    event_generation: Option<u64>,
    result: Reply,
}

struct LiveEdit {
    id: u64,
    kind: String,
    payload: Value,
}

struct LiveFlight {
    edit: LiveEdit,
    revision: u64,
    transport: u64,
}

struct LiveReadback {
    id: u64,
    revision: u64,
    after_request: u64,
    result: Value,
}

struct LiveBatch {
    instance: String,
    revision: u64,
    edits: VecDeque<LiveEdit>,
    flight: Option<LiveFlight>,
    readback: Option<LiveReadback>,
}

#[cfg(test)]
struct TestRequest {
    id: u64,
    path: String,
    body: Value,
    purpose: Purpose,
}

struct LanguageChange {
    sent: String,
    selected: String,
}

pub(crate) struct Api {
    pub snapshot: Arc<Value>,
    pub message: Option<(bool, String)>,
    pub login: bool,
    pub epoch: u64,
    pub busy: bool,
    pub committing: bool,
    pub loading: bool,
    ctx: egui::Context,
    origin: String,
    token: Option<String>,
    request_prefix: String,
    seq: u64,
    since: u64,
    snapshot_id: u64,
    event_subscription: bool,
    refresh_pending: bool,
    pending_event_revision: Option<u64>,
    event_generation: Arc<AtomicU64>,
    event_retry_at: Option<web_time::Instant>,
    event_retry_delay: Duration,
    auto_apply_requests: HashMap<u64, String>,
    live_batch: Option<LiveBatch>,
    // The acknowledged write head is not a materialized snapshot. Keep it
    // separate so delayed reads cannot regress state or claim a false projection.
    live_head: Option<(String, u64)>,
    live_recovery_after: Option<u64>,
    live_ids: HashSet<u64>,
    #[cfg(test)]
    test_requests: Option<Vec<TestRequest>>,
    language_pending: Option<LanguageChange>,
    #[cfg(target_arch = "wasm32")]
    browser_language: String,
    system_english: bool,
    tx: mpsc::Sender<Completion>,
    rx: mpsc::Receiver<Completion>,
    replies: HashMap<u64, Reply>,
    discarded_reads: std::collections::HashSet<u64>,
    #[cfg(target_os = "macos")]
    pub(crate) relay_host: Option<crate::RelayHost>,
}
impl Api {
    pub fn context(&self) -> &egui::Context {
        &self.ctx
    }
    pub fn english(&self) -> bool {
        match self.language_choice() {
            Some("en") => true,
            Some("zh-Hans") => false,
            _ => self.system_english,
        }
    }
    pub fn is_web(&self) -> bool {
        self.token.is_none()
    }
    pub fn initial_loading(&self) -> bool {
        self.loading && self.snapshot.is_null()
    }
    pub fn new(
        ctx: egui::Context,
        origin: String,
        token: Option<String>,
        launch: Option<String>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        // Core journals mutations by request ID across tabs and restarts.
        #[cfg(target_arch = "wasm32")]
        let request_prefix = format!(
            "{}-{}",
            web_sys::js_sys::Date::now(),
            web_sys::js_sys::Math::random()
        );
        #[cfg(not(target_arch = "wasm32"))]
        let request_prefix = format!(
            "{}-{}",
            std::process::id(),
            web_time::SystemTime::now()
                .duration_since(web_time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        #[cfg(test)]
        let test_requests = (origin == "http://ui-fixture.invalid").then(Vec::new);
        let mut api = Self {
            snapshot: Arc::new(Value::Null),
            message: None,
            login: false,
            epoch: 0,
            busy: false,
            committing: false,
            loading: true,
            ctx,
            origin,
            token,
            request_prefix,
            seq: 0,
            since: 0,
            snapshot_id: 0,
            event_subscription: false,
            refresh_pending: false,
            pending_event_revision: None,
            event_generation: Arc::new(AtomicU64::new(0)),
            event_retry_at: None,
            event_retry_delay: Duration::from_secs(1),
            auto_apply_requests: HashMap::new(),
            live_batch: None,
            live_head: None,
            live_recovery_after: None,
            live_ids: HashSet::new(),
            #[cfg(test)]
            test_requests,
            language_pending: None,
            #[cfg(target_arch = "wasm32")]
            browser_language: eframe::web::storage::local_storage_get("ui.language")
                .filter(|choice| matches!(choice.as_str(), "en" | "zh-Hans"))
                .unwrap_or_else(|| "system".into()),
            system_english: system_prefers_english(),
            tx,
            rx,
            replies: HashMap::new(),
            discarded_reads: Default::default(),
            #[cfg(target_os = "macos")]
            relay_host: None,
        };
        if let Some(launch) = launch {
            api.busy = true;
            api.send("/web/launch", json!({"launch":launch}), Purpose::Login);
        } else {
            api.refresh()
        }
        api
    }
    pub fn notice(&mut self, msg: impl Into<String>) {
        self.message = Some((false, msg.into()));
    }
    pub fn error(&mut self, msg: impl Into<String>) {
        self.message = Some((true, msg.into()));
    }
    pub fn clear_message(&mut self) {
        self.message = None;
    }
    pub fn take(&mut self, id: u64) -> Option<Reply> {
        let reply = self.replies.remove(&id);
        if reply.is_some() {
            self.live_ids.remove(&id);
        }
        reply
    }
    pub(crate) fn discard_read(&mut self, id: u64) {
        // A logical save ID is not a read ID, even when newer transports finish first.
        if self.live_ids.contains(&id) {
            return;
        }
        if self.replies.remove(&id).is_none() && id > self.since {
            self.discarded_reads.insert(id);
        }
    }
    #[cfg(test)]
    pub(crate) fn insert_test_reply(&mut self, id: u64, result: Result<Value, String>) {
        self.replies.insert(id, result);
    }
    pub fn refresh(&mut self) {
        if self.loading && self.snapshot_id != 0 {
            self.refresh_pending = true;
            return;
        }
        if self.events_enabled() && !self.event_subscription {
            self.subscribe_events();
            return;
        }
        self.loading = true;
        self.snapshot_id = self.rpc("snapshot", json!({}), Purpose::Snapshot);
    }
    fn events_enabled(&self) -> bool {
        cfg!(target_arch = "wasm32") || self.token.is_some()
    }
    fn subscribe_events(&mut self) {
        if self.event_subscription || !self.events_enabled() {
            return;
        }
        self.event_retry_at = None;
        self.event_subscription = true;
        self.rpc(
            "subscribe",
            json!({"topics":["snapshot", "resync"]}),
            Purpose::Subscribe,
        );
    }
    #[cfg(target_os = "macos")]
    pub(crate) fn desktop_relay(&mut self, request: crate::RelayRequest) -> u64 {
        let host = self.relay_host.as_ref().expect("desktop relay host");
        self.seq += 1;
        let id = self.seq;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        host(
            request,
            Box::new(move |result| {
                let _ = tx.send(Completion {
                    id,
                    purpose: Purpose::Call,
                    result,
                    unauthorized: false,
                    subscription_expired: false,
                    event_generation: None,
                });
                ctx.request_repaint();
            }),
        );
        id
    }
    pub fn host(&mut self, path: &str, body: Value) -> u64 {
        self.send(path, body, Purpose::Call)
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn web_address(&self) -> String {
        format!("{}/ui/", self.origin)
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_web_page(&mut self) {
        self.rpc("web_launch_url", json!({}), Purpose::OpenWebPage);
    }
    pub fn ipc(&mut self, method: &str, params: Value) -> u64 {
        self.rpc(method, params, Purpose::Call)
    }
    pub fn login(&mut self, password: String) {
        self.busy = true;
        self.message = None;
        self.send("/web/login", json!({"password":password}), Purpose::Login);
    }
    pub fn logout(&mut self) {
        let error = self.live_error(LiveError::SignedOut);
        self.cancel_live(&error);
        self.busy = true;
        self.send("/web/logout", json!({}), Purpose::Logout);
    }
    pub fn dispatch(&mut self, domain: &str, kind: &str, payload: Value) -> u64 {
        self.dispatch_command(Some(domain), kind, payload, Purpose::Dispatch)
    }
    /// Fire-and-forget commands keep dispatch effects, but have no `take()` owner.
    pub fn dispatch_no_reply(&mut self, domain: Option<&str>, kind: &str, payload: Value) {
        self.dispatch_command(domain, kind, payload, Purpose::DispatchNoReply);
    }
    fn dispatch_command(
        &mut self,
        domain: Option<&str>,
        kind: &str,
        payload: Value,
        purpose: Purpose,
    ) -> u64 {
        let mut action = json!({"type":kind,"payload":payload});
        if let Some(domain) = domain {
            action["domain"] = domain.into();
        }
        self.rpc(
            "dispatch",
            json!({"revision":self.snapshot["revision"],"action":action}),
            purpose,
        )
    }
    pub fn dispatch_apply(&mut self, domain: &str, kind: &str, payload: Value) -> u64 {
        let id = self.dispatch(domain, kind, payload);
        self.auto_apply_requests.insert(id, domain.to_owned());
        id
    }
    /// Keep a reserved logical response ID distinct from IPC IDs for reads and writes.
    fn reserve_live_id(&mut self) -> u64 {
        self.seq += 1;
        let id = self.seq;
        self.live_ids.insert(id);
        id
    }

    fn finish_live(&mut self, id: u64, result: Reply) {
        self.replies.insert(id, result);
    }

    /// Fully formed edits from the main provider/route interface only. Wizards,
    /// imports, secret staging and explicit editors keep their existing lifecycle.
    /// Never apply a domain draft implicitly, rebase a queued edit, or retry a write.
    pub fn dispatch_live(&mut self, kind: &str, payload: Value) -> u64 {
        let id = self.reserve_live_id();
        let error = if self.login || self.busy || self.snapshot.is_null() {
            Some(self.live_error(LiveError::SignedOut))
        } else if self.snapshot["drafts"]["providers_models"]["dirty"] == true {
            Some(self.live_error(LiveError::Draft))
        } else if self.live_recovery_after.is_some() {
            Some(self.live_error(LiveError::Review))
        } else {
            None
        };
        if let Some(error) = error {
            self.finish_live(id, Err(error.clone()));
            self.error(error);
            return id;
        }
        let Some(instance) = self.snapshot["core_instance_id"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
        else {
            let error = self.live_error(LiveError::Review);
            self.finish_live(id, Err(error.clone()));
            self.error(error);
            self.refresh();
            return id;
        };
        let Some(revision) = self.snapshot["revision"].as_u64() else {
            let error = self.live_error(LiveError::Review);
            self.finish_live(id, Err(error.clone()));
            self.error(error);
            self.refresh();
            return id;
        };
        if self.live_batch.is_none()
            && (projection_revision(&self.snapshot) != Some(revision)
                || self.live_head.as_ref().is_some_and(|(core, head)| {
                    core == &instance && Some(*head) > projection_revision(&self.snapshot)
                }))
        {
            let error = self.live_error(LiveError::Review);
            self.finish_live(id, Err(error.clone()));
            self.error(error);
            self.refresh();
            return id;
        }
        let edit = LiveEdit {
            id,
            kind: kind.to_owned(),
            payload,
        };
        if let Some(batch) = &mut self.live_batch {
            if batch.instance != instance {
                let error = self.live_error(LiveError::Changed);
                self.cancel_live(&error);
                self.finish_live(id, Err(error.clone()));
                self.error(error);
                return id;
            }
            batch.edits.push_back(edit);
        } else {
            self.live_batch = Some(LiveBatch {
                instance,
                revision,
                edits: VecDeque::from([edit]),
                flight: None,
                readback: None,
            });
        }
        self.notice(self.live_error(LiveError::Saving));
        self.pump_live();
        id
    }

    pub fn live_saving(&self) -> bool {
        self.live_batch.is_some()
    }

    fn live_error(&self, state: LiveError) -> String {
        live_message(state, self.english()).into()
    }

    fn cancel_live(&mut self, error: &str) {
        let Some(batch) = self.live_batch.take() else {
            return;
        };
        for edit in batch.edits {
            self.finish_live(edit.id, Err(error.to_owned()));
        }
        if let Some(flight) = batch.flight {
            self.finish_live(flight.edit.id, Err(error.to_owned()));
        }
        if let Some(readback) = batch.readback {
            self.finish_live(readback.id, Err(error.to_owned()));
        }
        self.live_recovery_after = Some(self.seq.saturating_add(1));
        self.error(error);
    }

    fn pump_live(&mut self) {
        let Some(batch) = self.live_batch.as_ref() else {
            return;
        };
        if batch.flight.is_some() || batch.readback.is_some() || batch.edits.is_empty() {
            return;
        }
        if self.login || self.busy {
            let error = self.live_error(LiveError::SignedOut);
            self.cancel_live(&error);
            return;
        }
        if self.snapshot["core_instance_id"].as_str() != Some(batch.instance.as_str()) {
            let error = self.live_error(LiveError::Changed);
            self.cancel_live(&error);
            self.refresh();
            return;
        }
        if self.snapshot["drafts"]["providers_models"]["dirty"] == true {
            let error = self.live_error(LiveError::Draft);
            self.cancel_live(&error);
            return;
        }
        // Do not adopt a newer snapshot revision into the edit chain. The queued
        // action carries the last accepted Core write revision so Core's
        // revision_covers(settings_revision) remains the final stale-write guard.
        let batch = self.live_batch.as_mut().expect("checked live batch");
        let edit = batch.edits.pop_front().expect("checked live queue");
        let revision = batch.revision;
        let transport = self.rpc(
            "dispatch",
            json!({
                "revision": revision,
                "apply": true,
                "action": {"domain":"providers_models","type":edit.kind,"payload":edit.payload}
            }),
            Purpose::LiveWrite(edit.id),
        );
        self.live_batch.as_mut().expect("live batch remains").flight = Some(LiveFlight {
            edit,
            revision,
            transport,
        });
    }

    fn complete_live(&mut self, transport: u64, id: u64, result: Reply) {
        let Some(batch) = self.live_batch.as_ref() else {
            return;
        };
        if !batch
            .flight
            .as_ref()
            .is_some_and(|flight| flight.edit.id == id && flight.transport == transport)
        {
            return;
        }
        let sent_revision = batch.flight.as_ref().expect("checked live flight").revision;
        match result {
            Ok(value)
                if value["action_summary"]["applied"] == true
                    && value["revision"]
                        .as_u64()
                        .is_some_and(|revision| revision >= sent_revision) =>
            {
                let revision = value["revision"].as_u64().expect("checked revision");
                let batch = self.live_batch.as_mut().expect("checked live batch");
                batch.flight = None;
                batch.revision = revision;
                self.live_head = Some((batch.instance.clone(), revision));
                batch.readback = Some(LiveReadback {
                    id,
                    revision,
                    after_request: self.seq.saturating_add(1),
                    result: value,
                });
                self.notice(self.live_error(LiveError::Confirming));
                self.refresh();
            }
            Ok(_) => {
                let error = self.live_error(LiveError::Unconfirmed);
                self.cancel_live(&error);
                self.refresh();
            }
            Err(error) => {
                self.cancel_live(&error);
                self.refresh();
            }
        }
    }

    fn live_snapshot(&mut self, id: u64) {
        let Some(batch) = self.live_batch.as_ref() else {
            return;
        };
        if self.snapshot["core_instance_id"].as_str() != Some(batch.instance.as_str()) {
            let error = self.live_error(LiveError::Changed);
            self.cancel_live(&error);
            return;
        }
        if self.snapshot["drafts"]["providers_models"]["dirty"] == true {
            let error = self.live_error(LiveError::Draft);
            self.cancel_live(&error);
            return;
        }
        let Some(readback) = batch.readback.as_ref() else {
            return;
        };
        if id < readback.after_request
            || projection_revision(&self.snapshot)
                .is_none_or(|revision| revision < readback.revision)
        {
            return;
        }
        // A newer projection can contain unrelated background activity. It is
        // valid readback, but never a new mutation base: batch.revision remains
        // the last accepted own response and Core rejects any intervening edit.
        let batch = self.live_batch.as_mut().expect("checked live batch");
        let readback = batch.readback.take().expect("checked live readback");
        let done = batch.edits.is_empty();
        self.finish_live(readback.id, Ok(readback.result));
        if done {
            self.live_batch = None;
            self.notice(self.live_error(LiveError::Saved));
        } else {
            self.notice(self.live_error(LiveError::Saving));
        }
    }

    pub fn language_choice(&self) -> Option<&str> {
        #[cfg(target_arch = "wasm32")]
        return Some(&self.browser_language);
        #[cfg(not(target_arch = "wasm32"))]
        self.language_pending
            .as_ref()
            .map(|change| change.selected.as_str())
            .or_else(|| self.snapshot["language"].as_str())
    }
    pub fn set_language(&mut self, choice: &str) {
        #[cfg(target_arch = "wasm32")]
        {
            self.browser_language = choice.to_owned();
            eframe::web::storage::local_storage_set("ui.language", choice);
            if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                let english = self.english();
                if let Some(root) = doc.document_element() {
                    let _ = root.set_attribute("lang", if english { "en" } else { "zh-CN" });
                }
                doc.set_title(if english {
                    "Young Router"
                } else {
                    "漾路由 · Young Router"
                });
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(change) = &mut self.language_pending {
            change.selected = choice.to_owned();
        } else {
            self.rpc(
                "dispatch",
                json!({
                    "revision":self.snapshot["revision"],
                    "action":{"domain":"language","type":"set_apply","payload":{"language":choice}}
                }),
                Purpose::Language,
            );
            self.language_pending = Some(LanguageChange {
                sent: choice.to_owned(),
                selected: choice.to_owned(),
            });
        }
        self.ctx.request_repaint();
    }
    /// Service commands are not a configuration domain: the original sends the
    /// action without one, and the Core contract only accepts the ten domains.
    pub fn service(&mut self, kind: &str, payload: Value) -> u64 {
        self.dispatch_command(None, kind, payload, Purpose::Dispatch)
    }
    pub fn operation(&mut self, domain: &str, kind: &str, payload: Value) -> u64 {
        self.rpc(
            "dispatch",
            json!({"revision":self.snapshot["revision"],"action":{"domain":domain,"type":kind,"payload":payload}}),
            Purpose::Call,
        )
    }
    pub fn commit(&mut self, domain: &str, apply: bool) {
        self.committing = true;
        let (method, purpose) = if apply {
            ("apply", Purpose::Commit)
        } else {
            ("reload", Purpose::Reload)
        };
        self.rpc(
            method,
            json!({"domain":domain,"revision":self.snapshot["revision"]}),
            purpose,
        );
    }
    fn rpc(&mut self, method: &str, params: Value, purpose: Purpose) -> u64 {
        let request_id = format!("{}-{}", self.request_prefix, self.seq + 1);
        self.send(
            "",
            json!({"protocol_version":1,"request_id":request_id,"method":method,"params":params}),
            purpose,
        )
    }
    fn send(&mut self, path: &str, body: Value, purpose: Purpose) -> u64 {
        self.seq += 1;
        let id = self.seq;
        #[cfg(test)]
        if let Some(requests) = &mut self.test_requests {
            requests.push(TestRequest {
                id,
                path: path.to_owned(),
                body,
                purpose,
            });
            return id;
        }
        let ipc = path.is_empty();
        let url = format!("{}/ipc{path}", self.origin);
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let english = self.english();
        #[cfg(target_arch = "wasm32")]
        {
            let req = ehttp::Request::json(url, &body).expect("JSON value");
            ehttp::fetch(req, move |response| {
                let unauthorized = response.as_ref().is_ok_and(|r| r.status == 401);
                let result = response
                    .map_err(|e| format!("无法连接服务：{e}"))
                    .and_then(|r| decode(r.status, &r.bytes, ipc, english));
                let _ = tx.send(Completion {
                    id,
                    purpose,
                    unauthorized,
                    subscription_expired: false,
                    event_generation: None,
                    result,
                });
                ctx.request_repaint();
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let token = self.token.clone();
            std::thread::spawn(move || {
                let result = (|| {
                    static CLIENT: std::sync::LazyLock<Result<reqwest::blocking::Client, String>> =
                        std::sync::LazyLock::new(|| {
                            reqwest::blocking::Client::builder()
                                .no_proxy()
                                .redirect(reqwest::redirect::Policy::none())
                                .connect_timeout(Duration::from_secs(10))
                                .build()
                                .map_err(|e| format!("无法连接服务：{e}"))
                        });
                    let client = CLIENT.as_ref().map_err(Clone::clone)?;
                    let mut request = client.post(url).json(&body);
                    if let Some(token) = token {
                        request = request.bearer_auth(token);
                    }
                    let response = request.send().map_err(|e| format!("无法连接服务：{e}"))?;
                    let status = response.status().as_u16();
                    let bytes = response
                        .bytes()
                        .map_err(|e| format!("无法读取服务响应：{e}"))?;
                    Ok::<_, String>((status, bytes))
                })();
                let unauthorized = result.as_ref().is_ok_and(|(status, _)| *status == 401);
                let result =
                    result.and_then(|(status, bytes)| decode(status, &bytes, ipc, english));
                let _ = tx.send(Completion {
                    id,
                    purpose,
                    unauthorized,
                    subscription_expired: false,
                    event_generation: None,
                    result,
                });
                ctx.request_repaint();
            });
        }
        id
    }
    fn signed_out(&mut self) {
        let error = self.live_error(LiveError::SignedOut);
        let cancelled_save = self.live_batch.is_some();
        self.cancel_live(&error);
        self.snapshot = Arc::new(Value::Null);
        self.message = cancelled_save.then_some((true, error));
        self.since = self.seq;
        self.snapshot_id = 0;
        // Keep one terminal reply per logical save even though its transport
        // predates this authentication epoch. Late completions cannot overwrite it.
        self.replies.retain(|id, _| self.live_ids.contains(id));
        self.discarded_reads.clear();
        self.login = true;
        self.busy = false;
        self.committing = false;
        self.loading = false;
        self.epoch += 1;
        self.event_subscription = false;
        self.refresh_pending = false;
        self.pending_event_revision = None;
        self.event_generation.fetch_add(1, Ordering::AcqRel);
        self.event_retry_at = None;
        self.event_retry_delay = Duration::from_secs(1);
        self.auto_apply_requests.clear();
        self.live_head = None;
        self.live_recovery_after = None;
        self.language_pending = None;
        #[cfg(target_arch = "wasm32")]
        if let Some(window) = web_sys::window() {
            let _ = window.location().reload();
        }
    }
    pub fn poll(&mut self) {
        while let Ok(Completion {
            id,
            purpose,
            unauthorized,
            subscription_expired,
            event_generation,
            result,
        }) = self.rx.try_recv()
        {
            if purpose == Purpose::Event
                && event_generation != Some(self.event_generation.load(Ordering::Acquire))
            {
                continue;
            }
            if self.discarded_reads.remove(&id)
                || id <= self.since
                || (purpose == Purpose::Snapshot && id != self.snapshot_id)
            {
                continue;
            }
            if unauthorized
                && (self.token.is_none()
                    || self.live_batch.is_some()
                    || matches!(
                        purpose,
                        Purpose::Subscribe | Purpose::Event | Purpose::LiveWrite(_)
                    ))
            {
                self.signed_out();
                if purpose == Purpose::Login {
                    self.error(if self.english() {
                        "Incorrect password or expired launch link. Please sign in again."
                    } else {
                        "密码错误或启动链接已失效，请重新输入。"
                    })
                }
                continue;
            }
            match purpose {
                Purpose::LiveWrite(logical_id) => self.complete_live(id, logical_id, result),
                #[cfg(not(target_arch = "wasm32"))]
                Purpose::OpenWebPage => match result {
                    Ok(value) => self.ctx.open_url(egui::OpenUrl::new_tab(
                        value["url"].as_str().expect("validated web launch URL"),
                    )),
                    Err(error) => self.error(error),
                },
                Purpose::Subscribe => match result {
                    Ok(value) => {
                        if let Some(subscription_id) = value["subscription_id"].as_str() {
                            self.event_retry_at = None;
                            self.start_event_listener(id, subscription_id.to_owned());
                            self.loading = true;
                            self.snapshot_id = self.rpc("snapshot", json!({}), Purpose::Snapshot);
                        } else {
                            self.event_subscription = false;
                            self.error("服务没有返回有效的状态订阅。");
                            self.loading = true;
                            self.snapshot_id = self.rpc("snapshot", json!({}), Purpose::Snapshot);
                            self.schedule_event_retry();
                        }
                    }
                    Err(error) => {
                        self.event_subscription = false;
                        self.error(error);
                        self.loading = true;
                        self.snapshot_id = self.rpc("snapshot", json!({}), Purpose::Snapshot);
                        self.schedule_event_retry();
                    }
                },
                Purpose::Event => {
                    if subscription_expired {
                        self.event_subscription = false;
                        self.subscribe_events();
                    } else if result.is_err() {
                        self.event_subscription = false;
                        self.schedule_event_retry();
                    } else {
                        self.event_retry_delay = Duration::from_secs(1);
                        if let Ok(event) = result
                            && should_refresh_for_event(&event)
                        {
                            if let Some(revision) = event["revision"].as_u64() {
                                self.pending_event_revision =
                                    self.pending_event_revision.max(Some(revision));
                            } else {
                                self.refresh();
                            }
                        }
                    }
                }
                Purpose::Login | Purpose::Logout => {
                    self.busy = false;
                    self.loading = false;
                    match result {
                        Ok(_) if purpose == Purpose::Logout => self.signed_out(),
                        Ok(_) => {
                            self.login = false;
                            self.refresh()
                        }
                        Err(e) => {
                            if purpose == Purpose::Login {
                                self.login = true;
                            }
                            self.error(e)
                        }
                    }
                }
                Purpose::Snapshot => {
                    self.loading = false;
                    self.snapshot_id = 0;
                    match result {
                        Ok(mut value) if value["snapshot"]["revision"].is_u64() => {
                            let next = value["snapshot"].take();
                            let instance_changed =
                                next["core_instance_id"] != self.snapshot["core_instance_id"];
                            if instance_changed {
                                let error = self.live_error(LiveError::Changed);
                                self.cancel_live(&error);
                                self.live_head = None;
                            }
                            let floor = self
                                .live_head
                                .as_ref()
                                .filter(|(instance, _)| {
                                    next["core_instance_id"].as_str() == Some(instance.as_str())
                                })
                                .map(|(_, revision)| *revision);
                            let old_read = !instance_changed
                                && (next["revision"].as_u64() < self.snapshot["revision"].as_u64()
                                    || projection_revision(&next)
                                        < projection_revision(&self.snapshot))
                                || floor.is_some_and(|head| {
                                    projection_revision(&next)
                                        .is_none_or(|revision| revision < head)
                                });
                            if old_read {
                                // Do not turn a write response into a fabricated projection.
                                self.refresh_pending = true;
                            } else {
                                self.snapshot = Arc::new(next);
                                if self.live_recovery_after.is_some_and(|after| id >= after)
                                    && projection_revision(&self.snapshot)
                                        == self.snapshot["revision"].as_u64()
                                {
                                    self.live_recovery_after = None;
                                }
                                self.live_snapshot(id);
                            }
                            self.login = false;
                        }
                        Ok(_) => {
                            if self.live_batch.is_some() {
                                let error = self.live_error(LiveError::Readback);
                                self.cancel_live(&error);
                            } else {
                                self.error("服务没有返回有效的配置快照。");
                            }
                        }
                        Err(error) => {
                            if self.live_batch.as_ref().is_some_and(|batch| {
                                batch
                                    .readback
                                    .as_ref()
                                    .is_some_and(|readback| id >= readback.after_request)
                            }) {
                                let message = self.live_error(LiveError::Readback);
                                self.cancel_live(&message);
                            } else {
                                self.error(error);
                            }
                        }
                    }
                    if std::mem::take(&mut self.refresh_pending) {
                        self.refresh();
                    }
                }
                Purpose::Commit | Purpose::Reload => {
                    self.committing = false;
                    match result {
                        Ok(value) if purpose == Purpose::Commit && value["applied"] != true => {
                            self.error(if self.english() {
                                "Not all changes took effect. Review the settings before retrying."
                            } else {
                                "更改未全部生效，请核对设置后再重试。"
                            });
                            self.refresh();
                        }
                        Ok(_) => {
                            let english = self.english();
                            self.notice(if purpose == Purpose::Commit && english {
                                "Changes applied."
                            } else if purpose == Purpose::Commit {
                                "更改已应用。"
                            } else if english {
                                "Reloaded from disk."
                            } else {
                                "已从磁盘重载。"
                            });
                            self.refresh()
                        }
                        Err(e) => self.error(e),
                    }
                }
                Purpose::Dispatch | Purpose::DispatchNoReply | Purpose::Call => {
                    if matches!(purpose, Purpose::Dispatch | Purpose::DispatchNoReply) {
                        match &result {
                            Ok(value) => {
                                if let Some(domain) = self.auto_apply_requests.remove(&id) {
                                    self.committing = true;
                                    self.rpc(
                                        "apply",
                                        json!({"domain":domain,"revision":value["revision"]}),
                                        Purpose::Commit,
                                    );
                                } else {
                                    self.refresh();
                                    // A successful dispatch may only stage an edit. The refreshed
                                    // draft flags, not dispatch alone, determine what still needs apply.
                                    self.notice(
                                        match (
                                            value["action_summary"]["applied"] == true,
                                            self.english(),
                                        ) {
                                            (true, true) => "Changes applied.",
                                            (true, false) => "更改已生效。",
                                            (false, true) => "Operation completed.",
                                            (false, false) => "操作已完成。",
                                        },
                                    )
                                }
                            }
                            Err(e) => {
                                self.auto_apply_requests.remove(&id);
                                self.error(e)
                            }
                        }
                    }
                    if purpose != Purpose::DispatchNoReply {
                        self.replies.insert(id, result);
                    }
                }
                Purpose::Language => {
                    let Some(change) = self.language_pending.take() else {
                        continue;
                    };
                    match result {
                        Ok(value) => {
                            let revision = value["revision"].as_u64();
                            let current = self.snapshot["revision"].as_u64();
                            if revision > current {
                                // Other domains may have advanced between the selection and the reply.
                                if revision != current.and_then(|value| value.checked_add(1)) {
                                    self.refresh();
                                }
                                let snapshot = Arc::make_mut(&mut self.snapshot);
                                snapshot["language"] = change.sent.clone().into();
                                snapshot["revision"] = value["revision"].clone();
                                snapshot["projected_revision"] = value["revision"].clone();
                                snapshot["domains"]["language"]["choice"] =
                                    change.sent.clone().into();
                                snapshot["domains"]["language"]["revision"] =
                                    value["revision"].clone();
                            }
                            if change.selected != change.sent {
                                self.set_language(&change.selected);
                            }
                        }
                        Err(error) => {
                            self.error(error);
                            self.refresh();
                        }
                    }
                }
            }
        }
        self.pump_live();
        // The response to a language change may arrive just after its event.
        // Compare once the write and any in-flight read have both settled.
        if !self.loading
            && self.language_pending.is_none()
            && let Some(revision) = self.pending_event_revision.take()
            && Some(revision)
                >= self.snapshot["projected_revision"]
                    .as_u64()
                    .or_else(|| self.snapshot["revision"].as_u64())
        {
            self.refresh();
        }
        if self
            .event_retry_at
            .is_some_and(|deadline| web_time::Instant::now() >= deadline)
        {
            self.event_retry_at = None;
            self.subscribe_events();
        }
    }

    fn schedule_event_retry(&mut self) {
        let delay = self.event_retry_delay;
        self.event_retry_at = Some(web_time::Instant::now() + delay);
        self.ctx.request_repaint_after(delay);
        self.event_retry_delay = (delay * 2).min(Duration::from_secs(30));
    }

    #[cfg(target_arch = "wasm32")]
    fn start_event_listener(&self, id: u64, subscription_id: String) {
        let generation = self.event_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let current = self.event_generation.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let url = format!(
            "{}/ipc/events?subscription_id={subscription_id}&timeout=25",
            self.origin
        );
        wasm_bindgen_futures::spawn_local(async move {
            while current.load(Ordering::Acquire) == generation {
                let reply = ehttp::fetch_async(ehttp::Request::get(&url)).await;
                let status = reply.as_ref().map(|r| r.status).unwrap_or_default();
                let result = reply.and_then(|r| {
                    if !r.ok {
                        return Err(r.status_text);
                    }
                    let mut body: Value =
                        serde_json::from_slice(&r.bytes).map_err(|e| e.to_string())?;
                    Ok(body["event"].take())
                });
                let failed = result.is_err();
                if tx
                    .send(Completion {
                        id,
                        purpose: Purpose::Event,
                        unauthorized: status == 401,
                        subscription_expired: status == 410,
                        event_generation: Some(generation),
                        result,
                    })
                    .is_err()
                {
                    break;
                }
                ctx.request_repaint();
                if failed {
                    break;
                }
            }
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start_event_listener(&self, id: u64, subscription_id: String) {
        let generation = self.event_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let current = self.event_generation.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let origin = self.origin.clone();
        let token = self.token.clone().unwrap_or_default();
        std::thread::spawn(move || {
            let client = match reqwest::blocking::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(35))
                .build()
            {
                Ok(client) => client,
                Err(_) => return,
            };
            let mut delay = Duration::from_secs(1);
            while current.load(Ordering::Acquire) == generation {
                let url =
                    format!("{origin}/ipc/events?subscription_id={subscription_id}&timeout=25");
                let response = client.get(url).bearer_auth(&token).send();
                let (status, bytes) = match response {
                    Ok(response) => {
                        let status = response.status().as_u16();
                        let Ok(bytes) = response.bytes() else {
                            std::thread::sleep(delay);
                            delay = (delay * 2).min(Duration::from_secs(30));
                            continue;
                        };
                        (status, bytes)
                    }
                    Err(_) => {
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(Duration::from_secs(30));
                        continue;
                    }
                };
                if status == 401 {
                    let _ = tx.send(Completion {
                        id,
                        purpose: Purpose::Event,
                        unauthorized: true,
                        subscription_expired: false,
                        event_generation: Some(generation),
                        result: Err("登录状态已失效，请重新登录。".into()),
                    });
                    ctx.request_repaint();
                    break;
                }
                if status == 410 {
                    let _ = tx.send(Completion {
                        id,
                        purpose: Purpose::Event,
                        unauthorized: false,
                        subscription_expired: true,
                        event_generation: Some(generation),
                        result: Err("状态订阅已过期。".into()),
                    });
                    ctx.request_repaint();
                    break;
                }
                if !(200..300).contains(&status) {
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_secs(30));
                    continue;
                }
                delay = Duration::from_secs(1);
                let Ok(data) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                let event = data.get("event").cloned().unwrap_or(Value::Null);
                if event.is_null() || event["event"].as_str() == Some("job") {
                    continue;
                }
                if current.load(Ordering::Acquire) != generation {
                    break;
                }
                let _ = tx.send(Completion {
                    id,
                    purpose: Purpose::Event,
                    unauthorized: false,
                    subscription_expired: false,
                    event_generation: Some(generation),
                    result: Ok(event),
                });
                ctx.request_repaint();
            }
        });
    }
}

fn projection_revision(snapshot: &Value) -> Option<u64> {
    snapshot["projected_revision"]
        .as_u64()
        .or_else(|| snapshot["revision"].as_u64())
}

#[derive(Clone, Copy)]
enum LiveError {
    Saving,
    Confirming,
    Saved,
    Draft,
    Review,
    Changed,
    SignedOut,
    Unconfirmed,
    Readback,
}

fn live_message(state: LiveError, english: bool) -> &'static str {
    match (state, english) {
        (LiveError::Saving, true) => "Saving changes…",
        (LiveError::Saving, false) => "正在保存更改…",
        (LiveError::Confirming, true) => "Confirming saved changes…",
        (LiveError::Confirming, false) => "正在回读已保存的更改…",
        (LiveError::Saved, true) => "Changes saved.",
        (LiveError::Saved, false) => "更改已实时保存。",
        (LiveError::Draft, true) => {
            "A provider draft is pending. Finish or explicitly discard it before making live edits; it was not applied automatically."
        }
        (LiveError::Draft, false) => {
            "供应商仍有暂存更改。请先完成或明确丢弃草稿，再实时编辑；本次未自动应用草稿。"
        }
        (LiveError::Review, true) => {
            "Refresh and review the latest configuration before saving again. Unsent changes were not applied."
        }
        (LiveError::Review, false) => "请刷新并核对最新配置后再保存。尚未发送的更改未应用。",
        (LiveError::Changed, true) => {
            "Configuration changed while saving. Remaining changes were not sent; refresh and review before retrying."
        }
        (LiveError::Changed, false) => "保存期间配置已变化。剩余更改未发送，请刷新核对后重试。",
        (LiveError::SignedOut, true) => {
            "Sign-in state changed. Unsent saves were cancelled; an in-flight write may have completed. Review the configuration after signing in."
        }
        (LiveError::SignedOut, false) => {
            "登录状态已变化，未发送的保存操作已取消；已发送的写入可能已完成，登录后请重新核对配置。"
        }
        (LiveError::Unconfirmed, true) => {
            "The service did not confirm that the edit took effect. Remaining changes were not sent; refresh and review it."
        }
        (LiveError::Unconfirmed, false) => "服务未确认本次更改已生效。剩余更改未发送，请刷新核对。",
        (LiveError::Readback, true) => {
            "The write may have completed, but its readback failed. Remaining changes were not sent; refresh before editing again."
        }
        (LiveError::Readback, false) => {
            "写入可能已完成，但回读失败。剩余更改未发送，请刷新核对后再编辑。"
        }
    }
}

fn should_refresh_for_event(event: &Value) -> bool {
    event
        .get("event")
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "snapshot" | "state" | "patch" | "resync"))
}

#[cfg(test)]
mod event_tests {
    use super::should_refresh_for_event;
    use serde_json::json;

    #[test]
    fn only_state_events_request_a_snapshot_refresh() {
        for kind in ["snapshot", "state", "patch", "resync"] {
            assert!(should_refresh_for_event(&json!({"event":kind})), "{kind}");
        }
        assert!(!should_refresh_for_event(&json!({"event":"job"})));
        assert!(!should_refresh_for_event(&json!(null)));
        assert!(!should_refresh_for_event(&json!({"event":1})));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn test_api() -> super::Api {
        let mut api = super::Api::new(
            eframe::egui::Context::default(),
            "http://ui-fixture.invalid".into(),
            None,
            None,
        );
        // Keep fixture completions separate from the constructor's requests.
        (api.tx, api.rx) = std::sync::mpsc::channel();
        api.snapshot = json!({"revision":7,"language":"system","core_instance_id":"test"}).into();
        api.loading = false;
        api.snapshot_id = 0;
        api.test_requests.as_mut().unwrap().clear();
        api
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn complete(api: &super::Api, purpose: super::Purpose, id: u64, value: serde_json::Value) {
        api.tx
            .send(super::Completion {
                id,
                purpose,
                unauthorized: false,
                subscription_expired: false,
                event_generation: (purpose == super::Purpose::Event).then_some(0),
                result: Ok(value),
            })
            .unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn dispatch_alone_is_not_confirmation_that_an_edit_took_effect() {
        use super::Purpose;
        let mut api = test_api();
        api.snapshot = json!({"revision":7,"language":"en"}).into();
        api.loading = true;
        complete(&api, Purpose::Dispatch, 8, json!({"revision":8}));
        api.poll();
        assert_eq!(api.message, Some((false, "Operation completed.".into())));
        complete(&api, Purpose::Commit, 9, json!({"applied":false}));
        api.poll();
        assert!(matches!(api.message, Some((true, _))));
        complete(&api, Purpose::Commit, 10, json!({"applied":true}));
        api.poll();
        assert_eq!(api.message, Some((false, "Changes applied.".into())));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn closed_fields_discard_both_queued_and_late_reads() {
        let mut api = test_api();
        api.discard_read(10);
        for id in 10..13 {
            complete(&api, super::Purpose::Call, id, json!({}));
        }
        api.poll();
        api.discard_read(11);
        assert!(api.take(10).is_none());
        assert!(api.take(11).is_none());
        assert!(api.take(12).is_some());
        assert!(api.discarded_reads.is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn language_changes_stay_interactive_and_ignore_late_reads() {
        use super::Purpose;
        let mut api = test_api();
        api.loading = true;
        api.snapshot_id = 2;
        api.language_pending = Some(super::LanguageChange {
            sent: "en".into(),
            selected: "en".into(),
        });
        api.set_language("zh-Hans");
        assert!(!api.english());
        api.set_language("en");
        assert!(api.english());
        assert!(!api.busy && !api.committing);
        let requests = api.seq;
        complete(
            &api,
            Purpose::Event,
            1,
            json!({"event":"resync", "revision":8}),
        );
        complete(&api, Purpose::Language, 3, json!({"revision":8}));
        complete(
            &api,
            Purpose::Snapshot,
            2,
            json!({"snapshot":{"revision":7,"core_instance_id":"test","language":"system"}}),
        );
        api.poll();
        assert_eq!(api.language_choice(), Some("en"));
        assert_eq!(api.snapshot["revision"], 8);
        assert_eq!(api.seq, requests + 1);
        assert!(api.loading && api.language_pending.is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn refresh_coalesces_events_and_rechecks_same_revision_changes() {
        use super::Purpose;
        let mut api = test_api();
        api.loading = true;
        api.snapshot_id = 2;
        let requests = api.seq;
        for revision in [7, 8, 9, 8] {
            complete(
                &api,
                Purpose::Event,
                1,
                json!({"event":"resync", "revision":revision}),
            );
        }
        complete(
            &api,
            Purpose::Snapshot,
            2,
            json!({"snapshot":{"revision":8,"core_instance_id":"test"}}),
        );
        api.poll();
        assert_eq!(api.seq, requests + 1);
        assert!(api.loading);
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn tray_commands_do_not_accumulate_unclaimed_replies() {
        use super::{Completion, Purpose};
        let ctx = eframe::egui::Context::default();
        let mut app = crate::YoungApp::with_api(test_api());
        app.api.snapshot = json!({
            "revision":7,"language":"en","core_instance_id":"test",
            "service":{"auto_start_state":"disabled"}
        })
        .into();
        let actions = [
            (
                "toggle-autostart",
                "service.autostart_enable",
                Some("service"),
            ),
            (
                "toggle-autostart",
                "service.autostart_disable",
                Some("service"),
            ),
            ("service-start", "service.start", None),
            ("service-stop", "service.stop", None),
            ("service-restart", "service.restart", None),
            ("service-reload", "service.reload", None),
            ("service-health", "service.health", None),
        ];
        for n in 0..2048 {
            let (action, kind, domain) = actions[n % actions.len()];
            std::sync::Arc::make_mut(&mut app.api.snapshot)["service"]["auto_start_state"] =
                json!(if kind == "service.autostart_disable" {
                    "enabled"
                } else {
                    "disabled"
                });
            ctx.data_mut(|data| {
                data.insert_temp(
                    eframe::egui::Id::new(crate::tray::ACTION_DATA_KEY),
                    action.to_owned(),
                );
            });
            app.tray_action(&ctx);
            let sent = std::mem::take(app.api.test_requests.as_mut().unwrap());
            assert_eq!(sent.len(), 1);
            let request = &sent[0];
            assert!(request.path.is_empty());
            assert_eq!(request.body["method"], "dispatch");
            assert_eq!(request.body["params"]["revision"], 7);
            assert_eq!(request.body["params"]["action"]["type"], kind);
            assert_eq!(request.body["params"]["action"]["domain"].as_str(), domain);
            assert_eq!(request.body["params"]["action"]["payload"], json!({}));
            let result = match n % 3 {
                0 => Ok(json!({"revision":8})),
                1 => Ok(json!({"revision":8,"action_summary":{"applied":true}})),
                _ => Err("synthetic tray failure".into()),
            };
            app.api
                .tx
                .send(Completion {
                    id: request.id,
                    purpose: request.purpose,
                    unauthorized: false,
                    subscription_expired: false,
                    event_generation: None,
                    result,
                })
                .unwrap();
            app.api.poll();
            assert_eq!(
                app.api.message,
                Some(match n % 3 {
                    0 => (false, "Operation completed.".into()),
                    1 => (false, "Changes applied.".into()),
                    _ => (true, "synthetic tray failure".into()),
                })
            );
            assert!(!app.api.busy && !app.api.committing);
            let refreshes = std::mem::take(app.api.test_requests.as_mut().unwrap());
            if n % 3 == 2 {
                assert!(refreshes.is_empty());
            } else {
                assert_eq!(refreshes.len(), 1);
                let refresh = &refreshes[0];
                assert_eq!(refresh.purpose, Purpose::Snapshot);
                assert_eq!(refresh.body["method"], "snapshot");
                assert!(app.api.loading);
                complete(
                    &app.api,
                    refresh.purpose,
                    refresh.id,
                    json!({"snapshot":app.api.snapshot.as_ref()}),
                );
                app.api.poll();
            }
            assert!(app.api.test_requests.as_ref().unwrap().is_empty());
            assert!(!app.api.loading);
            assert_eq!(
                app.api.replies.len(),
                0,
                "unclaimed tray reply at completion {n}"
            );
            assert!(app.api.discarded_reads.is_empty());
            assert!(app.api.auto_apply_requests.is_empty());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn no_reply_dispatch_authentication_and_late_completions_leave_no_reply_state() {
        use super::{Completion, Purpose};
        for native in [false, true] {
            let mut api = test_api();
            api.token = native.then(|| "fixture".into());
            api.dispatch_no_reply(None, "service.health", json!({}));
            let request = std::mem::take(api.test_requests.as_mut().unwrap())
                .pop()
                .unwrap();
            assert_eq!(request.purpose, Purpose::DispatchNoReply);
            api.tx
                .send(Completion {
                    id: request.id,
                    purpose: request.purpose,
                    unauthorized: true,
                    subscription_expired: false,
                    event_generation: None,
                    result: Err("synthetic authorization failure".into()),
                })
                .unwrap();
            api.poll();
            assert!(api.replies.is_empty());
            assert!(api.discarded_reads.is_empty());
            assert!(api.auto_apply_requests.is_empty());
            if native {
                assert!(!api.login);
                assert_eq!(
                    api.message,
                    Some((true, "synthetic authorization failure".into()))
                );
                api.logout();
                let logout = std::mem::take(api.test_requests.as_mut().unwrap())
                    .pop()
                    .unwrap();
                assert_eq!(logout.purpose, Purpose::Logout);
                complete(&api, logout.purpose, logout.id, json!({}));
                api.poll();
            }
            assert!(api.login && api.snapshot.is_null());
            assert_eq!(api.epoch, 1);
            for result in [
                Ok(json!({"revision":8,"action_summary":{"applied":true}})),
                Err("synthetic late tray failure".into()),
            ] {
                api.tx
                    .send(Completion {
                        id: request.id,
                        purpose: request.purpose,
                        unauthorized: false,
                        subscription_expired: false,
                        event_generation: None,
                        result,
                    })
                    .unwrap();
                api.poll();
                assert!(api.replies.is_empty());
                assert!(api.discarded_reads.is_empty());
                assert!(api.auto_apply_requests.is_empty());
                assert!(api.test_requests.as_ref().unwrap().is_empty());
                assert!(api.message.is_none());
                assert!(api.login && api.snapshot.is_null());
                assert!(!api.busy && !api.committing && !api.loading);
                assert_eq!(api.epoch, 1);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn awaited_dispatch_service_and_auto_apply_replies_remain_owned_by_callers() {
        use super::{Completion, Purpose};
        let mut api = test_api();
        api.snapshot = json!({"revision":7,"language":"en","core_instance_id":"test"}).into();
        let mut expected = Vec::new();
        for n in 0..512 {
            let id = match n % 3 {
                0 => api.dispatch("service", "service.autostart_enable", json!({})),
                1 => api.service("service.health", json!({})),
                _ => api.dispatch_apply("runtime", "set_setting", json!({})),
            };
            let result = if n % 2 == 0 {
                Ok(json!({"revision":8,"action_summary":{"applied":true}}))
            } else {
                Err("synthetic dispatch failure".into())
            };
            api.tx
                .send(Completion {
                    id,
                    purpose: Purpose::Dispatch,
                    unauthorized: false,
                    subscription_expired: false,
                    event_generation: None,
                    result: result.clone(),
                })
                .unwrap();
            expected.push((id, result));
        }
        api.poll();
        assert_eq!(api.replies.len(), expected.len());
        assert!(api.auto_apply_requests.is_empty());
        assert!(!api.busy && api.committing);
        for (id, result) in expected {
            assert_eq!(api.take(id), Some(result));
            assert!(api.take(id).is_none());
        }
        assert!(api.replies.is_empty());
        let sent = std::mem::take(api.test_requests.as_mut().unwrap());
        let applies: Vec<_> = sent
            .iter()
            .filter(|r| r.body["method"] == "apply")
            .collect();
        assert_eq!(
            applies.len(),
            (0..512).filter(|n| n % 3 == 2 && n % 2 == 0).count()
        );
        for request in applies {
            assert_eq!(request.purpose, Purpose::Commit);
            assert_eq!(
                request.body["params"],
                json!({"domain":"runtime","revision":8})
            );
            complete(&api, request.purpose, request.id, json!({"applied":true}));
        }
        api.poll();
        assert!(!api.busy && !api.committing);
        assert!(api.replies.is_empty());
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod live_tests {
    use super::{Api, Completion, LiveError, Purpose, TestRequest, live_message};
    use serde_json::{Value, json};

    fn view(instance: &str, revision: u64, projected: u64, dirty: bool) -> Value {
        json!({
            "core_instance_id":instance,"revision":revision,"projected_revision":projected,
            "language":"en","drafts":{"providers_models":{"dirty":dirty}},
            "domains":{"providers_models":{"providers":[]}}
        })
    }

    fn fixture() -> Api {
        let mut api = Api::new(
            eframe::egui::Context::default(),
            "http://ui-fixture.invalid".into(),
            None,
            None,
        );
        api.snapshot = view("test", 7, 7, false).into();
        api.loading = false;
        api.snapshot_id = 0;
        api.test_requests.as_mut().unwrap().clear();
        api
    }

    fn complete(api: &Api, id: u64, purpose: Purpose, result: Result<Value, String>) {
        api.tx
            .send(Completion {
                id,
                purpose,
                result,
                unauthorized: false,
                subscription_expired: false,
                event_generation: (purpose == Purpose::Event).then_some(0),
            })
            .unwrap();
    }

    fn requests(api: &mut Api) -> Vec<TestRequest> {
        std::mem::take(api.test_requests.as_mut().unwrap())
    }

    fn live_request(api: &mut Api) -> TestRequest {
        let mut writes = requests(api)
            .into_iter()
            .filter(|request| matches!(request.purpose, Purpose::LiveWrite(_)));
        let write = writes.next().expect("one live transport");
        assert!(writes.next().is_none(), "live writes must be serialized");
        write
    }

    fn accept_write(api: &mut Api, request: &TestRequest, revision: u64) {
        complete(
            api,
            request.id,
            request.purpose,
            Ok(json!({
                "revision":revision,"action_summary":{"applied":true,"operation":"model_patch"}
            })),
        );
        api.poll();
    }

    fn readback(api: &mut Api, value: Value) {
        let id = api.snapshot_id;
        assert!(id != 0);
        complete(api, id, Purpose::Snapshot, Ok(json!({"snapshot":value})));
        api.poll();
    }

    #[test]
    fn live_saves_serialize_transport_and_readback_without_global_busy() {
        let mut api = fixture();
        let first = api.dispatch_live(
            "model.patch",
            json!({"model_id":"one","changes":{"enabled":false}}),
        );
        let write = live_request(&mut api);
        assert!(write.id > first);
        let second = api.dispatch_live(
            "model.patch",
            json!({"model_id":"two","changes":{"enabled":true}}),
        );
        assert!(second > write.id);
        assert!(requests(&mut api).is_empty());
        assert!(api.live_saving());
        assert!(!api.busy && !api.committing);
        assert_eq!(write.body["params"]["revision"], 7);
        assert_eq!(write.body["params"]["apply"], true);
        assert_eq!(write.body["params"]["action"]["domain"], "providers_models");
        assert!(write.path.is_empty());
        accept_write(&mut api, &write, 8);
        assert!(
            api.take(first).is_none(),
            "write acknowledgement is not readback"
        );
        assert_eq!(api.snapshot["revision"], 7);
        assert_eq!(api.snapshot["projected_revision"], 7);
        assert!(
            requests(&mut api)
                .iter()
                .all(|r| r.body["method"] == "snapshot")
        );
        // Edits made while the own write awaits readback still queue on its chain.
        let third = api.dispatch_live(
            "model.patch",
            json!({"model_id":"three","changes":{"enabled":false}}),
        );
        assert!(api.take(third).is_none());
        assert!(requests(&mut api).is_empty());
        readback(&mut api, view("test", 8, 8, false));
        assert!(api.take(first).unwrap().is_ok());
        let next = live_request(&mut api);
        assert_eq!(next.body["params"]["revision"], 8);
        assert_eq!(next.body["params"]["action"]["payload"]["model_id"], "two");
        assert_ne!(write.body["request_id"], next.body["request_id"]);
        accept_write(&mut api, &next, 9);
        requests(&mut api);
        readback(&mut api, view("test", 9, 9, false));
        assert!(api.take(second).unwrap().is_ok());
        let next = live_request(&mut api);
        assert_eq!(next.body["params"]["revision"], 9);
        accept_write(&mut api, &next, 10);
        requests(&mut api);
        readback(&mut api, view("test", 10, 10, false));
        assert!(api.take(third).unwrap().is_ok());
        assert!(!api.live_saving() && !api.busy && !api.committing);
        assert_eq!(api.message, Some((false, "Changes saved.".into())));
    }

    #[test]
    fn live_write_head_rejects_stale_materialized_snapshots() {
        let mut api = fixture();
        api.refresh();
        let old_read = api.snapshot_id;
        requests(&mut api);
        let id = api.dispatch_live("model.patch", json!({}));
        let write = live_request(&mut api);
        accept_write(&mut api, &write, 8);
        complete(
            &api,
            old_read,
            Purpose::Snapshot,
            Ok(json!({"snapshot":view("test",8,7,false)})),
        );
        api.poll();
        assert_eq!(api.snapshot["revision"], 7);
        assert_eq!(api.snapshot["projected_revision"], 7);
        assert!(api.take(id).is_none());
        assert!(api.snapshot_id > old_read);
        readback(&mut api, view("test", 8, 8, false));
        assert!(api.take(id).unwrap().is_ok());
        // Later reads cannot regress materialization even if their head is newer.
        api.refresh();
        readback(&mut api, view("test", 9, 7, false));
        assert_eq!(api.snapshot["revision"], 8);
        assert_eq!(api.snapshot["projected_revision"], 8);
    }

    #[test]
    fn live_failures_cancel_dependents_and_never_retry() {
        let mut api = fixture();
        let first = api.dispatch_live("model.patch", json!({"model_id":"one"}));
        let write = live_request(&mut api);
        let second = api.dispatch_live("model.patch", json!({"model_id":"two"}));
        complete(
            &api,
            write.id,
            write.purpose,
            Err("Configuration changed".into()),
        );
        api.poll();
        assert!(api.take(first).unwrap().is_err());
        assert!(api.take(second).unwrap().is_err());
        assert!(!api.live_saving());
        assert!(
            requests(&mut api)
                .iter()
                .all(|request| request.body["method"] == "snapshot")
        );
        let blocked = api.dispatch_live("model.patch", json!({}));
        assert!(api.take(blocked).unwrap().is_err());
        assert!(requests(&mut api).is_empty());
        // Recovery reads do not replay either failed or unsent edit.
        readback(&mut api, view("test", 9, 9, false));
        assert!(!api.live_saving());
        assert!(requests(&mut api).is_empty());
    }

    #[test]
    fn live_rejects_unapplied_or_invalid_write_confirmations() {
        for response in [
            json!({"revision":8}),
            json!({"revision":8,"action_summary":{"applied":false}}),
            json!({"revision":6,"action_summary":{"applied":true}}),
        ] {
            let mut api = fixture();
            let id = api.dispatch_live("model.patch", json!({}));
            let write = live_request(&mut api);
            complete(&api, write.id, write.purpose, Ok(response));
            api.poll();
            assert!(api.take(id).unwrap().is_err());
            assert!(api.message.as_ref().is_some_and(|(error, _)| *error));
            assert!(!api.live_saving());
            assert!(
                requests(&mut api)
                    .iter()
                    .all(|r| r.body["method"] == "snapshot")
            );
        }
    }

    #[test]
    fn live_external_settings_conflict_does_not_rebase_or_retry_queued_edits() {
        let mut api = fixture();
        let first = api.dispatch_live("model.patch", json!({"model_id":"one"}));
        let write = live_request(&mut api);
        let second = api.dispatch_live("model.patch", json!({"model_id":"two"}));
        let third = api.dispatch_live("model.patch", json!({"model_id":"three"}));
        accept_write(&mut api, &write, 8);
        requests(&mut api);
        readback(&mut api, view("test", 9, 9, false));
        assert!(api.take(first).unwrap().is_ok());
        let next = live_request(&mut api);
        assert_eq!(
            next.body["params"]["revision"], 8,
            "never adopt external snapshot revision 9"
        );
        assert_eq!(next.purpose, Purpose::LiveWrite(second));
        // Core revision_covers rejects a true intervening settings change.
        complete(
            &api,
            next.id,
            next.purpose,
            Err("Configuration changed".into()),
        );
        api.poll();
        assert!(api.take(second).unwrap().is_err());
        assert!(api.take(third).unwrap().is_err());
        assert!(!api.live_saving());
        assert!(
            requests(&mut api)
                .iter()
                .all(|r| r.body["method"] == "snapshot")
        );
    }

    #[test]
    fn live_projection_only_advances_do_not_change_the_own_write_chain() {
        let mut api = fixture();
        let first = api.dispatch_live("model.patch", json!({"model_id":"one"}));
        let write = live_request(&mut api);
        let second = api.dispatch_live("model.patch", json!({"model_id":"two"}));
        accept_write(&mut api, &write, 8);
        requests(&mut api);
        readback(&mut api, view("test", 9, 9, false));
        let next = live_request(&mut api);
        assert_eq!(next.body["params"]["revision"], 8);
        assert!(api.take(first).unwrap().is_ok());
        // A background projection bump is tolerated by Core revision_covers.
        accept_write(&mut api, &next, 10);
        requests(&mut api);
        readback(&mut api, view("test", 10, 10, false));
        assert!(api.take(second).unwrap().is_ok());
        assert!(!api.live_saving());
    }

    #[test]
    fn live_new_core_cancels_every_dependent_and_ignores_late_write() {
        let mut api = fixture();
        let first = api.dispatch_live("model.patch", json!({"model_id":"one"}));
        let write = live_request(&mut api);
        let second = api.dispatch_live("model.patch", json!({"model_id":"two"}));
        api.refresh();
        readback(&mut api, view("replacement", 1, 1, false));
        assert!(api.take(first).unwrap().is_err());
        assert!(api.take(second).unwrap().is_err());
        assert!(!api.live_saving());
        accept_write(&mut api, &write, 8);
        assert_eq!(api.snapshot["core_instance_id"], "replacement");
        assert_eq!(api.snapshot["revision"], 1);
        assert!(api.live_head.is_none());
        assert!(
            requests(&mut api)
                .iter()
                .all(|r| !matches!(r.purpose, Purpose::LiveWrite(_)))
        );
    }

    #[test]
    fn live_preserves_own_chain_when_newer_snapshot_arrives_before_write_reply() {
        let mut api = fixture();
        let first = api.dispatch_live("model.patch", json!({"model_id":"one"}));
        let write = live_request(&mut api);
        let second = api.dispatch_live("model.patch", json!({"model_id":"two"}));
        api.refresh();
        readback(&mut api, view("test", 8, 8, false));
        requests(&mut api);
        accept_write(&mut api, &write, 8);
        requests(&mut api);
        readback(&mut api, view("test", 8, 8, false));
        assert!(api.take(first).unwrap().is_ok());
        let next = live_request(&mut api);
        assert_eq!(next.body["params"]["revision"], 8);
        assert_eq!(next.purpose, Purpose::LiveWrite(second));
    }

    #[test]
    fn live_old_projection_is_never_sent_as_a_new_edit_base() {
        let mut api = fixture();
        api.snapshot = view("test", 8, 7, false).into();
        let id = api.dispatch_live("model.patch", json!({}));
        assert!(api.take(id).unwrap().is_err());
        assert!(!api.live_saving());
        assert!(
            requests(&mut api)
                .iter()
                .all(|r| r.body["method"] == "snapshot")
        );
    }

    #[test]
    fn live_existing_draft_is_not_implicitly_applied() {
        let mut api = fixture();
        api.snapshot = view("test", 7, 7, true).into();
        let id = api.dispatch_live("model.patch", json!({}));
        assert_eq!(
            api.take(id).unwrap().unwrap_err(),
            live_message(LiveError::Draft, true)
        );
        assert!(requests(&mut api).is_empty());
        assert_eq!(api.snapshot["drafts"]["providers_models"]["dirty"], true);
    }

    #[test]
    fn live_readback_failure_stops_unsent_writes_and_keeps_error() {
        let mut api = fixture();
        let first = api.dispatch_live("model.patch", json!({}));
        let write = live_request(&mut api);
        let second = api.dispatch_live("model.patch", json!({}));
        accept_write(&mut api, &write, 8);
        requests(&mut api);
        complete(
            &api,
            api.snapshot_id,
            Purpose::Snapshot,
            Err("unavailable".into()),
        );
        api.poll();
        assert!(api.take(first).unwrap().unwrap_err().contains("readback"));
        assert!(api.take(second).unwrap().is_err());
        assert!(!api.live_saving());
        assert!(api.message.as_ref().is_some_and(|(error, _)| *error));
        assert!(requests(&mut api).is_empty());
    }

    #[test]
    fn live_logout_and_late_transports_preserve_terminal_logical_replies() {
        let mut api = fixture();
        let first = api.dispatch_live("model.patch", json!({}));
        let write = live_request(&mut api);
        let second = api.dispatch_live("model.patch", json!({}));
        // A generic read discard must not suppress a queued mutation's reply.
        api.discard_read(second);
        api.logout();
        let logout = requests(&mut api)
            .into_iter()
            .find(|r| r.purpose == Purpose::Logout)
            .unwrap();
        complete(&api, logout.id, logout.purpose, Ok(json!({})));
        complete(
            &api,
            write.id,
            write.purpose,
            Ok(json!({"revision":8,"action_summary":{"applied":true}})),
        );
        api.poll();
        assert!(api.login && !api.live_saving());
        assert!(api.take(first).unwrap().is_err());
        assert!(api.take(second).unwrap().is_err());
        assert!(api.take(write.id).is_none());
    }

    #[test]
    fn live_native_authorization_loss_cancels_every_dependent() {
        let mut api = fixture();
        api.token = Some("fixture".into());
        let first = api.dispatch_live("model.patch", json!({}));
        let write = live_request(&mut api);
        let second = api.dispatch_live("model.patch", json!({}));
        api.tx
            .send(Completion {
                id: write.id,
                purpose: write.purpose,
                unauthorized: true,
                subscription_expired: false,
                event_generation: None,
                result: Err("unauthorized".into()),
            })
            .unwrap();
        api.poll();
        assert!(api.login && !api.live_saving());
        assert!(api.take(first).unwrap().is_err());
        assert!(api.take(second).unwrap().is_err());
        assert!(requests(&mut api).is_empty());
    }

    #[test]
    fn staged_dispatch_and_operation_stay_separate_from_live_saves() {
        let mut api = fixture();
        let first = api.dispatch("providers_models", "model.patch", json!({}));
        let second = api.operation("providers_models", "provider.add", json!({}));
        let sent = requests(&mut api);
        assert_eq!(sent.len(), 2);
        for request in &sent {
            assert!(request.body["params"].get("apply").is_none());
            assert_eq!(request.body["params"]["revision"], 7);
        }
        complete(&api, first, Purpose::Dispatch, Ok(json!({"revision":8})));
        complete(&api, second, Purpose::Call, Ok(json!({"revision":9})));
        api.poll();
        assert_eq!(api.take(first).unwrap().unwrap()["revision"], 8);
        assert_eq!(api.take(second).unwrap().unwrap()["revision"], 9);
        assert!(!api.live_saving());
        assert!(
            api.message
                .as_ref()
                .is_none_or(|(_, message)| message != "Changes saved.")
        );
    }

    #[test]
    fn legacy_auto_apply_tracks_both_request_identities() {
        let mut api = fixture();
        let first = api.dispatch_apply("runtime", "set_setting", json!({}));
        let second = api.dispatch_apply("webdav", "patch", json!({}));
        requests(&mut api);
        complete(&api, first, Purpose::Dispatch, Ok(json!({"revision":8})));
        complete(&api, second, Purpose::Dispatch, Ok(json!({"revision":9})));
        api.poll();
        let sent = requests(&mut api);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body["method"], "apply");
        assert_eq!(
            sent[0].body["params"],
            json!({"domain":"runtime","revision":8})
        );
        assert_eq!(
            sent[1].body["params"],
            json!({"domain":"webdav","revision":9})
        );
        assert!(api.auto_apply_requests.is_empty());
    }

    #[test]
    fn pending_draft_guard_is_localized_without_product_or_secret_details() {
        for english in [false, true] {
            let value = serde_json::to_vec(
                &json!({"ok":false,"error":{"code":"unapplied_changes","message":"not used"}}),
            )
            .unwrap();
            assert_eq!(
                super::decode(400, &value, true, english).unwrap_err(),
                live_message(LiveError::Draft, english)
            );
        }
    }
}

fn system_prefers_english() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        return web_sys::window()
            .and_then(|window| window.navigator().language())
            .is_some_and(|language| !language.to_ascii_lowercase().starts_with("zh"));
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{c_char, c_void};
        const UTF8: u32 = 0x0800_0100;
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFLocaleCopyCurrent() -> *const c_void;
            fn CFLocaleGetIdentifier(locale: *const c_void) -> *const c_void;
            fn CFStringGetCString(
                string: *const c_void,
                buffer: *mut c_char,
                buffer_size: isize,
                encoding: u32,
            ) -> u8;
            fn CFRelease(value: *const c_void);
        }
        // SAFETY: Core Foundation returns a retained locale and identifier;
        // the copied locale is released after copying the identifier to a
        // fixed UTF-8 buffer.
        unsafe {
            let locale = CFLocaleCopyCurrent();
            if locale.is_null() {
                return locale_prefers_english(None);
            }
            let identifier = CFLocaleGetIdentifier(locale);
            let mut buffer = [0 as c_char; 128];
            let copied = !identifier.is_null()
                && CFStringGetCString(identifier, buffer.as_mut_ptr(), buffer.len() as isize, UTF8)
                    != 0;
            CFRelease(locale);
            let value = copied.then(|| {
                std::ffi::CStr::from_ptr(buffer.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            });
            return locale_prefers_english(value.as_deref());
        }
    }
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultLocaleName(name: *mut u16, size: i32) -> i32;
        }
        let mut buffer = [0u16; 85];
        // SAFETY: the buffer has the documented LOCALE_NAME_MAX_LENGTH slots.
        let length = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };
        let value = (length > 0)
            .then(|| String::from_utf16_lossy(&buffer[..length.saturating_sub(1) as usize]));
        return locale_prefers_english(value.as_deref());
    }
    #[cfg(not(any(target_arch = "wasm32", target_os = "macos", target_os = "windows")))]
    {
        let value = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .into_iter()
            .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()));
        locale_prefers_english(value.as_deref())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn locale_prefers_english(locale: Option<&str>) -> bool {
    !locale.is_some_and(|value| {
        value
            .split(['.', '@'])
            .next()
            .is_some_and(|language| language.to_ascii_lowercase().starts_with("zh"))
    })
}

fn decode(status: u16, bytes: &[u8], ipc: bool, english: bool) -> Reply {
    let mut data = serde_json::from_slice::<Value>(bytes)
        .map_err(|_| format!("无法读取服务响应（HTTP {status}）"))?;
    if (200..300).contains(&status) && (!ipc || data["ok"] == true) {
        return Ok(if ipc { data["result"].take() } else { data });
    }
    let error = &data["error"];
    if english {
        let message = match error["code"].as_str().unwrap_or_default() {
            "revision_conflict" => "Configuration changed. Refresh and review it before retrying.",
            "unapplied_changes" => live_message(LiveError::Draft, true),
            "relay_groups_unavailable" => "Refresh the station resources and groups first.",
            "relay_dependencies" => "Routes still use this key. Update those routes first.",
            "relay_write_unconfirmed" => {
                "The station operation is unconfirmed. Apply again to reconcile it."
            }
            "relay_login_rejected" => {
                "The station rejected the login. Check the username and password."
            }
            "relay_session_limit" => "The station session limit has been reached.",
            "relay_login_verification_required" => {
                "Additional verification is required at the station."
            }
            "relay_unreachable" => "Cannot connect to the station.",
            "relay_session_rejected" => "The station session expired. Sign in again.",
            "invalid_config" => "Configuration validation failed. Check the fields and format.",
            _ => error["message"]
                .as_str()
                .or_else(|| error.as_str())
                .unwrap_or("The service could not complete the operation."),
        };
        return Err(message.to_owned());
    }
    let message = match error["code"].as_str().unwrap_or_default() {
        "revision_conflict" => "配置已变化，请刷新并核对后重试。",
        "unapplied_changes" => live_message(LiveError::Draft, false),
        "relay_groups_unavailable" => "请先刷新站点资源和分组。",
        "relay_dependencies" => "密钥仍被线路使用，请先处理关联线路。",
        "relay_write_unconfirmed" => "站点操作尚未确认，请再次应用以核对结果。",
        "relay_login_rejected" => "站点拒绝登录，请核对账号和密码。",
        "relay_session_limit" => "已达到站点的会话上限。",
        "relay_login_verification_required" => "需要在站点完成额外验证。",
        "relay_unreachable" => "无法连接站点。",
        "relay_session_rejected" => "站点会话已失效，请重新登录。",
        "invalid_config" => "配置未通过校验，请检查格式和字段。",
        _ => error["message"]
            .as_str()
            .or_else(|| error.as_str())
            .unwrap_or("服务未能完成操作。"),
    };
    Err(message.to_owned())
}
