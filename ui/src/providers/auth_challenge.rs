use std::collections::BTreeMap;
use web_time::{Duration, Instant};

use eframe::egui::{
    self, Align2, CentralPanel, Color32, Context, FontId, Frame, Id, Pos2, Rect, Stroke, Vec2,
    ViewportId,
};
use serde_json::{Value, json};

use super::Api;
use super::viewport::native_child_viewport;
use crate::theme::{ThemeTokens, Tokens};

const WINDOW_SIZE: [f32; 2] = [900., 700.];
const WINDOW_MIN: [f32; 2] = [720., 560.];
const HEADER_HEIGHT: f32 = 76.;
const CODE_ROW_HEIGHT: f32 = 44.;
const INSET: f32 = 16.;
const BUTTON_HEIGHT: f32 = 26.;

/// One official-login device-code challenge as returned by Core.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AuthChallengeRequest {
    pub(super) provider_id: String,
    pub(super) account_ref: String,
    pub(super) kind: String,
    pub(super) label: String,
    pub(super) verification_uri: String,
    pub(super) user_code: String,
    pub(super) fresh: bool,
}

impl AuthChallengeRequest {
    fn account_key(&self) -> String {
        let account = self.account_ref.trim();
        if account.is_empty() {
            self.provider_id.trim().to_owned()
        } else {
            account.to_owned()
        }
    }

    fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.account_key(),
            self.kind,
            self.verification_uri,
            self.user_code
        )
    }
}

/// Build a challenge request from an operation summary.  Both the wizard and
/// the provider account table call this before presenting a challenge, so the
/// same account is deduplicated across surfaces.
pub(super) fn request_from_summary(
    summary: &Value,
    provider_id: &str,
    account_hint: &str,
    kind: &str,
    label: &str,
) -> Option<AuthChallengeRequest> {
    let verification_uri = summary["verification_uri"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let user_code = summary["user_code"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if verification_uri.is_empty() || user_code.is_empty() {
        return None;
    }
    let returned = summary["account_ref"].as_str().unwrap_or_default().trim();
    let account_ref = if !returned.is_empty() {
        returned.to_owned()
    } else {
        let hint = account_hint.trim();
        if hint.is_empty() {
            provider_id.trim().to_owned()
        } else {
            hint.to_owned()
        }
    };
    Some(AuthChallengeRequest {
        provider_id: provider_id.trim().to_owned(),
        account_ref,
        kind: kind.trim().to_owned(),
        label: label.trim().to_owned(),
        verification_uri,
        user_code,
        fresh: false,
    })
}

fn normalized_kind(kind: &str) -> &str {
    match kind.trim() {
        "openai_login" | "openai" => "openai",
        other => other,
    }
}

/// Mirrors `NativeProviderAuthPolicy.validCode`: a non-empty ASCII token the
/// provider may show as a device code.
fn valid_user_code(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if bytes.iter().any(|byte| *byte < 0x20 || *byte == 0x7f) {
        return false;
    }
    let Some(first) = bytes.first() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes.iter().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'_' | b':' | b'/' | b'-')
    })
}

/// Mirrors `NativeProviderAuthPolicy.url`: only OpenAI's own HTTPS auth
/// origins (and the challenge frame) may be presented or opened.
fn valid_verification_url(kind: &str, value: &str) -> bool {
    if value.is_empty()
        || value.len() > 2_048
        || value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        || value.contains('#')
    {
        return false;
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) => {
            (host, Some(port))
        }
        Some(_) => return false,
        None => (authority, None),
    };
    if port.is_some_and(|port| port != "443") {
        return false;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    let path_part = &rest[authority_end..];
    let path = path_part.split('?').next().unwrap_or_default();
    let path = if path.is_empty() { "/" } else { path };
    match normalized_kind(kind) {
        "openai" => match host.as_str() {
            "auth.openai.com" | "login.openai.com" | "sentinel.openai.com" => true,
            "challenges.cloudflare.com" => true,
            "chatgpt.com" => {
                path == "/"
                    || path.starts_with("/auth")
                    || path.starts_with("/login")
                    || path.starts_with("/ces/")
                    || path.starts_with("/backend-api/")
            }
            _ => false,
        },
        _ => false,
    }
}

#[derive(Default)]
pub(super) struct AuthChallenge {
    windows: Vec<ChallengeWindow>,
    shown: BTreeMap<String, String>,
}

struct ChallengeWindow {
    request: AuthChallengeRequest,
    auth_status: String,
    detail: String,
    reload_request: Option<u64>,
    reload_error: Option<String>,
    copied_code_until: Option<Instant>,
    copied_url_until: Option<Instant>,
}

