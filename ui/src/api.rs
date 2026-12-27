use eframe::egui;
use serde_json::{Value, json};
use std::time::Duration;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

type Reply = Result<Value, String>;
#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    Call,
    Snapshot,
    Dispatch,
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

pub(crate) struct Api {
    pub snapshot: Value,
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
    event_refresh_pending: bool,
    event_generation: Arc<AtomicU64>,
    event_retry_at: Option<web_time::Instant>,
    event_retry_delay: Duration,
    auto_apply_request: Option<(u64, String)>,
    auto_apply_pending: Option<String>,
    system_english: bool,
    tx: mpsc::Sender<Completion>,
    rx: mpsc::Receiver<Completion>,
    replies: HashMap<u64, Reply>,
}
impl Api {
    pub fn context(&self) -> &egui::Context {
        &self.ctx
    }
    pub fn english(&self) -> bool {
        match self.snapshot["language"].as_str() {
            Some("en") => true,
            Some("zh-Hans") => false,
            _ => self.system_english,
        }
    }
    pub fn is_web(&self) -> bool {
        self.token.is_none()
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
        let mut api = Self {
            snapshot: Value::Null,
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
            event_refresh_pending: false,
            event_generation: Arc::new(AtomicU64::new(0)),
            event_retry_at: None,
            event_retry_delay: Duration::from_secs(1),
            auto_apply_request: None,
            auto_apply_pending: None,
            system_english: system_prefers_english(),
            tx,
            rx,
            replies: HashMap::new(),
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
        self.replies.remove(&id)
    }
    #[cfg(test)]
    pub(crate) fn insert_test_reply(&mut self, id: u64, result: Result<Value, String>) {
        self.replies.insert(id, result);
    }
    pub fn refresh(&mut self) {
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
        self.rpc("subscribe", json!({}), Purpose::Subscribe);
    }
    pub fn host(&mut self, path: &str, body: Value) -> u64 {
        self.send(path, body, Purpose::Call)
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
        self.busy = true;
        self.send("/web/logout", json!({}), Purpose::Logout);
    }
    pub fn dispatch(&mut self, domain: &str, kind: &str, payload: Value) -> u64 {
        self.rpc("dispatch",json!({"revision":self.snapshot["revision"],"action":{"domain":domain,"type":kind,"payload":payload}}),Purpose::Dispatch)
    }
    pub fn dispatch_apply(&mut self, domain: &str, kind: &str, payload: Value) -> u64 {
        let id = self.dispatch(domain, kind, payload);
        self.auto_apply_request = Some((id, domain.to_owned()));
        id
    }
    /// Service commands are not a configuration domain: the original sends the
    /// action without one, and the Core contract only accepts the ten domains.
    pub fn service(&mut self, kind: &str, payload: Value) -> u64 {
        self.rpc(
            "dispatch",
            json!({"revision":self.snapshot["revision"],"action":{"type":kind,"payload":payload}}),
            Purpose::Dispatch,
        )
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
                    let client = reqwest::blocking::Client::builder()
                        .no_proxy()
                        .redirect(reqwest::redirect::Policy::none())
                        .connect_timeout(std::time::Duration::from_secs(10))
                        .build()
                        .map_err(|e| format!("无法连接服务：{e}"))?;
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
        self.snapshot = Value::Null;
        self.message = None;
        self.since = self.seq;
        self.replies.clear();
        self.login = true;
        self.busy = false;
        self.committing = false;
        self.loading = false;
        self.epoch += 1;
        self.event_subscription = false;
        self.event_refresh_pending = false;
        self.event_generation.fetch_add(1, Ordering::AcqRel);
        self.event_retry_at = None;
        self.event_retry_delay = Duration::from_secs(1);
        self.auto_apply_request = None;
        self.auto_apply_pending = None;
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
            if id <= self.since || (purpose == Purpose::Snapshot && id != self.snapshot_id) {
                continue;
            }
            if unauthorized
                && (self.token.is_none() || matches!(purpose, Purpose::Subscribe | Purpose::Event))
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
                        if !result.as_ref().is_ok_and(should_refresh_for_event) {
                            continue;
                        }
                        if self.loading {
                            self.event_refresh_pending = true;
                        } else {
                            self.refresh();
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
                    match result {
                        Ok(mut v) if v["snapshot"]["revision"].is_u64() => {
                            self.snapshot = v["snapshot"].take();
                            self.login = false;
                            if self.event_refresh_pending {
                                self.event_refresh_pending = false;
                                self.refresh();
                            }
                            if let Some(domain) = self.auto_apply_pending.take()
                                && self.snapshot["drafts"][domain.as_str()]["dirty"] == true
                            {
                                self.commit(&domain, true);
                            }
                        }
                        Ok(_) => self.error("服务没有返回有效的配置快照。"),
                        Err(e) => self.error(e),
                    }
                }
                Purpose::Commit | Purpose::Reload => {
                    self.committing = false;
                    match result {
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
                Purpose::Dispatch | Purpose::Call => {
                    if purpose == Purpose::Dispatch {
                        match &result {
                            Ok(_) => {
                                self.refresh();
                                let auto_apply = self
                                    .auto_apply_request
                                    .as_ref()
                                    .is_some_and(|(pending, _)| *pending == id);
                                if auto_apply {
                                    let (_, domain) =
                                        self.auto_apply_request.take().expect("auto apply request");
                                    self.auto_apply_pending = Some(domain);
                                } else {
                                    self.notice(if self.english() {
                                        "Changes staged. Apply them to take effect."
                                    } else {
                                        "已暂存更改，应用后生效。"
                                    })
                                }
                            }
                            Err(e) => {
                                if self
                                    .auto_apply_request
                                    .as_ref()
                                    .is_some_and(|(pending, _)| *pending == id)
                                {
                                    self.auto_apply_request = None;
                                }
                                self.error(e)
                            }
                        }
                    }
                    self.replies.insert(id, result);
                }
            }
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
