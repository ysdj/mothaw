use crate::Api;
use crate::SemiboldText;
#[cfg(target_os = "macos")]
use crate::native_relay_login::Browser as NativeBrowser;
use crate::theme::ThemeTokens;
use base64::Engine;
use eframe::egui::{self, RichText, Ui};
use serde_json::{Value, json};

mod dialogs;
mod group;
use dialogs::Dialog;
pub(crate) use group::GroupSheet;

const DOMAIN: &str = "relay_accounts";

#[derive(Default)]
pub(crate) struct Relay {
    dialog: Option<Dialog>,
    pending: Option<Pending>,
    error: Option<String>,
    remember_prompt: Option<RememberPrompt>,
    mirror_request: Option<u64>,
    mirror_texture: Option<egui::TextureHandle>,
    mirror_next: Option<web_time::Instant>,
    mirror_events: Vec<Value>,
    #[cfg(target_os = "macos")]
    native_browser: Option<NativeBrowser>,
    dashboard_request: Option<u64>,
    #[cfg(target_os = "macos")]
    dashboard: Option<NativeBrowser>,
    completed_login: Option<(String, String)>,
    login_issue: Option<(String, String)>,
}

struct Pending {
    id: u64,
    action: &'static str,
    payload: Option<Value>,
    login_id: Option<String>,
    next_poll: web_time::Instant,
    started_at: web_time::Instant,
    cancel_requested: bool,
    cancel_notice: Option<String>,
}