impl ChallengeWindow {
    fn new(request: AuthChallengeRequest) -> Self {
        Self {
            request,
            auth_status: "authorizing".into(),
            detail: String::new(),
            reload_request: None,
            reload_error: None,
            copied_code_until: None,
            copied_url_until: None,
        }
    }

    fn title(&self, english: bool) -> String {
        let label = self.request.label.trim();
        let label = if label.is_empty() {
            if english { "OpenAI" } else { "OpenAI" }
        } else {
            label
        };
        format!("{label} {}", if english { "Sign in" } else { "登录" })
    }
}

impl AuthChallenge {
    pub(super) fn present(&mut self, mut request: AuthChallengeRequest) {
        request.provider_id = request.provider_id.trim().to_owned();
        request.account_ref = request.account_ref.trim().to_owned();
        if request.account_ref.is_empty() {
            request.account_ref.clone_from(&request.provider_id);
        }
        request.verification_uri = request.verification_uri.trim().to_owned();
        request.user_code = request.user_code.trim().to_owned();
        if request.provider_id.is_empty()
            || request.account_ref.is_empty()
            || !valid_user_code(&request.user_code)
            || !valid_verification_url(&request.kind, &request.verification_uri)
        {
            return;
        }
        let account = request.account_ref.clone();
        let fingerprint = request.fingerprint();
        if request.fresh {
            self.shown.remove(&account);
        }
        if self.shown.get(&account) == Some(&fingerprint) {
            return;
        }
        self.shown.insert(account.clone(), fingerprint);
        if let Some(existing) = self
            .windows
            .iter_mut()
            .find(|window| window.request.account_ref == account)
        {
            *existing = ChallengeWindow::new(request);
        } else {
            self.windows.push(ChallengeWindow::new(request));
        }
    }

    pub(super) fn poll(&mut self, api: &mut Api) {
        let mut refreshed = Vec::new();
        for window in &mut self.windows {
            let Some(id) = window.reload_request else {
                continue;
            };
            let Some(reply) = api.take(id) else {
                continue;
            };
            window.reload_request = None;
            match reply {
                Ok(value) => {
                    let summary = value
                        .get("action_summary")
                        .filter(|summary| summary.is_object())
                        .cloned()
                        .unwrap_or(value);
                    window.reload_error = None;
                    let status = summary["auth_status"]
                        .as_str()
                        .or_else(|| summary["status"].as_str())
                        .unwrap_or_default()
                        .trim()
                        .to_owned();
                    if !status.is_empty() {
                        window.auth_status = status;
                    }
                    window.detail = summary["detail"].as_str().unwrap_or_default().to_owned();
                    let uri = summary["verification_uri"]
                        .as_str()
                        .unwrap_or_default()
                        .trim();
                    let code = summary["user_code"].as_str().unwrap_or_default().trim();
                    if !uri.is_empty()
                        && !code.is_empty()
                        && (uri != window.request.verification_uri
                            || code != window.request.user_code)
                        && valid_user_code(code)
                        && valid_verification_url(&window.request.kind, uri)
                    {
                        window.request.verification_uri = uri.to_owned();
                        window.request.user_code = code.to_owned();
                        refreshed.push((
                            window.request.account_ref.clone(),
                            window.request.fingerprint(),
                        ));
                    }
                }
                Err(error) => {
                    window.reload_error = Some(error);
                }
            }
        }
        for (account, fingerprint) in refreshed {
            self.shown.insert(account, fingerprint);
        }
    }

    pub(super) fn show(&mut self, ctx: &Context, api: &mut Api) {
        self.poll(api);
        if self.windows.is_empty() {
            return;
        }
        let english = api.english();
        let windows = std::mem::take(&mut self.windows);
        let mut kept = Vec::with_capacity(windows.len());
        for mut window in windows {
            let title = window.title(english);
            let account = window.request.account_ref.clone();
            let viewport_id =
                ViewportId::from_hash_of(("provider-auth-challenge", account.as_str()));
            let (action, closed) = if ctx.embed_viewports() {
                super::viewport::web_dialog(
                    ctx,
                    Id::new(("provider-auth-challenge", account.as_str())),
                    &title,
                    Vec2::new(420., 320.),
                    |ui| draw_challenge(ui, &window, english, &account, false),
                )
            } else {
                ctx.show_viewport_immediate(
                    viewport_id,
                    native_child_viewport(
                        &title,
                        Vec2::from(WINDOW_SIZE),
                        Vec2::from(WINDOW_MIN),
                        true,
                    ),
                    |ctx, _| {
                        crate::record_child_viewport(ctx, viewport_id);
                        let closed = ctx.input(|input| input.viewport().close_requested());
                        let action = CentralPanel::default()
                            .frame(Frame::NONE.fill(ctx.tokens().background))
                            .show_inside(ctx, |ui| {
                                draw_challenge(ui, &window, english, &account, true)
                            })
                            .inner;
                        (action, closed)
                    },
                )
            };
            if closed || matches!(action, ChallengeAction::Close) {
                continue;
            }
            match action {
                ChallengeAction::Reload => {
                    if window.reload_request.is_none() {
                        let payload = if window.request.account_ref == window.request.provider_id {
                            json!({"provider_id": window.request.provider_id})
                        } else {
                            json!({
                                "provider_id": window.request.provider_id,
                                "account_ref": window.request.account_ref,
                            })
                        };
                        window.reload_request = Some(api.operation(
                            "providers_models",
                            "service_provider.auth_status",
                            payload,
                        ));
                    }
                }
                ChallengeAction::OpenBrowser => {
                    open_verification_url(ctx, &window.request.verification_uri);
                }
                ChallengeAction::CopyCode => {
                    ctx.copy_text(window.request.user_code.clone());
                    window.copied_code_until = Some(Instant::now() + Duration::from_secs(2));
                }
                ChallengeAction::CopyUrl => {
                    ctx.copy_text(window.request.verification_uri.clone());
                    window.copied_url_until = Some(Instant::now() + Duration::from_secs(2));
                }
                ChallengeAction::None | ChallengeAction::Close => {}
            }
            kept.push(window);
        }
        self.windows = kept;
        if self
            .windows
            .iter()
            .any(|window| window.reload_request.is_some())
        {
            ctx.request_repaint_after(Duration::from_millis(180));
        }
        if self.windows.iter().any(|window| {
            window
                .copied_code_until
                .is_some_and(|until| Instant::now() < until)
                || window
                    .copied_url_until
                    .is_some_and(|until| Instant::now() < until)
        }) {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChallengeAction {
    None,
    Close,
    Reload,
    OpenBrowser,
    CopyCode,
    CopyUrl,
}

fn window_button_width(ui: &egui::Ui, label: &str, minimum: f32) -> f32 {
    let ink = ui.tokens().foreground;
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(13.), ink);
    (galley.size().x + 32.).ceil().max(minimum)
}

fn challenge_button(
    ui: &mut egui::Ui,
    rect: Rect,
    label: &str,
    enabled: bool,
    id_salt: &str,
    role: &str,
) -> egui::Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let response = ui.interact(
        rect,
        Id::new(("provider-auth-button", id_salt, role)),
        sense,
    );
    let tokens = ui.tokens();
    let fill = if !enabled {
        tokens.muted
    } else if response.is_pointer_button_down_on() {
        tokens.control_pressed()
    } else if response.hovered() {
        tokens.control_hover()
    } else {
        tokens.control()
    };
    ui.painter().rect_filled(rect, 6., fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(13.),
        if enabled {
            tokens.foreground
        } else {
            tokens.muted_foreground
        },
    );
    let response = if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    response
}

fn paint_truncated_line(ui: &egui::Ui, rect: Rect, text: &str, font: FontId, color: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(0.));
    let galley = ui.painter().layout_job(job);
    ui.painter().with_clip_rect(rect).galley(
        Pos2::new(rect.left(), rect.center().y - galley.size().y / 2.),
        galley,
        color,
    );
}

fn link_button(ui: &mut egui::Ui, rect: Rect, label: &str, id_salt: &str, role: &str) -> bool {
    let response = ui.interact(
        rect,
        Id::new(("provider-auth-link", id_salt, role)),
        egui::Sense::click(),
    );
    let tokens = ui.tokens();
    let color = if response.hovered() {
        tokens.primary_hover()
    } else {
        tokens.primary
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(12.), color);
    let pos = Pos2::new(rect.left(), rect.center().y - galley.size().y / 2.);
    let width = galley.size().x;
    ui.painter().galley(pos, galley, color);
    ui.painter().line_segment(
        [
            Pos2::new(pos.x, pos.y + 15.),
            Pos2::new(pos.x + width, pos.y + 15.),
        ],
        Stroke::new(1_f32, color),
    );
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Link, true, label));
    response.clicked()
}