struct RememberPrompt {
    account_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RememberChoice {
    SessionOnly,
    Remember,
    RememberAndAutoGroup,
}

impl RememberChoice {
    fn request(self, account_id: &str) -> Value {
        match self {
            Self::SessionOnly => json!({"account_id": account_id, "remember": false}),
            Self::Remember => json!({"account_id": account_id, "remember": true}),
            Self::RememberAndAutoGroup => json!({
                "account_id": account_id,
                "remember": true,
                "auto_grouping": true
            }),
        }
    }
}

const BROWSER_LOGIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn rows(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn account_display_name(account: &Value, english: bool) -> String {
    let username = text(&account["username"]).trim();
    if !username.is_empty() {
        return username.to_owned();
    }
    let label = text(&account["label"]).trim();
    if !label.is_empty() && !label.starts_with("http://") && !label.starts_with("https://") {
        return label.to_owned();
    }
    let host = text(&account["origin"])
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or_default();
    if host.is_empty() {
        if english {
            "Unnamed account".to_owned()
        } else {
            "未命名账号".to_owned()
        }
    } else {
        host.to_owned()
    }
}

impl Relay {
    fn start_login_request(api: &mut Api, payload: Value) -> (u64, &'static str) {
        #[cfg(target_os = "macos")]
        if !api.is_web() {
            return (
                api.desktop_relay(crate::RelayRequest::Login(payload)),
                "native_start",
            );
        }
        (
            api.host("/host/relay/browser/start", payload),
            "browser_start",
        )
    }

    pub(crate) fn start_browser_login(&mut self, api: &mut Api, payload: Value) {
        if self.pending.is_some() {
            return;
        }
        if let Some(account_id) = payload["account_id"].as_str() {
            self.clear_login_issue(account_id);
        }
        self.error = None;
        self.dialog = None;
        let (id, action) = Self::start_login_request(api, payload.clone());
        self.pending = Some(Pending {
            id,
            action,
            payload: Some(payload),
            login_id: None,
            next_poll: web_time::Instant::now(),
            started_at: web_time::Instant::now(),
            cancel_requested: false,
            cancel_notice: None,
        });
    }

    pub(crate) fn open_dashboard(&mut self, api: &mut Api, payload: Value) {
        if self.dashboard_request.is_some() {
            return;
        }
        #[cfg(target_os = "macos")]
        if !api.is_web() {
            self.dashboard_request =
                Some(api.desktop_relay(crate::RelayRequest::Dashboard(payload)));
            return;
        }
        self.dashboard_request = Some(api.host("/host/relay/browser/dashboard", payload));
    }

    fn poll_dashboard(&mut self, api: &mut Api) {
        #[cfg(target_os = "macos")]
        if self.dashboard.as_ref().is_some_and(|view| !view.is_open()) {
            self.dashboard = None;
        }
        let Some(id) = self.dashboard_request else {
            return;
        };
        let Some(reply) = api.take(id) else { return };
        self.dashboard_request = None;
        match reply {
            #[cfg(target_os = "macos")]
            Ok(config) if !api.is_web() => match NativeBrowser::open(&config, api.english()) {
                Ok(view) => self.dashboard = Some(view),
                Err(error) => api.error(error),
            },
            Ok(result) if result["opened"] == true => (),
            Ok(_) => api.error(if api.english() {
                "Could not open the station dashboard."
            } else {
                "无法打开站点仪表盘。"
            }),
            Err(error) => api.error(error),
        }
    }

    pub(crate) fn take_completed_login(&mut self) -> Option<(String, String)> {
        self.completed_login.take()
    }

    pub(crate) fn login_issue_for(&self, account_id: &str) -> bool {
        self.login_issue
            .as_ref()
            .is_some_and(|(current, _)| current == account_id)
    }

    pub(crate) fn login_issue_message(&self, account_id: &str) -> Option<&str> {
        self.login_issue
            .as_ref()
            .filter(|(current, _)| current == account_id)
            .map(|(_, message)| message.as_str())
    }

    pub(crate) fn clear_login_issue(&mut self, account_id: &str) {
        if self.login_issue_for(account_id) {
            self.login_issue = None;
        }
    }

    pub(crate) fn mark_login_unconfirmed(&mut self, account_id: &str, error: &str) {
        if !account_id.is_empty() {
            self.login_issue = Some((account_id.to_owned(), error.to_owned()));
        }
    }

    pub(crate) fn login_in_flight(&self) -> bool {
        self.pending.as_ref().is_some_and(|task| {
            matches!(
                task.action,
                "login"
                    | "browser_start"
                    | "browser_poll"
                    | "browser_cancel"
                    | "native_start"
                    | "native_poll"
            )
        })
    }

    /// The browser sign-in surface is still waiting for an answer. Cancelling
    /// ends that phase immediately even while the host is finishing its own
    /// cleanup request, matching the original wizard's `loginPhase`.
    pub(crate) fn sign_in_active(&self) -> bool {
        self.pending.as_ref().is_some_and(|task| {
            !task.cancel_requested
                && matches!(
                    task.action,
                    "login" | "browser_start" | "browser_poll" | "native_start" | "native_poll"
                )
        })
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn login_account_id(&self) -> Option<&str> {
        self.pending
            .as_ref()
            .filter(|task| {
                matches!(
                    task.action,
                    "login"
                        | "browser_start"
                        | "browser_poll"
                        | "browser_cancel"
                        | "native_start"
                        | "native_poll"
                )
            })
            .and_then(|task| task.payload.as_ref())
            .and_then(|payload| payload["account_id"].as_str())
    }

    #[cfg(test)]
    pub(crate) fn pending_request_id(&self) -> Option<u64> {
        self.pending.as_ref().map(|task| task.id)
    }

    pub(crate) fn cancel_login(&mut self, api: &mut Api) {
        self.dialog = None;
        self.cancel_browser(api, None);
    }

    fn drain_request(&mut self, api: &mut Api, request: Option<(&'static str, Value)>) {
        let Some((action, mut payload)) = request else {
            return;
        };
        let revision = api.snapshot["revision"].clone();
        self.error = None;
        if action == "browser_login" {
            self.start_browser_login(api, payload);
            return;
        }
        let id = match action {
            "login" | "resources" | "import" | "remember" => {
                if matches!(action, "resources" | "import") {
                    payload["revision"] = revision;
                }
                api.host(&format!("/host/relay/{action}"), payload)
            }
            _ => api.dispatch(DOMAIN, action, payload),
        };
        self.pending = Some(Pending {
            id,
            action,
            payload: None,
            login_id: None,
            next_poll: web_time::Instant::now(),
            started_at: web_time::Instant::now(),
            cancel_requested: false,
            cancel_notice: None,
        });
    }

    pub(crate) fn show_login_status(&mut self, ui: &mut Ui, api: &mut Api, english: bool) {
        let mut cancel = false;
        if let Some(pending) = &self.pending
            && pending.action != "remember"
        {
            ui.horizontal(|ui| {
                crate::spinner::show(ui);
                ui.label(match pending.action {
                    "login" | "browser_start" | "browser_poll" | "native_start" | "native_poll" => {
                        if english {
                            "Signing in…"
                        } else {
                            "正在登录站点…"
                        }
                    }
                    "browser_cancel" => {
                        if english {
                            "Cancelling browser sign-in…"
                        } else {
                            "正在取消浏览器登录…"
                        }
                    }
                    _ => {
                        if english {
                            "Saving changes…"
                        } else {
                            "正在保存更改…"
                        }
                    }
                });
                if matches!(
                    pending.action,
                    "browser_start" | "browser_poll" | "native_start" | "native_poll"
                ) {
                    let label = if english {
                        "Cancel sign-in"
                    } else {
                        "取消登录"
                    };
                    if crate::kit::Button::secondary(label).show(ui).clicked() {
                        cancel = true;
                    }
                }
            });
        }
        if cancel {
            self.cancel_browser(api, None);
            self.dialog = None;
        }
        if self.dialog.is_none()
            && let Some(error) = self.error.as_deref()
        {
            ui.colored_label(ui.tokens().destructive, error);
        }
    }

    fn show_mirror(&mut self, ui: &mut Ui, api: &mut Api, english: bool) {
        if self.mirror_next.is_some()
            && let Some(login_id) = self.pending.as_ref().and_then(|task| task.login_id.clone())
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(200));
            let mut events = Vec::new();
            let keyboard_focused;
            if let Some(texture) = &self.mirror_texture {
                ui.label(if english {
                    "Sign in using the temporary browser window below."
                } else {
                    "请在下方临时浏览器窗口完成登录。"
                });
                let width = ui
                    .ctx()
                    .content_rect()
                    .width()
                    .min(ui.ctx().content_rect().height() * 560. / 820.)
                    * 0.82;
                let size = egui::vec2(width, width * 820. / 560.);
                let image =
                    egui::Image::new((texture.id(), size)).sense(egui::Sense::click_and_drag());
                let response = ui.add(image);
                keyboard_focused = response.hovered() || response.has_focus();
                if let Some(pos) = response.hover_pos() {
                    let x = (pos.x - response.rect.left()) / response.rect.width() * 560.0;
                    let y = (pos.y - response.rect.top()) / response.rect.height() * 820.0;
                    if response.hovered() {
                        events.push(json!({"type":"mouseMoved","x":x,"y":y}));
                    }
                    if response.clicked() {
                        events.push(json!({"type":"mousePressed","x":x,"y":y,"button":"left","click_count":1}));
                        events.push(json!({"type":"mouseReleased","x":x,"y":y,"button":"left","click_count":1}));
                    }
                }
            } else {
                keyboard_focused = false;
            }
            ui.input(|input| {
                if !keyboard_focused {
                    return;
                }
                for event in &input.events {
                    match event {
                        egui::Event::Text(value) if !value.is_empty() && value.len() <= 16 => {
                            events.push(json!({"type":"char","text":value}));
                        }
                        egui::Event::Key {
                            key,
                            pressed,
                            repeat: false,
                            ..
                        } => {
                            let name = match key {
                                egui::Key::Enter => "Enter",
                                egui::Key::Tab => "Tab",
                                egui::Key::Backspace => "Backspace",
                                egui::Key::Delete => "Delete",
                                egui::Key::Escape => "Escape",
                                egui::Key::ArrowUp => "ArrowUp",
                                egui::Key::ArrowDown => "ArrowDown",
                                egui::Key::ArrowLeft => "ArrowLeft",
                                egui::Key::ArrowRight => "ArrowRight",
                                _ => "",
                            };
                            if !name.is_empty() {
                                events.push(
                                    json!({"type":if *pressed{"keyDown"}else{"keyUp"},"key":name}),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            });
            self.mirror_events.extend(events);
            if self.mirror_request.is_none()
                && self
                    .mirror_next
                    .is_none_or(|next| web_time::Instant::now() >= next)
            {
                self.mirror_request = Some(api.host(
                    "/host/relay/browser/mirror",
                    json!({"login_id":login_id,"events":self.mirror_events.drain(..self.mirror_events.len().min(32)).collect::<Vec<_>>()}),
                ));
                self.mirror_next =
                    Some(web_time::Instant::now() + std::time::Duration::from_millis(200));
            }
        }
    }

    pub(crate) fn show_overlays(&mut self, ctx: &egui::Context, api: &mut Api) {
        let english = api.english();
        let dirty = api.snapshot["drafts"][DOMAIN]["dirty"] == true;
        let mut request = None;
        if let Some(dialog) = self.dialog.as_mut() {
            let close = dialog.show(
                ctx,
                dirty,
                self.pending.is_some() || api.committing,
                self.error.as_deref(),
                english,
                &mut request,
            );
            if close {
                self.cancel_browser(api, None);
                self.dialog = None;
                self.error = None;
            }
        }
        if self.mirror_next.is_some() && self.sign_in_active() {
            let modal = egui::Modal::new(egui::Id::new("relay-station-browser")).show(ctx, |ui| {
                self.show_mirror(ui, api, english);
                crate::kit::Button::secondary(if english {
                    "Cancel sign-in"
                } else {
                    "取消登录"
                })
                .show(ui)
                .clicked()
            });
            if modal.inner || modal.should_close() {
                self.cancel_login(api);
            }
        }
        self.show_remember_password_prompt(ctx, english, &mut request);
        self.drain_request(api, request);
    }

    fn show_remember_password_prompt(
        &mut self,
        ctx: &egui::Context,
        english: bool,
        request: &mut Request,
    ) {
        let Some(prompt) = self.remember_prompt.as_ref() else {
            return;
        };
        let account_id = prompt.account_id.clone();
        let mut answer = None;
        let tokens = ctx.tokens();
        egui::Modal::new(egui::Id::new("relay-remember-password"))
            .frame(
                egui::Frame::NONE
                    .fill(tokens.background)
                    .stroke(egui::Stroke::new(1.0_f32, tokens.input))
                    .corner_radius(11.)
                    .inner_margin(egui::Margin::same(20)),
            )
            .show(ctx, |ui| {
                let available = (ctx.content_rect().width() - 64.).max(120.);
                let row_width = if english { 750. } else { 444. };
                let stacked = available < row_width;
                let preferred = if stacked { 380. } else { row_width };
                ui.set_width(available.min(preferred));
                let default_pressed = crate::kit::default_enter(ui);
                ui.add(
                    egui::Label::new(
                        RichText::new(if english {
                            "Remember the password?"
                        } else {
                            "是否记住密码？"
                        })
                        .size(crate::UI_FONT_SIZE)
                        .semibold(),
                    )
                    .truncate(),
                );
                ui.add_space(11.);
                ui.add(
                    egui::Label::new(if english {
                        "Save the password on this device to enable automatic sign-in next time. “Remember Password and Auto-Group” also arranges this station’s keys one per group; “Session Only” keeps just the current sign-in state."
                    } else {
                        "密码将保存到本机，下次可自动登录。选择「记住密码并自动分组」会同时把该站点的密钥按分组整理；选择「仅记住登录态」只保留本次登录状态。"
                    })
                    .wrap(),
                );
                ui.add_space(11.);
                let spacing = 8.;
                let (width, layout) = if stacked {
                    (ui.available_width(), egui::Layout::top_down(egui::Align::Min))
                } else {
                    ((ui.available_width() - spacing * 2.) / 3., egui::Layout::left_to_right(egui::Align::Center))
                };
                ui.with_layout(layout, |ui| {
                    ui.spacing_mut().item_spacing = egui::Vec2::splat(spacing);
                    if crate::kit::Button::secondary(if english { "Session Only" } else { "仅记住登录态" }).answer(ui, width).clicked()
                    {
                        answer = Some(RememberChoice::SessionOnly);
                    }
                    if crate::kit::Button::primary(if english { "Remember Password" } else { "记住密码" }).answer(ui, width).clicked()
                    {
                        answer = Some(RememberChoice::Remember);
                    }
                    if crate::kit::Button::secondary(if english { "Remember Password and Auto-Group" } else { "记住密码并自动分组" }).answer(ui, width).clicked()
                    {
                        answer = Some(RememberChoice::RememberAndAutoGroup);
                    }
                });
                if answer.is_none() && default_pressed {
                    answer = Some(RememberChoice::Remember);
                }
            });
        if answer.is_none() && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            answer = Some(RememberChoice::SessionOnly);
        }
        if let Some(choice) = answer {
            self.remember_prompt = None;
            *request = Some(("remember", choice.request(&account_id)));
        }
    }

    fn cancel_browser(&mut self, api: &mut Api, notice: Option<String>) {
        let Some(task) = self.pending.as_mut() else {
            return;
        };
        if task.action == "login" {
            // The native browser promise is abandoned as soon as sign-in is
            // stopped. Keep the request tracked until its answer arrives so a
            // late success cannot land an account or a late error repaint the
            // wizard after it has left the sign-in panel.
            task.cancel_requested = true;
            return;
        }
        #[cfg(target_os = "macos")]
        if matches!(task.action, "native_start" | "native_poll") {
            self.native_browser = None;
            task.cancel_requested = true;
            task.cancel_notice = notice;
            if task.id == 0 {
                self.error = task.cancel_notice.take();
                self.pending = None;
            }
            return;
        }
        if !matches!(task.action, "browser_start" | "browser_poll") {
            return;
        }
        task.cancel_requested = true;
        task.cancel_notice = notice;
        if let Some(login_id) = task.login_id.as_ref() {
            task.action = "browser_cancel";
            task.id = api.host("/host/relay/browser/cancel", json!({"login_id":login_id}));
        }
    }

    pub(crate) fn poll(&mut self, api: &mut Api) {
        self.poll_dashboard(api);
        if let Some(id) = self.mirror_request {
            if let Some(reply) = api.take(id) {
                if let Ok(result) = reply
                    && let Some(encoded) = result["png_base64"].as_str()
                    && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded)
                    && let Ok(image) = image::load_from_memory(&bytes)
                {
                    let image = image.to_rgba8();
                    let color = egui::ColorImage::from_rgba_unmultiplied(
                        [image.width() as usize, image.height() as usize],
                        image.as_raw(),
                    );
                    if let Some(texture) = self.mirror_texture.as_mut() {
                        texture.set(color, egui::TextureOptions::LINEAR);
                    } else {
                        self.mirror_texture = Some(api.context().load_texture(
                            "relay-browser-mirror",
                            color,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                }
                self.mirror_request = None;
            }
        }
        let timed_out = self.pending.as_ref().is_some_and(|task| {
            matches!(
                task.action,
                "browser_start" | "browser_poll" | "native_start" | "native_poll"
            ) && !task.cancel_requested
                && task.started_at.elapsed() >= BROWSER_LOGIN_TIMEOUT
        });
        if timed_out {
            let notice = if api.english() {
                "Browser sign-in timed out and was cancelled."
            } else {
                "浏览器登录等待超时，已取消本次登录。"
            };
            self.cancel_browser(api, Some(notice.into()));
        }
        let Some(task) = self.pending.as_mut() else {
            return;
        };
        #[cfg(target_os = "macos")]
        if task.action == "native_poll" && !task.cancel_requested {
            api.context()
                .request_repaint_after(std::time::Duration::from_millis(200));
            let browser = self.native_browser.as_mut().expect("active sign-in window");
            if !browser.is_open() {
                let message = if api.english() {
                    "The sign-in window was closed before sign-in finished."
                } else {
                    "登录完成前已关闭登录窗口。"
                };
                self.cancel_browser(api, Some(message.into()));
                return;
            }
            if task.id == 0 {
                if let Some(request) =
                    browser.poll(api.context(), task.payload.as_ref().expect("station login"))
                {
                    task.id = api.desktop_relay(request);
                }
                return;
            }
        }
        if task.action == "browser_poll" && task.id == 0 {
            if web_time::Instant::now() >= task.next_poll {
                let Some(login_id) = task.login_id.as_ref() else {
                    self.pending = None;
                    return;
                };
                task.id = api.host("/host/relay/browser/poll", json!({"login_id":login_id}));
            }
            return;
        }
        let id = task.id;
        let action = task.action;
        let Some(reply) = api.take(id) else { return };
        let cancelled = self
            .pending
            .as_ref()
            .is_some_and(|task| task.cancel_requested);
        let cancel_notice = self
            .pending
            .as_ref()
            .filter(|task| task.cancel_requested)
            .and_then(|task| task.cancel_notice.clone());
        let pending_account_id = self
            .pending
            .as_ref()
            .and_then(|task| task.payload.as_ref())
            .and_then(|payload| payload["account_id"].as_str())
            .unwrap_or_default()
            .to_owned();
        match reply {
            Ok(result) if action == "browser_start" => {
                if result["status"] != "waiting" {
                    if cancelled {
                        self.pending = None;
                        self.dialog = None;
                        self.error = cancel_notice;
                        return;
                    }
                    let english = api.english();
                    let reason = result["reason"].as_str().unwrap_or("unsupported");
                    let fallback = self.pending.as_ref().and_then(|task| task.payload.clone());
                    self.pending = None;
                    self.error = Some(match (reason, english) {
                        ("no_browser", true) => "No browser this app can open was found on this machine, so the station page cannot be shown. Install Chrome, Chromium, or Edge and try again.".into(),
                        ("no_browser", false) => "本机没有找到可供本应用打开的浏览器，无法显示站点页面。请安装 Chrome、Chromium 或 Edge 后重试。".into(),
                        ("launch_failed", true) => "The browser did not reach the station’s sign-in page. Sign in with the station account below, or try again in a moment.".into(),
                        ("launch_failed", false) => "浏览器没有成功打开站点登录页。请在这里用账号密码登录，或稍后重试。".into(),
                        (_, true) => format!("Browser sign-in unavailable: {reason}."),
                        (_, false) => format!("浏览器登录不可用：{reason}。"),
                    });
                    if let Some(payload) = fallback {
                        self.dialog = Some(Dialog::login_pending(payload));
                    }
                    return;
                }
                let Some(task) = self.pending.as_mut() else {
                    return;
                };
                let Some(login_id) = result["login_id"].as_str() else {
                    self.pending = None;
                    self.error = if cancelled {
                        cancel_notice
                    } else {
                        Some(if api.english() {
                            "Browser sign-in did not return a login id.".into()
                        } else {
                            "浏览器登录没有返回会话编号。".into()
                        })
                    };
                    return;
                };
                task.login_id = Some(login_id.to_owned());
                self.mirror_texture = None;
                self.mirror_next = result["mirror"].is_object().then(web_time::Instant::now);
                if task.cancel_requested {
                    task.action = "browser_cancel";
                    task.id = api.host("/host/relay/browser/cancel", json!({"login_id":login_id}));
                } else {
                    task.action = "browser_poll";
                    task.id = api.host("/host/relay/browser/poll", json!({"login_id":login_id}));
                    task.next_poll = web_time::Instant::now() + std::time::Duration::from_secs(1);
                }
            }
            #[cfg(target_os = "macos")]
            Ok(result) if action == "native_start" => {
                if cancelled {
                    self.pending = None;
                    self.dialog = None;
                    self.error = cancel_notice;
                    return;
                }
                let opened = NativeBrowser::open(&result, api.english());
                match opened {
                    Ok(browser) => {
                        self.native_browser = Some(browser);
                        if let Some(task) = self.pending.as_mut() {
                            task.action = "native_poll";
                            task.id = 0;
                            task.next_poll = web_time::Instant::now();
                        }
                    }
                    Err(error) => {
                        self.pending = None;
                        self.error = Some(error);
                    }
                }
            }
            Ok(result)
                if matches!(action, "browser_poll" | "native_poll")
                    && result["status"] == "waiting" =>
            {
                if cancelled {
                    #[cfg(target_os = "macos")]
                    {
                        self.native_browser = None;
                    }
                    self.pending = None;
                    if cancel_notice.as_deref().is_some_and(|notice| {
                        notice.contains("超时") || notice.contains("timed out")
                    }) {
                        self.mark_login_unconfirmed(
                            &pending_account_id,
                            cancel_notice.as_deref().unwrap_or_default(),
                        );
                    }
                    self.error = cancel_notice;
                    return;
                }
                if let Some(task) = self.pending.as_mut() {
                    task.id = 0;
                    task.next_poll = web_time::Instant::now() + std::time::Duration::from_secs(1);
                }
            }
            Ok(result)
                if matches!(action, "browser_poll" | "native_poll")
                    && result["status"] == "signed_in" =>
            {
                if cancelled {
                    #[cfg(target_os = "macos")]
                    {
                        self.native_browser = None;
                    }
                    self.pending = None;
                    self.dialog = None;
                    if cancel_notice.as_deref().is_some_and(|notice| {
                        notice.contains("超时") || notice.contains("timed out")
                    }) {
                        self.mark_login_unconfirmed(
                            &pending_account_id,
                            cancel_notice.as_deref().unwrap_or_default(),
                        );
                    }
                    self.error = cancel_notice;
                    return;
                }
                let account_id = result["account_id"].as_str().unwrap_or_default().to_owned();
                self.pending = None;
                self.dialog = None;
                self.error = None;
                #[cfg(target_os = "macos")]
                {
                    self.native_browser = None;
                }
                self.mirror_texture = None;
                self.mirror_next = None;
                self.mirror_events.clear();
                if account_id.is_empty() {
                    self.error = Some(if api.english() {
                        "Browser sign-in did not return an account id.".into()
                    } else {
                        "浏览器登录没有返回账号标识。".into()
                    });
                    return;
                }
                if result["remember_password"] != true && result["can_remember_password"] == true {
                    self.remember_prompt = Some(RememberPrompt {
                        account_id: account_id.clone(),
                    });
                }
                let completed_username = result["username"].as_str().unwrap_or_default().to_owned();
                api.notice(if api.english() {
                    "Signed in. Matching providers now show these API keys automatically."
                } else {
                    "登录成功。基础 URL 匹配的供应商会自动显示这些 API 密钥。"
                });
                self.clear_login_issue(&account_id);
                self.completed_login = Some((account_id, completed_username));
                api.refresh();
            }
            Ok(result) if action == "browser_poll" && result["status"] == "captured" => {
                let Some(task) = self.pending.as_mut() else {
                    return;
                };
                let Some(mut payload) = task.payload.take() else {
                    self.pending = None;
                    return;
                };
                let session = &result["session"];
                payload["cookie"] = session["cookie"].clone();
                payload["access_token"] = session["access_token"].clone();
                payload["refresh_token"] = session["refresh_token"].clone();
                payload["username"] = session["username"].clone();
                payload["user_id"] = session["user_id"].clone();
                task.action = "login";
                task.id = api.host("/host/relay/login", payload);
                task.login_id = None;
            }
            Ok(result) if matches!(action, "browser_poll" | "native_poll") => {
                #[cfg(target_os = "macos")]
                {
                    self.native_browser = None;
                }
                self.pending = None;
                let status = result["status"].as_str().unwrap_or("unknown");
                self.error = Some(if api.english() {
                    format!(
                        "{} ({status}).",
                        match status {
                            "closed" => "The sign-in window was closed before sign-in finished",
                            "expired" => "The sign-in flow expired",
                            _ => "Browser sign-in ended",
                        }
                    )
                } else {
                    format!(
                        "{}（{status}）。",
                        match status {
                            "closed" => "登录完成前已关闭登录窗口",
                            "expired" => "本次登录流程已过期",
                            _ => "浏览器登录已结束",
                        }
                    )
                });
                let message = self.error.clone().unwrap_or_default();
                self.mark_login_unconfirmed(&pending_account_id, &message);
            }
            Ok(_) if action == "browser_cancel" => {
                self.pending = None;
                if let Some(notice) = cancel_notice {
                    self.error = Some(notice);
                }
            }
            Ok(result) => {
                self.dialog = None;
                let english = api.english();
                match action {
                    "login"
                        if result["login_status"] == "signed_in"
                            && !result["account_id"].as_str().unwrap_or_default().is_empty() =>
                    {
                        if cancelled {
                            self.pending = None;
                            self.error = cancel_notice;
                            return;
                        }
                        api.notice(if english {
                            "Signed in. Matching providers now show these API keys automatically."
                        } else {
                            "登录成功。基础 URL 匹配的供应商会自动显示这些 API 密钥。"
                        });
                        let completed_id = result["account_id"]
                            .as_str()
                            .map(str::to_owned)
                            .or_else(|| {
                                self.pending
                                    .as_ref()
                                    .and_then(|task| task.payload.as_ref())
                                    .and_then(|payload| payload["account_id"].as_str())
                                    .map(str::to_owned)
                            })
                            .unwrap_or_default();
                        let completed_username =
                            result["username"].as_str().unwrap_or_default().to_owned();
                        if !completed_id.is_empty() {
                            self.completed_login = Some((completed_id, completed_username));
                        }
                        api.refresh();
                    }
                    "login" if cancelled => {
                        self.pending = None;
                        self.error = cancel_notice;
                    }
                    "login" => {
                        self.pending = None;
                        let message = if english {
                            "The station did not confirm this sign-in. The account remains unverified."
                        } else {
                            "站点未确认本次登录，账号仍标记为未确认。"
                        };
                        self.mark_login_unconfirmed(&pending_account_id, message);
                        self.error = Some(message.into());
                        api.error(message);
                    }
                    "resources" => {
                        api.notice(if english {
                            format!("Resources refreshed: {} keys.", result["resource_count"])
                        } else {
                            format!("已刷新资源，共 {} 把密钥。", result["resource_count"])
                        });
                        api.refresh();
                    }
                    "import" => {
                        api.notice(if english {
                            format!(
                                "Imported {} keys and {} models.",
                                result["resource_count"], result["model_count"]
                            )
                        } else {
                            format!(
                                "已导入 {} 把密钥、{} 个模型。",
                                result["resource_count"], result["model_count"]
                            )
                        });
                        api.refresh();
                    }
                    "remember" => api.refresh(),
                    _ => api.notice(if english {
                        "Changes applied."
                    } else {
                        "更改已生效。"
                    }),
                }
                self.pending = None;
            }
            Err(error) => {
                #[cfg(target_os = "macos")]
                if action == "native_poll" {
                    self.native_browser = None;
                }
                self.pending = None;
                if action == "remember" {
                    api.refresh();
                    return;
                }
                if cancelled {
                    if cancel_notice.as_deref().is_some_and(|notice| {
                        notice.contains("超时") || notice.contains("timed out")
                    }) {
                        self.mark_login_unconfirmed(
                            &pending_account_id,
                            cancel_notice.as_deref().unwrap_or_default(),
                        );
                    }
                    self.error = cancel_notice;
                    return;
                }
                if matches!(action, "browser_poll" | "native_poll" | "login") {
                    self.mark_login_unconfirmed(&pending_account_id, &error);
                }
                self.error = Some(error.clone());
                api.error(error);
            }
        }
    }
}

type Request = Option<(&'static str, Value)>;

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers, Pos2, RawInput, Rect, vec2};

    fn prompt_frame(
        relay: &mut Relay,
        english: bool,
        events: Vec<Event>,
    ) -> (egui::FullOutput, Request) {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut request = None;
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(900., 600.));
        let input = |events| RawInput {
            screen_rect: Some(screen),
            viewport_id: egui::ViewportId::ROOT,
            viewports: std::iter::once((
                egui::ViewportId::ROOT,
                egui::ViewportInfo {
                    native_pixels_per_point: Some(1.),
                    ..Default::default()
                },
            ))
            .collect(),
            events,
            ..Default::default()
        };
        // An Area computes its size on its first visible frame and paints it
        // on the next one; run the modal once so the asserted frame has shapes.
        let _ = ctx.run(input(Vec::new()), |ctx| {
            egui::CentralPanel::default().show(ctx, |_| {});
            relay.show_remember_password_prompt(ctx, english, &mut request);
        });
        let output = ctx.run(input(events), |ctx| {
            egui::CentralPanel::default().show(ctx, |_| {});
            relay.show_remember_password_prompt(ctx, english, &mut request);
        });
        (output, request)
    }

    fn key_event(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn prompt() -> Relay {
        Relay {
            remember_prompt: Some(RememberPrompt {
                account_id: "account-a".into(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn remember_choices_send_the_original_native_host_fields() {
        assert_eq!(
            RememberChoice::SessionOnly.request("account-a"),
            json!({"account_id": "account-a", "remember": false})
        );
        assert_eq!(
            RememberChoice::Remember.request("account-a"),
            json!({"account_id": "account-a", "remember": true})
        );
        assert_eq!(
            RememberChoice::RememberAndAutoGroup.request("account-a"),
            json!({
                "account_id": "account-a",
                "remember": true,
                "auto_grouping": true
            })
        );
    }

    #[test]
    fn remember_prompt_renders_the_macos_copy_and_three_choices() {
        let mut relay = prompt();
        let (output, request) = prompt_frame(&mut relay, true, Vec::new());
        assert!(request.is_none());
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(shape) => Some(shape.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|text| text == "Remember the password?"),
            "{texts:#?}"
        );
        assert!(texts.iter().any(|text| text == "Save the password on this device to enable automatic sign-in next time. “Remember Password and Auto-Group” also arranges this station’s keys one per group; “Session Only” keeps just the current sign-in state."));
        assert!(texts.iter().any(|text| text == "Session Only"));
        assert!(texts.iter().any(|text| text == "Remember Password"));
        assert!(
            texts
                .iter()
                .any(|text| text == "Remember Password and Auto-Group")
        );
    }

    #[test]
    fn remember_prompt_uses_one_equal_width_native_answer_row() {
        let style_ctx = egui::Context::default();
        crate::install_style(&style_ctx);
        let tokens = crate::theme::Tokens::from_context(&style_ctx);
        let mut relay = prompt();
        let (output, _) = prompt_frame(&mut relay, true, Vec::new());
        let mut answers: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(shape)
                    if (shape.rect.height() - 28.).abs() < 0.1 && shape.rect.width() > 100. =>
                {
                    Some((shape.rect, shape.fill))
                }
                _ => None,
            })
            .collect();
        answers.sort_by(|left, right| left.0.left().total_cmp(&right.0.left()));
        assert_eq!(answers.len(), 3, "{answers:#?}");
        let width = answers[0].0.width();
        assert!(
            answers
                .iter()
                .all(|(rect, _)| (rect.width() - width).abs() < 0.1)
        );
        assert!((answers[1].0.left() - answers[0].0.right() - 8.).abs() < 0.1);
        assert!((answers[2].0.left() - answers[1].0.right() - 8.).abs() < 0.1);
        // The shared recipe paints the inset fill and border separately.
        // Sample the fill at each button's center, not the transparent border.
        let fills: Vec<_> = answers
            .iter()
            .map(|(rect, _)| {
                output
                    .shapes
                    .iter()
                    .rev()
                    .find_map(|clipped| match &clipped.shape {
                        egui::Shape::Rect(shape)
                            if shape.fill.a() > 0
                                && shape.rect.height() <= crate::kit::ANSWER_HEIGHT
                                && shape.rect.contains(rect.center()) =>
                        {
                            Some(shape.fill)
                        }
                        _ => None,
                    })
                    .expect("answer surface fill")
            })
            .collect();
        assert_eq!(
            fills,
            vec![tokens.control(), tokens.primary, tokens.control()]
        );
        let modal_surface = output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(shape)
                    if shape.rect.width() > 380.
                        && shape.rect.width() < 800.
                        && shape.rect.height() > 80. =>
                {
                    Some(shape.fill)
                }
                _ => None,
            })
            .expect("modal surface");
        assert_eq!(modal_surface, tokens.background);
    }

    #[test]
    fn remember_prompt_keys_keep_session_only_as_cancel_and_remember_as_default() {
        let mut escape = prompt();
        let (_, escaped) = prompt_frame(&mut escape, true, vec![key_event(Key::Escape)]);
        assert_eq!(
            escaped,
            Some((
                "remember",
                json!({"account_id": "account-a", "remember": false})
            ))
        );
        let mut enter = prompt();
        let (_, entered) = prompt_frame(&mut enter, true, vec![key_event(Key::Enter)]);
        assert_eq!(
            entered,
            Some((
                "remember",
                json!({"account_id": "account-a", "remember": true})
            ))
        );
    }

    #[test]
    fn fallback_login_dialog_remains_open_until_user_closes_it() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        ctx.set_embed_viewports(true);
        let mut api = Api::new(ctx.clone(), "http://ui-fixture.invalid".into(), None, None);
        let mut relay = Relay::default();
        let payload = json!({
            "label":"Fixture station",
            "origin":"https://relay.example",
            "type":"newapi"
        });
        let id = api.host("/host/relay/browser/start", payload.clone());
        relay.pending = Some(Pending {
            id,
            action: "browser_start",
            payload: Some(payload),
            login_id: None,
            next_poll: web_time::Instant::now(),
            started_at: web_time::Instant::now(),
            cancel_requested: false,
            cancel_notice: None,
        });
        api.insert_test_reply(
            id,
            Ok(json!({"status":"unavailable","reason":"no_browser"})),
        );
        relay.poll(&mut api);

        let screen = Rect::from_min_size(Pos2::ZERO, vec2(900., 600.));
        let frame_input = || RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        assert!(relay.dialog.is_some());
        for _ in 0..3 {
            let _ = ctx.run_ui(frame_input(), |ui| {
                relay.show_overlays(ui.ctx(), &mut api);
            });
            assert!(
                relay.dialog.is_some(),
                "an idle frame must not close the fallback dialog"
            );
        }

        api.committing = true;
        let _ = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                events: vec![key_event(Key::Escape)],
                ..Default::default()
            },
            |ui| relay.show_overlays(ui.ctx(), &mut api),
        );
        assert!(
            relay.dialog.is_some(),
            "Escape must not close the dialog while a request is busy"
        );

        api.committing = false;
        let _ = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                events: vec![Event::Key {
                    key: Key::Escape,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| relay.show_overlays(ui.ctx(), &mut api),
        );
        let _ = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                events: vec![key_event(Key::Escape)],
                ..Default::default()
            },
            |ui| relay.show_overlays(ui.ctx(), &mut api),
        );
        assert!(
            relay.dialog.is_none(),
            "Escape must close the idle fallback dialog"
        );
    }

    #[test]
    fn closing_the_wizard_cancels_an_active_browser_login() {
        let ctx = egui::Context::default();
        let mut api = Api::new(ctx, "http://127.0.0.1:9".into(), None, None);
        api.loading = false;
        let mut relay = Relay {
            dialog: Some(Dialog::login_pending(json!({"label": "Fixture"}))),
            pending: Some(Pending {
                id: 0,
                action: "browser_poll",
                payload: Some(json!({"account_id": "account-a"})),
                login_id: Some("login-1".into()),
                next_poll: web_time::Instant::now(),
                started_at: web_time::Instant::now(),
                cancel_requested: false,
                cancel_notice: None,
            }),
            ..Relay::default()
        };

        assert!(relay.sign_in_active());
        relay.cancel_login(&mut api);

        assert!(relay.dialog.is_none());
        assert!(!relay.sign_in_active());
        let task = relay.pending.as_ref().expect("cancel stays tracked");
        assert_eq!(task.action, "browser_cancel");
        assert_eq!(task.login_id.as_deref(), Some("login-1"));
        assert!(task.cancel_requested);
        assert_ne!(task.id, 0);
    }

    #[test]
    fn cancelling_direct_login_ignores_a_late_success() {
        let ctx = egui::Context::default();
        let mut api = Api::new(ctx, "http://127.0.0.1:9".into(), None, None);
        api.loading = false;
        let id = api.host("/host/relay/login", json!({}));
        let mut relay = Relay {
            pending: Some(Pending {
                id,
                action: "login",
                payload: Some(json!({"account_id": "pending-account"})),
                login_id: None,
                next_poll: web_time::Instant::now(),
                started_at: web_time::Instant::now(),
                cancel_requested: false,
                cancel_notice: None,
            }),
            ..Relay::default()
        };

        assert!(relay.sign_in_active());
        relay.cancel_login(&mut api);
        assert!(!relay.sign_in_active());
        let task = relay.pending.as_ref().expect("login remains tracked");
        assert_eq!(task.action, "login");
        assert!(task.cancel_requested);

        api.insert_test_reply(
            id,
            Ok(json!({"account_id":"late-account","username":"late"})),
        );
        relay.poll(&mut api);

        assert!(relay.pending.is_none());
        assert!(relay.completed_login.is_none());
        assert!(relay.error.is_none());
    }

    #[test]
    fn cancelling_before_browser_start_ignores_a_late_failure() {
        let ctx = egui::Context::default();
        let mut api = Api::new(ctx, "http://127.0.0.1:9".into(), None, None);
        api.loading = false;
        let id = api.host("/host/relay/browser/start", json!({}));
        let mut relay = Relay {
            pending: Some(Pending {
                id,
                action: "browser_start",
                payload: Some(json!({"label": "Fixture"})),
                login_id: None,
                next_poll: web_time::Instant::now(),
                started_at: web_time::Instant::now(),
                cancel_requested: false,
                cancel_notice: None,
            }),
            ..Relay::default()
        };

        relay.cancel_login(&mut api);
        assert!(!relay.sign_in_active());
        api.insert_test_reply(
            id,
            Ok(json!({"status":"unavailable","reason":"no_browser"})),
        );
        relay.poll(&mut api);

        assert!(relay.pending.is_none());
        assert!(relay.dialog.is_none());
        assert!(relay.error.is_none());
    }
}