fn status_copy(window: &ChallengeWindow, english: bool, tokens: Tokens) -> (String, Color32, bool) {
    if let Some(error) = window.reload_error.as_deref() {
        return (
            if english {
                format!("Could not refresh sign-in status: {error}")
            } else {
                format!("刷新登录状态失败：{error}")
            },
            tokens.destructive,
            false,
        );
    }
    match window.auth_status.as_str() {
        "signed_in" => (
            if english {
                "Signed in. You can close this window.".to_owned()
            } else {
                "已登录，可以关闭此窗口。".to_owned()
            },
            tokens.success(),
            false,
        ),
        "expired" => (
            if english {
                "This sign-in expired. Start the sign-in again.".to_owned()
            } else {
                "登录已过期，请重新登录。".to_owned()
            },
            tokens.destructive,
            false,
        ),
        "error" => {
            let detail = if window.detail.trim().is_empty() {
                if english {
                    "Sign-in failed."
                } else {
                    "登录失败。"
                }
                .to_owned()
            } else if english {
                format!("Sign-in failed: {}", window.detail.trim())
            } else {
                format!("登录失败：{}", window.detail.trim())
            };
            (detail, tokens.destructive, false)
        }
        "unsupported" => (
            if english {
                "Sign-in is unavailable for this provider."
            } else {
                "暂不支持登录此服务商。"
            }
            .to_owned(),
            tokens.destructive,
            false,
        ),
        "signed_out" => (
            if english {
                "The sign-in was not completed."
            } else {
                "尚未完成登录。"
            }
            .to_owned(),
            tokens.muted_foreground,
            false,
        ),
        _ => {
            if window.reload_request.is_some() {
                (
                    if english {
                        "Refreshing sign-in status…"
                    } else {
                        "正在刷新登录状态…"
                    }
                    .to_owned(),
                    tokens.muted_foreground,
                    true,
                )
            } else {
                (
                    if english {
                        "Waiting for sign-in…"
                    } else {
                        "正在等待登录…"
                    }
                    .to_owned(),
                    tokens.muted_foreground,
                    false,
                )
            }
        }
    }
}

fn web_challenge(ui: &mut egui::Ui, window: &ChallengeWindow, english: bool) -> ChallengeAction {
    let tokens = ui.tokens();
    ui.spacing_mut().item_spacing.y = 10.;
    let mut action = ChallengeAction::None;
    if !window.request.user_code.is_empty() {
        ui.label(if english { "Device code" } else { "设备码" });
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(&window.request.user_code)
                    .monospace()
                    .size(17.),
            );
            let copied = window
                .copied_code_until
                .is_some_and(|until| Instant::now() < until);
            if crate::kit::tool_button(
                ui,
                &shadcn_egui::icons::lucide::COPY,
                if english {
                    "Copy code"
                } else {
                    "复制设备码"
                },
                true,
            )
            .clicked()
            {
                action = ChallengeAction::CopyCode;
            }
            if copied {
                ui.weak(if english { "Copied" } else { "已复制" });
            }
        });
    }
    ui.horizontal(|ui| {
        let width = (ui.available_width() - ui.spacing().item_spacing.x - 28.).max(1.);
        let url = window.request.verification_uri.as_str();
        if ui
            .add_sized(
                [width, 28.],
                egui::Label::new(egui::RichText::new(url).underline())
                    .truncate()
                    .sense(egui::Sense::click()),
            )
            .on_hover_text(url)
            .clicked()
        {
            action = ChallengeAction::OpenBrowser;
        }
        if crate::kit::tool_button(
            ui,
            &shadcn_egui::icons::lucide::COPY,
            if english { "Copy link" } else { "复制链接" },
            true,
        )
        .clicked()
        {
            action = ChallengeAction::CopyUrl;
        }
    });
    if window
        .copied_url_until
        .is_some_and(|until| Instant::now() < until)
    {
        ui.weak(if english {
            "Link copied"
        } else {
            "已复制链接"
        });
    }
    let (status, color, busy) = status_copy(window, english, tokens);
    ui.horizontal(|ui| {
        if busy {
            crate::spinner::show(ui);
        }
        ui.add(egui::Label::new(egui::RichText::new(status).color(color)).wrap());
    });
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let label = if english {
            "Open in Browser"
        } else {
            "在浏览器中打开"
        };
        if super::native_action_button(
            ui,
            label,
            Vec2::new(super::native_tight_button_width(ui, label), 30.),
            true,
            false,
            super::NativeButtonKind::Primary,
        )
        .clicked()
        {
            action = ChallengeAction::OpenBrowser;
        }
        let loading = window.reload_request.is_some();
        if crate::kit::busy_tool_button(
            ui,
            &shadcn_egui::icons::lucide::REFRESH_CW,
            if english { "Reload" } else { "重新加载" },
            !loading,
            loading,
        )
        .clicked()
            || (!loading && ui.input(|i| i.key_pressed(egui::Key::Enter)))
        {
            action = ChallengeAction::Reload;
        }
    });
    action
}

fn draw_challenge(
    ui: &mut egui::Ui,
    window: &ChallengeWindow,
    english: bool,
    id_salt: &str,
    native: bool,
) -> ChallengeAction {
    let tokens = ui.tokens();
    if !native {
        return web_challenge(ui, window, english);
    }
    let (full, _) = ui.allocate_exact_size(ui.available_size(), egui::Sense::hover());
    ui.painter().rect_filled(full, 0., tokens.background);

    let mut action = ChallengeAction::None;
    if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
        action = ChallengeAction::Close;
    } else if ui.input(|input| input.key_pressed(egui::Key::Enter)) {
        action = ChallengeAction::Reload;
    }

    let left = full.left() + INSET;
    let right = full.right() - INSET;
    let header_bottom = full.top() + HEADER_HEIGHT;

    let close_label = if english { "Close" } else { "关闭" };
    let reload_label = if english { "Reload" } else { "重新加载" };
    let browser_label = if english {
        "Open in Browser"
    } else {
        "在浏览器中打开"
    };
    let close_width = window_button_width(ui, close_label, 76.);
    let reload_width = window_button_width(ui, reload_label, 104.);
    let browser_width = window_button_width(ui, browser_label, 76.);
    let button_y = full.top() + (HEADER_HEIGHT - BUTTON_HEIGHT) / 2.;
    let close_rect = Rect::from_min_size(
        Pos2::new(right - close_width, button_y),
        Vec2::new(close_width, BUTTON_HEIGHT),
    );
    let reload_rect = Rect::from_min_size(
        Pos2::new(close_rect.left() - 8. - reload_width, button_y),
        Vec2::new(reload_width, BUTTON_HEIGHT),
    );
    let browser_rect = Rect::from_min_size(
        Pos2::new(reload_rect.left() - 8. - browser_width, button_y),
        Vec2::new(browser_width, BUTTON_HEIGHT),
    );

    let title = window.title(english);
    paint_truncated_line(
        ui,
        Rect::from_min_size(
            Pos2::new(left, full.top() + 12.),
            Vec2::new((browser_rect.left() - 16. - left).max(120.), 22.),
        ),
        &title,
        crate::semibold_font(15.),
        tokens.foreground,
    );
    let instruction = if english {
        "Complete sign-in on the official provider page. The code below is shown only for this device-code flow."
    } else {
        "请在官方服务商页面完成登录。下方设备码仅用于本次设备码登录流程。"
    };
    paint_truncated_line(
        ui,
        Rect::from_min_size(
            Pos2::new(left, header_bottom - 32.),
            Vec2::new((browser_rect.left() - 16. - left).max(120.), 20.),
        ),
        instruction,
        FontId::proportional(12.),
        tokens.muted_foreground,
    );
    ui.painter().hline(
        full.x_range(),
        header_bottom,
        Stroke::new(1_f32, tokens.border),
    );

    if challenge_button(ui, close_rect, close_label, true, id_salt, "close").clicked() {
        action = ChallengeAction::Close;
    }
    if challenge_button(
        ui,
        reload_rect,
        reload_label,
        window.reload_request.is_none(),
        id_salt,
        "reload",
    )
    .clicked()
    {
        action = ChallengeAction::Reload;
    }
    if challenge_button(ui, browser_rect, browser_label, true, id_salt, "browser").clicked() {
        action = ChallengeAction::OpenBrowser;
    }

    let mut body_top = header_bottom;
    if !window.request.user_code.is_empty() {
        let row_top = body_top;
        let label = if english { "Device code" } else { "设备码" };
        let label_galley = ui.painter().layout_no_wrap(
            label.to_owned(),
            FontId::proportional(13.),
            tokens.foreground,
        );
        let label_pos = Pos2::new(
            left,
            row_top + (CODE_ROW_HEIGHT - label_galley.size().y) / 2.,
        );
        ui.painter()
            .galley(label_pos, label_galley.clone(), tokens.foreground);

        let field_width = 260.;
        let field_rect = Rect::from_min_size(
            Pos2::new(
                label_pos.x + label_galley.size().x + 10.,
                row_top + (CODE_ROW_HEIGHT - 30.) / 2.,
            ),
            Vec2::new(field_width, 30.),
        );
        ui.painter().rect(
            field_rect,
            6.,
            tokens.background,
            Stroke::new(1_f32, tokens.border),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            field_rect.center(),
            Align2::CENTER_CENTER,
            &window.request.user_code,
            FontId::monospace(17.),
            tokens.foreground,
        );
        let copied = window
            .copied_code_until
            .is_some_and(|until| Instant::now() < until);
        let copy_label = if copied {
            if english { "Copied" } else { "已复制" }
        } else if english {
            "Copy"
        } else {
            "复制"
        };
        let copy_width = window_button_width(ui, copy_label, 76.);
        let copy_rect = Rect::from_min_size(
            Pos2::new(
                field_rect.right() + 8.,
                row_top + (CODE_ROW_HEIGHT - BUTTON_HEIGHT) / 2.,
            ),
            Vec2::new(copy_width, BUTTON_HEIGHT),
        );
        if challenge_button(ui, copy_rect, copy_label, true, id_salt, "copy-code").clicked() {
            action = ChallengeAction::CopyCode;
        }
        ui.painter().hline(
            full.x_range(),
            row_top + CODE_ROW_HEIGHT,
            Stroke::new(1_f32, tokens.border),
        );
        body_top = row_top + CODE_ROW_HEIGHT;
    }

    let body = Rect::from_min_max(
        Pos2::new(left, body_top + 16.),
        Pos2::new(right, full.bottom() - INSET),
    );
    if body.width() > 240. && body.height() > 140. {
        let card_width = (body.width() - 24.).clamp(320., 620.);
        let card_height = 248_f32.min(body.height() - 12.);
        let card = Rect::from_center_size(body.center(), Vec2::new(card_width, card_height));
        ui.painter().rect(
            card,
            8.,
            tokens.background,
            Stroke::new(1_f32, tokens.border),
            egui::StrokeKind::Inside,
        );
        let inner_left = card.left() + 24.;
        let inner_right = card.right() - 24.;
        let inner_width = (inner_right - inner_left).max(120.);
        let mut y = card.top() + 22.;

        let heading = if english {
            "Continue sign-in in your browser"
        } else {
            "在浏览器中继续登录"
        };
        let heading_galley = ui.painter().layout_no_wrap(
            heading.to_owned(),
            crate::semibold_font(14.),
            tokens.foreground,
        );
        ui.painter().galley(
            Pos2::new(inner_left, y),
            heading_galley.clone(),
            tokens.foreground,
        );
        y += heading_galley.size().y + 8.;

        let paragraph = if english {
            "Open the official sign-in page from the link below and enter the device code above. The sign-in status here updates automatically after you finish."
        } else {
            "点击下方链接打开官方登录页面，输入上方的设备码。完成登录后，本窗口的登录状态会自动更新。"
        };
        let paragraph_galley = ui.painter().layout(
            paragraph.to_owned(),
            FontId::proportional(12.),
            tokens.muted_foreground,
            inner_width,
        );
        let paragraph_height = paragraph_galley.size().y;
        ui.painter().galley(
            Pos2::new(inner_left, y),
            paragraph_galley,
            tokens.muted_foreground,
        );
        y += paragraph_height + 14.;

        let url_rect = Rect::from_min_size(Pos2::new(inner_left, y), Vec2::new(inner_width, 34.));
        ui.painter().rect(
            url_rect,
            6.,
            tokens.background,
            Stroke::new(1_f32, tokens.border),
            egui::StrokeKind::Inside,
        );
        let url_inner = url_rect.shrink2(Vec2::new(12., 6.));
        let mut url_job = egui::text::LayoutJob::simple_singleline(
            window.request.verification_uri.clone(),
            FontId::proportional(13.),
            tokens.primary,
        );
        url_job.wrap = egui::text::TextWrapping::truncate_at_width(url_inner.width());
        let url_galley = ui.painter().layout_job(url_job);
        let url_pos = Pos2::new(
            url_inner.left(),
            url_inner.center().y - url_galley.size().y / 2.,
        );
        let url_width = url_galley.size().x;
        ui.painter().galley(url_pos, url_galley, tokens.primary);
        ui.painter().line_segment(
            [
                Pos2::new(url_pos.x, url_pos.y + url_inner.height() - 1.),
                Pos2::new(url_pos.x + url_width, url_pos.y + url_inner.height() - 1.),
            ],
            Stroke::new(1_f32, tokens.primary),
        );
        let url_response = ui.interact(
            url_rect,
            Id::new(("provider-auth-url", id_salt)),
            egui::Sense::click(),
        );
        if url_response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if url_response.clicked() {
            action = ChallengeAction::OpenBrowser;
        }
        url_response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Link,
                true,
                window.request.verification_uri.as_str(),
            )
        });
        y = url_rect.bottom() + 8.;

        let copied_url = window
            .copied_url_until
            .is_some_and(|until| Instant::now() < until);
        let copy_url_label = if copied_url {
            if english {
                "Link copied"
            } else {
                "已复制链接"
            }
        } else if english {
            "Copy link"
        } else {
            "复制链接"
        };
        let copy_url_width = if english { 74. } else { 58. };
        let copy_url_rect = Rect::from_min_size(
            Pos2::new(inner_right - copy_url_width, y),
            Vec2::new(copy_url_width, 20.),
        );
        if link_button(ui, copy_url_rect, copy_url_label, id_salt, "copy-url") {
            action = ChallengeAction::CopyUrl;
        }
        y += 26.;

        let (status, color, busy) = status_copy(window, english, tokens);
        let mut status_left = inner_left;
        if busy {
            let spinner_rect = Rect::from_min_size(Pos2::new(inner_left, y), Vec2::splat(14.));
            ui.put(spinner_rect, crate::spinner::Spinner(14.));
            status_left += 22.;
        }
        let status_galley = ui.painter().layout(
            status,
            FontId::proportional(13.),
            color,
            (inner_right - status_left).max(80.),
        );
        ui.painter()
            .galley(Pos2::new(status_left, y - 1.), status_galley, color);
    }

    action
}

fn open_verification_url(ctx: &Context, url: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        ctx.open_url(egui::OpenUrl::new_tab(url));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = ctx;
        let _ = open_in_browser(url);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn open_in_browser(url: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Pos2, RawInput, Rect, vec2};

    fn request(account: &str, code: &str) -> AuthChallengeRequest {
        AuthChallengeRequest {
            provider_id: "openai-provider".into(),
            account_ref: account.into(),
            kind: "openai_login".into(),
            label: "OpenAI".into(),
            verification_uri: "https://auth.openai.com/codex/device".into(),
            user_code: code.into(),
            fresh: false,
        }
    }

    #[test]
    fn device_code_validation_matches_the_native_policy() {
        assert!(valid_user_code("ABCD-1234"));
        assert!(valid_user_code("abc.123_:-/"));
        assert!(!valid_user_code(""));
        assert!(!valid_user_code("-ABCD"));
        assert!(!valid_user_code("ABCD 1234"));
        assert!(!valid_user_code("ABCD\n1234"));
        assert!(!valid_user_code(&"A".repeat(129)));
    }

    #[test]
    fn verification_url_validation_only_allows_openai_origins() {
        assert!(valid_verification_url(
            "openai_login",
            "https://auth.openai.com/codex/device"
        ));
        assert!(valid_verification_url(
            "openai",
            "https://chatgpt.com/auth/login"
        ));
        assert!(valid_verification_url(
            "openai_login",
            "https://challenges.cloudflare.com/turnstile"
        ));
        assert!(!valid_verification_url(
            "openai_login",
            "http://auth.openai.com/codex/device"
        ));
        assert!(!valid_verification_url(
            "openai_login",
            "https://auth.openai.com:8443/codex/device"
        ));
        assert!(!valid_verification_url(
            "openai_login",
            "https://auth.openai.com@evil.test/"
        ));
        assert!(!valid_verification_url(
            "openai_login",
            "https://chatgpt.com/other"
        ));
        assert!(!valid_verification_url(
            "openai_login",
            "https://evil.test/codex/device"
        ));
        assert!(!valid_verification_url(
            "workbuddy_login",
            "https://auth.openai.com/codex/device"
        ));
    }

    #[test]
    fn presenting_the_same_challenge_twice_keeps_one_window() {
        let mut challenge = AuthChallenge::default();
        challenge.present(request("account-1", "ABCD-1234"));
        challenge.present(request("account-1", "ABCD-1234"));
        assert_eq!(challenge.windows.len(), 1);
        assert_eq!(challenge.windows[0].request.user_code, "ABCD-1234");
    }

    #[test]
    fn a_restarted_login_reopens_a_closed_challenge_with_the_same_fingerprint() {
        let mut challenge = AuthChallenge::default();
        challenge.present(request("account-1", "ABCD-1234"));
        challenge.windows.clear();
        challenge.present(request("account-1", "ABCD-1234"));
        assert!(challenge.windows.is_empty());

        let mut restarted = request("account-1", "ABCD-1234");
        restarted.fresh = true;
        challenge.present(restarted);
        assert_eq!(challenge.windows.len(), 1);
    }

    #[test]
    fn a_new_code_for_the_same_account_replaces_the_stale_window() {
        let mut challenge = AuthChallenge::default();
        challenge.present(request("account-1", "ABCD-1234"));
        challenge.present(request("account-1", "WXYZ-5678"));
        assert_eq!(challenge.windows.len(), 1);
        assert_eq!(challenge.windows[0].request.user_code, "WXYZ-5678");
        challenge.present(request("account-2", "ABCD-1234"));
        assert_eq!(challenge.windows.len(), 2);
    }

    #[test]
    fn invalid_or_foreign_challenges_never_open_a_window() {
        let mut challenge = AuthChallenge::default();
        let mut bad_code = request("account-1", "ABCD 1234");
        challenge.present(bad_code.clone());
        bad_code.user_code = "ABCD-1234".into();
        bad_code.verification_uri = "https://evil.test/device".into();
        challenge.present(bad_code);
        assert!(challenge.windows.is_empty());
    }

    #[test]
    fn request_from_summary_prefers_the_returned_account_ref() {
        let summary = json!({
            "verification_uri":"https://auth.openai.com/codex/device",
            "user_code":"ABCD-1234",
            "account_ref":"provider-auth-1"
        });
        let request = request_from_summary(
            &summary,
            "openai-provider",
            "fallback-ref",
            "openai_login",
            "ChatGPT",
        )
        .unwrap();
        assert_eq!(request.account_ref, "provider-auth-1");
        assert_eq!(request.label, "ChatGPT");
        let fallback = request_from_summary(
            &summary,
            "openai-provider",
            "fallback-ref",
            "openai_login",
            "OpenAI",
        )
        .unwrap();
        assert_eq!(
            fallback.fingerprint(),
            "provider-auth-1|openai_login|https://auth.openai.com/codex/device|ABCD-1234"
        );
        let plain = json!({
            "verification_uri":"https://auth.openai.com/codex/device",
            "user_code":"ABCD-1234"
        });
        let request = request_from_summary(
            &plain,
            "openai-provider",
            "fallback-ref",
            "openai_login",
            "OpenAI",
        )
        .unwrap();
        assert_eq!(request.account_ref, "fallback-ref");
        assert!(
            request_from_summary(
                &json!({"auth_status":"signed_in"}),
                "p",
                "a",
                "openai_login",
                "OpenAI"
            )
            .is_none()
        );
    }

    #[test]
    fn embedded_challenge_actions_fit_a_narrow_phone() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let window = ChallengeWindow::new(request("account-1", "ABCD-1234"));
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(320., 568.));
        let frame = || {
            ctx.run_ui(
                RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    super::super::viewport::web_dialog(
                        ui.ctx(),
                        Id::new("auth"),
                        "Sign in",
                        vec2(420., 320.),
                        |ui| web_challenge(ui, &window, true),
                    );
                },
            )
        };
        frame();
        frame();
        let output = frame();
        for label in ["ABCD-1234", "Open in Browser"] {
            let text = output
                .shapes
                .iter()
                .find_map(|item| match &item.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => Some(text),
                    _ => None,
                })
                .expect("missing challenge action");
            assert!(screen.contains_rect(Rect::from_min_size(text.pos, text.galley.size())));
        }
    }

    #[test]
    fn challenge_window_renders_the_original_labels_code_and_actions() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let window = ChallengeWindow::new(request("account-1", "ABCD-1234"));
        let mut texts = Vec::new();
        for _ in 0..2 {
            let output = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900., 700.))),
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        let _ = draw_challenge(ui, &window, true, "account-1", true);
                    });
                },
            );
            texts = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(shape) => Some(shape.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
        }
        for expected in [
            "OpenAI Sign in",
            "Close",
            "Reload",
            "Open in Browser",
            "Device code",
            "ABCD-1234",
            "https://auth.openai.com/codex/device",
            "Copy",
            "Copy link",
            "Continue sign-in in your browser",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:#?}"
            );
        }
    }

    #[test]
    fn challenge_window_renders_localized_copy_and_updated_status() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut window = ChallengeWindow::new(request("account-1", "ABCD-1234"));
        window.auth_status = "signed_in".into();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let output = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900., 700.))),
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        let _ = draw_challenge(ui, &window, false, "account-1", true);
                    });
                },
            );
            texts = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(shape) => Some(shape.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
        }
        for expected in [
            "OpenAI 登录",
            "关闭",
            "重新加载",
            "在浏览器中打开",
            "设备码",
            "复制",
            "复制链接",
            "在浏览器中继续登录",
            "已登录，可以关闭此窗口。",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:#?}"
            );
        }
    }
}
