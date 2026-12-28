mod api;
mod assistant;
#[cfg(target_os = "macos")]
mod deep_link;
mod editor;
mod language;
mod providers;
mod relay;
mod scroll;
mod settings;
mod spinner;
mod theme;
#[cfg(all(
    not(target_arch = "wasm32"),
    any(target_os = "macos", target_os = "windows")
))]
mod tray;
use api::Api;
use assistant::Assistant;
use editor::Editor;
use eframe::egui::{self, RichText, Vec2};
use language::Language;
use providers::Providers;
use settings::Settings;
use theme::{SUCCESS, ThemeTokens, WARNING};

const SEMIBOLD_FAMILY: &str = "semibold";
const MEDIUM_FAMILY: &str = "medium";
const BOLD_FAMILY: &str = "bold";
pub(crate) const UI_FONT_SIZE: f32 = 13.;
pub(crate) const UI_TIP_FONT_SIZE: f32 = 12.;
pub(crate) const SOURCE_LIST_FONT_SIZE: f32 = 13.5;
pub(crate) const PAGE_TITLE_FONT_SIZE: f32 = 15.;

pub(crate) trait SemiboldText {
    fn semibold(self) -> Self;
}

pub(crate) trait BoldText {
    fn bold_weight(self) -> Self;
}

impl SemiboldText for RichText {
    fn semibold(self) -> Self {
        self.family(egui::FontFamily::Name(SEMIBOLD_FAMILY.into()))
    }
}

impl BoldText for RichText {
    fn bold_weight(self) -> Self {
        self.family(egui::FontFamily::Name(BOLD_FAMILY.into()))
    }
}

#[derive(Clone, Default)]
struct ChildViewportRegistry {
    current: Vec<egui::ViewportId>,
}

fn child_viewport_registry_id() -> egui::Id {
    egui::Id::new("child-viewport-registry")
}

pub(crate) fn record_child_viewport(ctx: &egui::Context, viewport: egui::ViewportId) {
    ctx.data_mut(|data| {
        let registry =
            data.get_temp_mut_or_default::<ChildViewportRegistry>(child_viewport_registry_id());
        registry.current.retain(|existing| *existing != viewport);
        registry.current.push(viewport);
    });
}

pub(crate) fn semibold_font(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name(SEMIBOLD_FAMILY.into()))
}

pub(crate) fn medium_font(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name(MEDIUM_FAMILY.into()))
}

pub(crate) fn table_header_font() -> egui::FontId {
    #[cfg(target_os = "macos")]
    {
        medium_font(UI_FONT_SIZE)
    }
    #[cfg(not(target_os = "macos"))]
    {
        semibold_font(UI_TIP_FONT_SIZE)
    }
}

fn begin_child_viewport_frame(ctx: &egui::Context) -> Vec<egui::ViewportId> {
    ctx.data_mut(|data| {
        let registry =
            data.get_temp_mut_or_default::<ChildViewportRegistry>(child_viewport_registry_id());
        std::mem::take(&mut registry.current)
    })
}

fn child_viewports_this_frame(ctx: &egui::Context) -> Vec<egui::ViewportId> {
    ctx.data(|data| {
        data.get_temp::<ChildViewportRegistry>(child_viewport_registry_id())
            .map(|registry| registry.current)
            .unwrap_or_default()
    })
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Routes,
    General,
    Providers,
    Webdav,
    Runtime,
    Codex,
    Claude,
    Antigravity,
    Pi,
    Dsh,
    OpenCode,
    Data,
    Export,
    Logs,
}
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Nav {
    General,
    #[default]
    Providers,
    Runtime,
    External,
    Sync,
    Activity,
}
impl Nav {
    fn title(self, en: bool) -> &'static str {
        match (self, en) {
            (Self::General, true) => "General",
            (Self::General, false) => "常规",
            (Self::Providers, true) => "Providers and models",
            (Self::Providers, false) => "供应商与模型",
            (Self::Runtime, true) => "Runtime",
            (Self::Runtime, false) => "运行时",
            (Self::External, true) => "External",
            (Self::External, false) => "外部",
            (Self::Sync, true) => "Backup and sync",
            (Self::Sync, false) => "备份与同步",
            (Self::Activity, true) => "Tasks and logs",
            (Self::Activity, false) => "任务与日志",
        }
    }
    fn initial_page(self) -> Page {
        match self {
            Self::General => Page::General,
            Self::Providers => Page::Providers,
            Self::Runtime => Page::Runtime,
            Self::External => Page::Codex,
            Self::Sync => Page::Webdav,
            Self::Activity => Page::Logs,
        }
    }
}
impl Page {
    fn title(self, english: bool) -> &'static str {
        if english {
            return match self {
                Self::Routes => "Routes",
                Self::General => "General",
                Self::Providers => "Providers",
                Self::Webdav => "WebDAV sync",
                Self::Runtime => "Runtime settings",
                Self::Codex => "Codex settings",
                Self::Claude => "Claude settings",
                Self::Data => "Import",
                Self::Export => "Export",
                Self::Antigravity => "Antigravity settings",
                Self::Pi => "Pi settings",
                Self::Dsh => "DSH settings",
                Self::OpenCode => "OpenCode settings",
                Self::Logs => "Logs",
            };
        }
        match self {
            Self::Routes => "路由",
            Self::General => "常规",
            Self::Providers => "供应商",
            Self::Webdav => "WebDAV 同步",
            Self::Runtime => "运行设置",
            Self::Codex => "Codex 设置",
            Self::Claude => "Claude 设置",
            Self::Data => "导入",
            Self::Export => "导出",
            Self::Antigravity => "Antigravity 设置",
            Self::Pi => "Pi 设置",
            Self::Dsh => "DSH 设置",
            Self::OpenCode => "OpenCode 设置",
            Self::Logs => "运行日志",
        }
    }
    fn domain(self, assistant: &Assistant) -> Option<&str> {
        match self {
            Self::Routes | Self::Providers => Some("providers_models"),
            Self::Webdav => Some("webdav"),
            Self::Runtime => Some("runtime"),
            Self::General => Some("language"),
            Self::Codex
            | Self::Claude
            | Self::Antigravity
            | Self::Pi
            | Self::Dsh
            | Self::OpenCode => assistant.domain(),
            Self::Data | Self::Export => None,
            Self::Logs => None,
        }
    }
}
fn page_rail<T: Clone + PartialEq>(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    rows: &[(T, String)],
    selected: &mut T,
) {
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        egui::Layout::top_down(egui::Align::LEFT),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.;
            ui.add(shadcn_egui::components::separator::Separator::new());
            ui.add_space(15.);
            for (page, label) in rows {
                let active = page == selected;
                let (rect, response) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 32.),
                    egui::Sense::click(),
                );
                if active {
                    ui.painter().rect_filled(
                        rect.shrink2(Vec2::new(10., 0.)),
                        8.,
                        ui.tokens().menu_active(),
                    );
                } else if response.hovered() {
                    ui.painter().rect_filled(
                        rect.shrink2(Vec2::new(10., 0.)),
                        8.,
                        ui.tokens().menu_hover(),
                    );
                }
                ui.painter().text(
                    rect.left_center() + Vec2::new(24., 0.),
                    egui::Align2::LEFT_CENTER,
                    label,
                    medium_font(SOURCE_LIST_FONT_SIZE),
                    ui.tokens().foreground,
                );
                response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        true,
                        active,
                        label,
                    )
                });
                if response.clicked() {
                    *selected = page.clone();
                }
            }
        },
    );
}

fn style_picker(ui: &mut egui::Ui) {
    let tokens = ui.tokens();
    let widgets = &mut ui.visuals_mut().widgets;
    for (state, fill, border) in [
        (&mut widgets.inactive, tokens.background, tokens.input),
        (&mut widgets.hovered, tokens.accent, tokens.input),
        (&mut widgets.active, tokens.background, tokens.ring),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = egui::Stroke::new(1_f32, border);
        state.corner_radius = egui::CornerRadius::same(6);
    }
}

fn logout_button(ui: &mut egui::Ui, english: bool) -> egui::Response {
    let label = if english { "Sign out" } else { "退出登录" };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(32.), egui::Sense::click());
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, 6., ui.tokens().accent);
    }
    shadcn_egui::components::icon::paint_icon(
        ui.painter(),
        rect.shrink(7.),
        &shadcn_egui::icons::lucide::LOG_OUT,
        ui.tokens().foreground,
        1.6,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    response.on_hover_text(label)
}

fn section_tabs(ui: &mut egui::Ui, id: &str, selected: &mut usize, labels: &[&str]) {
    let width = labels
        .iter()
        .map(|label| {
            ui.painter()
                .layout_no_wrap((*label).into(), medium_font(14.), ui.tokens().foreground)
                .size()
                .x
                + 20.
        })
        .sum::<f32>()
        + 8.;
    if width <= ui.available_width() {
        ui.add(shadcn_egui::components::tabs::Tabs::new(selected, labels));
    } else {
        ui.scope(|ui| {
            ui.spacing_mut().interact_size.y = 32.;
            style_picker(ui);
            egui::ComboBox::from_id_salt(id)
                .width(ui.available_width().min(440.))
                .icon(providers::native_picker_icon)
                .selected_text(labels[*selected])
                .show_ui(ui, |ui| {
                    for (index, label) in labels.iter().enumerate() {
                        ui.selectable_value(selected, index, *label);
                    }
                });
        });
    }
}

fn settings_shell<T: Clone + PartialEq>(
    ui: &mut egui::Ui,
    rows: &[(T, String)],
    selected: T,
    add_detail: impl FnOnce(&mut egui::Ui),
) -> T {
    let mut selected = selected;
    let area = ui.max_rect();
    if cfg!(target_arch = "wasm32") && area.width() < 760. {
        let labels = rows
            .iter()
            .map(|(_, label)| label.as_str())
            .collect::<Vec<_>>();
        let mut index = rows
            .iter()
            .position(|(value, _)| *value == selected)
            .unwrap_or_default();
        let inset = if area.width() >= 700. { 32 } else { 8 };
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(inset, 4))
            .show(ui, |ui| {
                section_tabs(ui, "settings-tabs", &mut index, &labels)
            });
        selected = rows[index].0.clone();
        ui.add_space(8.);
        add_detail(ui);
        return selected;
    }
    ui.painter().rect_filled(
        egui::Rect::from_min_size(area.min, Vec2::new(200., area.height())),
        0.,
        ui.tokens().sidebar,
    );
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.;
        page_rail(ui, 200., area.height(), rows, &mut selected);
        ui.painter().rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(area.left() + 198.5, area.top()),
                Vec2::new(1., area.height()),
            ),
            0.,
            ui.tokens().border,
        );
        ui.add_space(8.);
        ui.vertical(|ui| {
            ui.set_min_width(ui.available_width());
            add_detail(ui);
        });
    });
    selected
}
fn icon(ctx: &egui::Context, name: &str, bytes: &[u8]) -> egui::TextureHandle {
    let rgba = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .expect("embedded icon")
        .into_rgba8();
    ctx.load_texture(
        name,
        egui::ColorImage::from_rgba_unmultiplied(
            [rgba.width() as usize, rgba.height() as usize],
            &rgba,
        ),
        egui::TextureOptions::LINEAR,
    )
}
struct YoungApp {
    icons: [(Nav, &'static shadcn_egui::Icon); 6],
    logo: egui::TextureHandle,
    api: Api,
    nav: Nav,
    page: Page,
    providers: Providers,
    settings: Settings,
    language: Language,
    editor: Editor,
    assistant: Assistant,
    password: String,
    login_epoch: u64,
    #[cfg(not(target_arch = "wasm32"))]
    launch_presented: bool,
    reload_confirm: bool,
    #[cfg(not(target_arch = "wasm32"))]
    shutdown: Option<std::sync::Arc<DesktopShutdown>>,
    #[cfg(not(target_arch = "wasm32"))]
    desktop_control: Option<std::sync::Arc<std::sync::atomic::AtomicU8>>,
    #[cfg(all(
        not(target_arch = "wasm32"),
        any(target_os = "macos", target_os = "windows")
    ))]
    tray: Option<tray::Tray>,
}
fn navigation_icons() -> [(Nav, &'static shadcn_egui::Icon); 6] {
    [
        (Nav::General, &shadcn_egui::icons::lucide::SETTINGS),
        (Nav::Providers, &shadcn_egui::icons::lucide::DATABASE),
        (Nav::Runtime, &shadcn_egui::icons::lucide::TIMER),
        (Nav::External, &shadcn_egui::icons::lucide::PLUG),
        (Nav::Sync, &shadcn_egui::icons::lucide::CLOUD),
        (Nav::Activity, &shadcn_egui::icons::lucide::SCROLL_TEXT),
    ]
}
impl YoungApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        origin: String,
        token: Option<String>,
        launch: Option<String>,
    ) -> Self {
        #[cfg(target_os = "macos")]
        {
            deep_link::install();
            deep_link::attach_context(cc.egui_ctx.clone());
        }
        install_style(&cc.egui_ctx);
        Self {
            logo: icon(
                &cc.egui_ctx,
                "YoungRouter",
                include_bytes!("../assets/sidebar/YoungRouter.png"),
            ),
            icons: navigation_icons(),
            api: Api::new(cc.egui_ctx.clone(), origin, token, launch),
            nav: Nav::Providers,
            page: Page::Providers,
            providers: Providers::default(),
            settings: Settings::default(),
            language: Language::default(),
            editor: Editor::default(),
            assistant: Assistant::default(),
            password: String::new(),
            login_epoch: 0,
            #[cfg(not(target_arch = "wasm32"))]
            launch_presented: false,
            reload_confirm: false,
            #[cfg(not(target_arch = "wasm32"))]
            shutdown: None,
            #[cfg(not(target_arch = "wasm32"))]
            desktop_control: None,
            #[cfg(all(
                not(target_arch = "wasm32"),
                any(target_os = "macos", target_os = "windows")
            ))]
            tray: None,
        }
    }
    fn login(&mut self, ctx: &egui::Context) {
        let en = self.api.english();
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(((ui.available_height() - 210.) * 0.5).max(0.));
                ui.heading(
                    RichText::new(if en { "Young Router" } else { "漾路由" })
                        .size(21.)
                        .color(ui.tokens().primary),
                );
                ui.add_space(16.);
                let width = ui.available_width().min(280.);
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.password)
                        .password(true)
                        .hint_text(if en { "Admin password" } else { "管理密码" })
                        .vertical_align(egui::Align::Center)
                        .desired_width(width),
                );
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.add_space(8.);
                let enabled = !self.api.busy && !self.password.is_empty();
                let submit = ui.add(
                    shadcn_egui::components::button::Button::new(if en {
                        "Sign in"
                    } else {
                        "登录"
                    })
                    .enabled(enabled),
                );
                if enabled && (submit.clicked() || enter) {
                    self.api.login(std::mem::take(&mut self.password));
                }
                if self.api.busy {
                    crate::spinner::show(ui);
                }
                if let Some((bad, msg)) = &self.api.message {
                    ui.colored_label(
                        if *bad {
                            ui.tokens().destructive
                        } else {
                            SUCCESS
                        },
                        msg,
                    );
                }
            });
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn present_main_window(ctx: &egui::Context) {
        #[cfg(target_os = "macos")]
        set_activation_policy(true);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn hide_main_window(ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        #[cfg(target_os = "macos")]
        set_activation_policy(false);
    }

    #[cfg(target_os = "macos")]
    fn focus_child_viewport(ctx: &egui::Context, viewport: egui::ViewportId) {
        ctx.send_viewport_cmd_to(viewport, egui::ViewportCommand::Focus);
    }

    #[cfg(target_os = "macos")]
    fn apply_deep_link(
        &mut self,
        ctx: &egui::Context,
        link: deep_link::DeepLink,
        previous_children: &[egui::ViewportId],
    ) {
        let deep_link::DeepLink::Open { route, log_tab } = link else {
            return;
        };
        let previous_page = self.page;
        if matches!(route, deep_link::Route::Home) {
            for child in previous_children {
                ctx.send_viewport_cmd_to(*child, egui::ViewportCommand::Close);
            }
            Self::hide_main_window(ctx);
            ctx.request_repaint();
            return;
        }
        self.launch_presented = true;
        match route {
            deep_link::Route::Home => unreachable!(),
            deep_link::Route::General => {
                Self::present_main_window(ctx);
                self.nav = Nav::General;
                self.page = Page::General;
            }
            deep_link::Route::Providers => {
                Self::present_main_window(ctx);
                self.nav = Nav::Providers;
                self.page = Page::Providers;
            }
            deep_link::Route::Runtime => {
                Self::present_main_window(ctx);
                self.nav = Nav::Runtime;
                self.page = Page::Runtime;
            }
            deep_link::Route::Codex => {
                Self::present_main_window(ctx);
                self.nav = Nav::External;
                self.page = Page::Codex;
            }
            deep_link::Route::Claude => {
                Self::present_main_window(ctx);
                self.nav = Nav::External;
                self.page = Page::Claude;
            }
            deep_link::Route::Data => {
                Self::present_main_window(ctx);
                self.nav = Nav::Sync;
                self.page = Page::Data;
            }
            deep_link::Route::ProviderWizard => {
                Self::present_main_window(ctx);
                self.nav = Nav::Providers;
                self.page = Page::Providers;
                self.providers.open_provider_wizard();
                Self::focus_child_viewport(
                    ctx,
                    egui::ViewportId::from_hash_of(("provider-wizard", "provider-wizard")),
                );
            }
            deep_link::Route::WebdavSettings => {
                Self::present_main_window(ctx);
                self.nav = Nav::Sync;
                self.page = Page::Webdav;
                self.settings.open_webdav_settings();
                Self::focus_child_viewport(
                    ctx,
                    egui::ViewportId::from_hash_of("webdav-settings-viewport"),
                );
            }
            deep_link::Route::CodexApiSettings => {
                Self::present_main_window(ctx);
                self.assistant.open_direct_api_settings(&self.api, "codex");
                Self::focus_child_viewport(
                    ctx,
                    egui::ViewportId::from_hash_of(("direct-api-viewport", "codex")),
                );
            }
            deep_link::Route::ClaudeApiSettings => {
                Self::present_main_window(ctx);
                self.assistant.open_direct_api_settings(&self.api, "claude");
                Self::focus_child_viewport(
                    ctx,
                    egui::ViewportId::from_hash_of(("direct-api-viewport", "claude")),
                );
            }
            deep_link::Route::Logs => {
                Self::present_main_window(ctx);
                self.nav = Nav::Activity;
                self.page = Page::Logs;
                self.settings
                    .open_logs_tab(log_tab.map(deep_link::LogTab::key).unwrap_or("requests"));
            }
            deep_link::Route::FileEditor | deep_link::Route::RouteNote => return,
        }
        if page_change_clears_message(previous_page, self.page) {
            self.api.clear_message();
        }
        ctx.request_repaint();
    }

    #[cfg(target_os = "macos")]
    fn apply_pending_deep_links(
        &mut self,
        ctx: &egui::Context,
        previous_children: &[egui::ViewportId],
    ) {
        for link in deep_link::take_pending() {
            self.apply_deep_link(ctx, link, previous_children);
        }
    }

    #[cfg(all(
        not(target_arch = "wasm32"),
        any(target_os = "macos", target_os = "windows")
    ))]
    fn tray_action(&mut self, ctx: &egui::Context) {
        let Some(action) =
            ctx.data_mut(|data| data.remove_temp::<String>(egui::Id::new(tray::ACTION_DATA_KEY)))
        else {
            return;
        };
        let previous_page = self.page;
        match action.as_str() {
            "open-general-settings" => {
                self.nav = Nav::General;
                self.page = Page::General;
            }
            "open-providers-models" => {
                self.nav = Nav::Providers;
                self.page = Page::Providers;
            }
            "open-runtime-settings" => {
                self.nav = Nav::Runtime;
                self.page = Page::Runtime;
            }
            "open-codex-settings" => {
                self.nav = Nav::External;
                self.page = Page::Codex;
            }
            "open-data-management" => {
                self.nav = Nav::Sync;
                self.page = Page::Data;
            }
            "open-logs" => {
                self.nav = Nav::Activity;
                self.page = Page::Logs;
            }
            "toggle-autostart" => {
                let enabled = self.api.snapshot["service"]["auto_start_state"] == "enabled";
                self.api.dispatch(
                    "service",
                    if enabled {
                        "service.autostart_disable"
                    } else {
                        "service.autostart_enable"
                    },
                    serde_json::json!({}),
                );
            }
            "service-start" => {
                self.api.service("service.start", serde_json::json!({}));
            }
            "service-stop" => {
                self.api.service("service.stop", serde_json::json!({}));
            }
            "service-restart" => {
                self.api.service("service.restart", serde_json::json!({}));
            }
            "service-reload" => {
                self.api.service("service.reload", serde_json::json!({}));
            }
            "service-health" => {
                self.api.service("service.health", serde_json::json!({}));
            }
            "show-version" => {
                self.api
                    .notice(format!("Young Router {}", env!("CARGO_PKG_VERSION")));
            }
            "close-window" => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            "quit" => {
                if let Some(tray) = &mut self.tray {
                    tray.quit(ctx);
                }
            }
            _ => {}
        }
        if page_change_clears_message(previous_page, self.page) {
            self.api.clear_message();
        }
        ctx.request_repaint();
    }
    fn app(&mut self, ctx: &egui::Context) {
        let english = self.api.english();
        let tokens = ctx.tokens();
        let icon_stroke = shadcn_egui::Theme::current(ctx).metrics.icon_stroke;
        let previous_page = self.page;
        if let Some(page) = ctx
            .data_mut(|data| data.remove_temp::<String>(egui::Id::new("young-router-provider-tab")))
        {
            self.page = if page == "routes" {
                Page::Routes
            } else {
                Page::Providers
            };
        }
        if page_change_clears_message(previous_page, self.page) {
            self.api.clear_message();
        }
        let chrome = tokens.background;
        let sidebar = if ctx.content_rect().width() < 860. {
            52.
        } else if english {
            220.
        } else {
            200.
        };
        // macOS uses a full-size content view with a transparent native title
        // bar, as Young Router 1 does.  Keep the traffic lights in the native
        // position and reserve the same 32 pt inset plus 38 pt header row.
        let titlebar_height = if cfg!(target_os = "macos") { 70. } else { 36. };
        let compact = self.api.is_web() && ctx.content_rect().width() < 760.;
        if compact {
            egui::Panel::top("mobile-navigation")
                .exact_height(80.)
                .show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(tokens.sidebar)
                        .inner_margin(egui::Margin::symmetric(8, 4)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.add(egui::Image::new((self.logo.id(), Vec2::splat(20.))));
                        ui.label(RichText::new(self.nav.title(english)).semibold());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if logout_button(ui, english).clicked() {
                                self.api.logout();
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.;
                        let width = ui.available_width() / self.icons.len() as f32;
                        for (nav, icon) in self.icons {
                            let selected = self.nav == nav;
                            let (rect, response) =
                                ui.allocate_exact_size(Vec2::new(width, 40.), egui::Sense::click());
                            if selected || response.hovered() {
                                ui.painter().rect_filled(
                                    rect,
                                    6.,
                                    if selected {
                                        tokens.menu_active()
                                    } else {
                                        tokens.menu_hover()
                                    },
                                );
                            }
                            shadcn_egui::components::icon::paint_icon(
                                ui.painter(),
                                egui::Rect::from_center_size(rect.center(), Vec2::splat(20.)),
                                icon,
                                tokens.menu_ink(selected),
                                icon_stroke,
                            );
                            let title = nav.title(english);
                            response.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::SelectableLabel,
                                    true,
                                    selected,
                                    title,
                                )
                            });
                            if response.on_hover_text(title).clicked() {
                                self.nav = nav;
                                self.page = nav.initial_page();
                                self.api.clear_message();
                            }
                        }
                    });
                });
        } else {
            egui::TopBottomPanel::top("application-titlebar")
                .exact_height(titlebar_height)
                .show_separator_line(false)
                .frame(egui::Frame::NONE.fill(chrome))
                .show(ctx, |ui| {
                    let bar = ui.max_rect();
                    let rail = egui::Rect::from_min_size(bar.min, Vec2::new(sidebar, bar.height()));
                    ui.painter().rect_filled(rail, 0., tokens.sidebar);
                    ui.painter().vline(
                        rail.right(),
                        rail.y_range(),
                        egui::Stroke::new(1_f32, tokens.border),
                    );
                    let top_inset = if cfg!(target_os = "macos") { 42. } else { 8. };
                    ui.add_space(top_inset);
                    ui.allocate_ui_with_layout(
                        Vec2::new(ui.available_width(), 20.),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add_space(16.);
                            ui.add(egui::Image::new((self.logo.id(), Vec2::splat(20.))));
                            if sidebar > 52. {
                                ui.label(
                                    RichText::new(if english {
                                        "Young Router"
                                    } else {
                                        "漾路由"
                                    })
                                    .size(SOURCE_LIST_FONT_SIZE)
                                    .semibold(),
                                );
                            }
                            ui.add_space((sidebar + 16. - ui.next_widget_position().x).max(0.));
                            ui.label(
                                RichText::new(self.nav.title(english))
                                    .size(PAGE_TITLE_FONT_SIZE)
                                    .semibold(),
                            );
                        },
                    );
                });
            egui::SidePanel::left("navigation")
                .exact_width(sidebar)
                .resizable(false)
                .show_separator_line(true)
                .frame(
                    egui::Frame::NONE
                        .fill(tokens.sidebar)
                        .inner_margin(egui::Margin::same(10)),
                )
                .show(ctx, |ui| {
                    let window_focused =
                        ctx.input(|input| input.viewport().focused.unwrap_or(true));
                    ui.spacing_mut().item_spacing.y = 0.;
                    for (page, icon) in &self.icons {
                        let selected = *page == self.nav;
                        let (rect, response) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 32.),
                            egui::Sense::click(),
                        );
                        if selected || response.hovered() {
                            ui.painter().rect_filled(
                                rect,
                                8.,
                                if selected {
                                    tokens.menu_active()
                                } else {
                                    tokens.menu_hover()
                                },
                            );
                        }
                        let title = page.title(english);
                        let icon_rect = egui::Rect::from_center_size(
                            rect.left_center()
                                + Vec2::new(if sidebar > 52. { 24. } else { 16. }, 0.),
                            Vec2::splat(20.),
                        );
                        let icon_ink = if selected {
                            tokens.menu_ink(true)
                        } else if window_focused {
                            tokens.foreground
                        } else {
                            tokens.muted_foreground
                        };
                        shadcn_egui::components::icon::paint_icon(
                            ui.painter(),
                            icon_rect,
                            icon,
                            icon_ink,
                            icon_stroke,
                        );
                        if sidebar > 52. {
                            ui.painter().text(
                                rect.left_center() + Vec2::new(42., 0.),
                                egui::Align2::LEFT_CENTER,
                                title,
                                medium_font(SOURCE_LIST_FONT_SIZE),
                                if selected {
                                    tokens.menu_ink(true)
                                } else if window_focused {
                                    tokens.foreground
                                } else {
                                    tokens.muted_foreground
                                },
                            );
                        }
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                true,
                                selected,
                                title,
                            )
                        });
                        if response.clicked() {
                            let next_page = page.initial_page();
                            if page_change_clears_message(self.page, next_page) {
                                self.api.clear_message();
                            }
                            self.nav = *page;
                            self.page = next_page;
                        }
                    }
                    if self.api.is_web() {
                        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                            if logout_button(ui, english).clicked() {
                                self.api.logout()
                            }
                        });
                    }
                });
        }
        let two_rows = compact && self.page != Page::Logs;
        egui::TopBottomPanel::bottom("route-status")
            .exact_height(if two_rows { 58. } else { 24. })
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(tokens.background)
                    .inner_margin(egui::Margin::symmetric(16, 0))
                    .stroke(egui::Stroke::new(1_f32, tokens.border)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().button_padding = Vec2::new(6., 1.);
                ui.spacing_mut().interact_size.y = 20.;
                if self.page == Page::Logs {
                    self.settings.log_status_bar(ui, &mut self.api);
                    return;
                }
                let status_rect = if two_rows {
                    ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), 20.),
                        egui::Sense::hover(),
                    )
                    .0
                } else {
                    ui.max_rect()
                };
                if self.api.loading || self.api.committing {
                    ui.painter().text(
                        status_rect.left_center() + Vec2::new(22., 0.),
                        egui::Align2::LEFT_CENTER,
                        if english {
                            "Working…"
                        } else {
                            "正在处理…"
                        },
                        egui::FontId::proportional(12.),
                        tokens.muted_foreground,
                    );
                    spinner::paint(
                        ui,
                        status_rect.left_center() + Vec2::new(8., 0.),
                        spinner::SIZE,
                        tokens.muted_foreground,
                    );
                } else if let Some((bad, msg)) = &self.api.message {
                    let message_clip = if *bad && !two_rows {
                        egui::Rect::from_min_max(
                            egui::pos2(status_rect.left() + 48., status_rect.top()),
                            status_rect.right_bottom(),
                        )
                    } else {
                        status_rect
                    };
                    ui.painter().with_clip_rect(message_clip).text(
                        status_rect.left_center() + Vec2::new(1., 0.),
                        egui::Align2::LEFT_CENTER,
                        msg,
                        egui::FontId::proportional(12.),
                        if *bad { tokens.destructive } else { SUCCESS },
                    );
                } else {
                    let log_count = (self.page == Page::Logs)
                        .then(|| self.settings.log_line_count())
                        .flatten();
                    let label = log_count
                        .map(|count| {
                            if english {
                                format!("{count} lines")
                            } else {
                                format!("{count} 行")
                            }
                        })
                        .unwrap_or_else(|| {
                            if english {
                                "Ready".into()
                            } else {
                                "就绪".into()
                            }
                        });
                    ui.painter().text(
                        status_rect.left_center() + Vec2::new(1., 0.),
                        egui::Align2::LEFT_CENTER,
                        label,
                        egui::FontId::proportional(12.),
                        tokens.muted_foreground,
                    );
                }
                let domain = self.page.domain(&self.assistant).map(str::to_owned);
                let dirty = domain
                    .as_deref()
                    .is_some_and(|domain| self.api.snapshot["drafts"][domain]["dirty"] == true);
                let conflicted = domain
                    .as_deref()
                    .is_some_and(|domain| self.api.snapshot["disk"][domain]["changed"] == true);
                let edited = if self.page == Page::Webdav {
                    self.settings.changed()
                } else if self.page == Page::Runtime {
                    self.settings.runtime_changed()
                } else if self.page == Page::General {
                    self.language.changed()
                } else if matches!(
                    self.page,
                    Page::Codex
                        | Page::Claude
                        | Page::Antigravity
                        | Page::Pi
                        | Page::Dsh
                        | Page::OpenCode
                ) {
                    self.assistant.changed()
                } else {
                    false
                };
                if conflicted || dirty || edited {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.;
                        if let Some(domain) = domain.as_deref() {
                            let apply_label = if compact && english {
                                "Apply"
                            } else if english {
                                "Apply changes"
                            } else {
                                "应用更改"
                            };
                            if crate::providers::native_primary_button(
                                ui,
                                apply_label,
                                dirty && !conflicted && !self.api.committing && !edited,
                                false,
                            )
                            .clicked()
                            {
                                self.api.commit(domain, true)
                            }
                            let reload_label = if compact && english {
                                "Reload"
                            } else if english {
                                "Reload from disk"
                            } else {
                                "从磁盘重载"
                            };
                            if crate::providers::native_compact_button(
                                ui,
                                reload_label,
                                crate::providers::native_tight_button_width(ui, reload_label),
                                !self.api.committing,
                                13.,
                            )
                            .clicked()
                            {
                                if dirty || edited {
                                    self.reload_confirm = true
                                } else {
                                    self.api.commit(domain, false)
                                }
                            }
                            if conflicted {
                                ui.colored_label(
                                    tokens.destructive,
                                    if english {
                                        "Files changed on disk"
                                    } else {
                                        "磁盘内容已变化"
                                    },
                                );
                            } else if dirty || edited {
                                ui.label(
                                    RichText::new(if english {
                                        "Unapplied changes"
                                    } else {
                                        "有未应用的更改"
                                    })
                                    .color(WARNING),
                                );
                            }
                        }
                    });
                } else if self.api.message.as_ref().is_some_and(|(bad, _)| *bad) {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let refresh_label = if english { "Refresh" } else { "刷新" };
                        if crate::providers::native_compact_button(
                            ui,
                            refresh_label,
                            crate::providers::native_tight_button_width(ui, refresh_label),
                            true,
                            13.,
                        )
                        .clicked()
                        {
                            self.api.refresh()
                        }
                    });
                }
            });
        let settings_margin =
            if !compact && matches!(self.nav, Nav::Runtime | Nav::External | Nav::Sync) {
                egui::Margin::ZERO
            } else if compact {
                egui::Margin::same(8)
            } else if self.nav == Nav::General {
                egui::Margin {
                    left: 24,
                    right: 24,
                    top: 24,
                    bottom: 24,
                }
            } else if self.page == Page::Logs {
                egui::Margin {
                    left: 22,
                    right: 22,
                    top: 12,
                    bottom: 0,
                }
            } else {
                egui::Margin {
                    left: 16,
                    right: 16,
                    top: 12,
                    bottom: 6,
                }
            };
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(tokens.background)
                    .inner_margin(settings_margin),
            )
            .show(ctx, |ui| {
                if self.nav == Nav::Sync {
                    let rows = vec![
                        (
                            Page::Data,
                            if english { "Import" } else { "导入" }.to_owned(),
                        ),
                        (
                            Page::Export,
                            if english { "Export" } else { "导出" }.to_owned(),
                        ),
                        (
                            Page::Webdav,
                            if english { "Sync" } else { "同步" }.to_owned(),
                        ),
                    ];
                    let selected = self.page;
                    let next = settings_shell(ui, &rows, selected, |ui| {
                        crate::scroll::PersistentVertical::new()
                            .auto_shrink([false, false])
                            .show(ui, |ui| match selected {
                                Page::Data => self.editor.data_management(ui, &mut self.api, false),
                                Page::Export => {
                                    self.editor.data_management(ui, &mut self.api, true)
                                }
                                Page::Webdav => self.settings.webdav(ui, &mut self.api),
                                _ => self.editor.data_management(ui, &mut self.api, false),
                            });
                    });
                    if next != selected {
                        self.api.clear_message();
                    }
                    self.page = next;
                    return;
                }
                if self.nav == Nav::External {
                    let rows = [
                        Page::Codex,
                        Page::Claude,
                        Page::Antigravity,
                        Page::Pi,
                        Page::Dsh,
                        Page::OpenCode,
                    ]
                    .into_iter()
                    .map(|page| {
                        let label = match page {
                            Page::Codex => "Codex",
                            Page::Claude => "Claude",
                            Page::Antigravity => "Antigravity",
                            Page::Pi => "Pi",
                            Page::Dsh => "DSH",
                            Page::OpenCode => "OpenCode",
                            _ => page.title(english),
                        };
                        (page, label.to_owned())
                    })
                    .collect::<Vec<_>>();
                    let selected = self.page;
                    let next = settings_shell(ui, &rows, selected, |ui| {
                        let client = match selected {
                            Page::Codex => "codex",
                            Page::Claude => "claude",
                            Page::Antigravity => "antigravity",
                            Page::Pi => "pi",
                            Page::Dsh => "dsh",
                            Page::OpenCode => "opencode",
                            _ => "codex",
                        };
                        // The title band stays in place; only the pane body
                        // below it scrolls, as in the original.
                        self.assistant.header(ui, &self.api, client);
                        crate::scroll::PersistentVertical::new()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                egui::Frame::NONE
                                    .inner_margin(egui::Margin {
                                        left: 24,
                                        right: 24,
                                        top: 0,
                                        bottom: 24,
                                    })
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        self.assistant.show(ui, &mut self.api, client)
                                    });
                            });
                    });
                    if next != selected {
                        self.api.clear_message();
                    }
                    self.page = next;
                    return;
                }
                if self.api.snapshot.is_null() {
                    if self.api.loading {
                        crate::spinner::show(ui);
                        ui.label(if english {
                            "Loading configuration…"
                        } else {
                            "正在读取配置…"
                        });
                    }
                    return;
                }
                match self.page {
                    Page::Routes => self.providers.show(ui, &mut self.api, "routes"),
                    Page::Providers => self.providers.show(ui, &mut self.api, "providers"),
                    page => {
                        let mut draw = |ui: &mut egui::Ui| match page {
                            Page::Routes | Page::Providers => {}
                            Page::Webdav => self.settings.webdav(ui, &mut self.api),
                            Page::Runtime => self.settings.runtime(ui, &mut self.api),
                            Page::General => {
                                self.settings.general(ui, &mut self.api, &mut self.language);
                            }
                            Page::Data => self.editor.data_management(ui, &mut self.api, false),
                            Page::Export => self.editor.data_management(ui, &mut self.api, true),
                            Page::Codex => self.assistant.show(ui, &mut self.api, "codex"),
                            Page::Claude => self.assistant.show(ui, &mut self.api, "claude"),
                            Page::Antigravity => {
                                self.assistant.show(ui, &mut self.api, "antigravity")
                            }
                            Page::Pi => self.assistant.show(ui, &mut self.api, "pi"),
                            Page::Dsh => self.assistant.show(ui, &mut self.api, "dsh"),
                            Page::OpenCode => self.assistant.show(ui, &mut self.api, "opencode"),
                            Page::Logs => self.settings.logs(ui, &mut self.api),
                        };
                        // The runtime rail, the log tabs and the provider
                        // workspaces scroll inside themselves; wrapping them in
                        // this page scroll would move their headers and take
                        // the wheel before their own lists.
                        if matches!(page, Page::Runtime | Page::Logs) {
                            draw(ui);
                        } else {
                            crate::scroll::PersistentVertical::new()
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                                )
                                .auto_shrink([false, false])
                                .show(ui, draw);
                        }
                    }
                }
            });
        self.providers.show_auth_challenge(ctx, &mut self.api);
        if self.providers.take_open_provider() {
            self.page = Page::Providers;
        }
        if self.providers.take_open_routes() {
            self.page = Page::Routes;
        }
        if self.reload_confirm {
            let title = if english {
                "Discard unapplied changes?"
            } else {
                "放弃未应用的更改？"
            };
            let message = if english {
                "Reloading discards the current draft. This cannot be undone."
            } else {
                "重载会放弃当前配置域的草稿。此操作无法撤销。"
            };
            let result = settings::show_decision_viewport(
                ctx,
                "reload-confirm",
                egui::Id::new("reload-confirm"),
                title,
                Vec2::new(420., 160.),
                |ui, native| {
                    if native {
                        ui.add(egui::Label::new(RichText::new(title).size(13.).semibold()).wrap());
                        ui.add_space(11.);
                    }
                    ui.add(egui::Label::new(RichText::new(message).size(13.)).wrap());
                    ui.add_space(11.);
                    settings::decision_buttons(
                        ui,
                        if english {
                            "Keep editing"
                        } else {
                            "继续编辑"
                        },
                        if english { "Reload" } else { "重载" },
                        true,
                    )
                },
            );
            match result {
                settings::DecisionResult::Confirm => {
                    if let Some(domain) = self.page.domain(&self.assistant).map(str::to_owned) {
                        self.api.commit(&domain, false);
                        if domain == "webdav" {
                            self.settings.reset()
                        } else if domain == "runtime" {
                            self.settings.reset_runtime()
                        } else if domain == "language" {
                            self.language.reset()
                        } else if matches!(domain.as_str(), "codex" | "claude" | "clients") {
                            self.assistant.reset()
                        }
                    }
                    self.reload_confirm = false;
                }
                settings::DecisionResult::Cancel => self.reload_confirm = false,
                settings::DecisionResult::Open => {}
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.settings.take_hide_window_request() {
            Self::hide_main_window(ctx);
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn set_activation_policy(regular: bool) {
    use objc2::runtime::AnyObject;

    // NSApplicationActivationPolicy regular / accessory. The bundle starts as
    // an LSUIElement accessory and follows the original host by appearing as a
    // regular Dock app only while a window is visible.
    let policy: isize = if regular { 0 } else { 1 };
    unsafe {
        let app: *mut AnyObject = objc2::msg_send![objc2::class!(NSApplication), sharedApplication];
        let _: bool = objc2::msg_send![app, setActivationPolicy: policy];
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn launch_window_visibility(
    login: bool,
    snapshot_loaded: bool,
    background_enabled: bool,
) -> Option<bool> {
    if login {
        Some(true)
    } else if snapshot_loaded {
        Some(!background_enabled)
    } else {
        None
    }
}

fn page_change_clears_message(previous: Page, next: Page) -> bool {
    previous != next
        && !matches!(
            (previous, next),
            (Page::Providers, Page::Routes) | (Page::Routes, Page::Providers)
        )
}

#[cfg(test)]
mod status_navigation_tests {
    use super::{Page, page_change_clears_message};

    #[test]
    fn switching_provider_workspace_tabs_keeps_its_status_but_other_pages_clear_it() {
        assert!(!page_change_clears_message(Page::Providers, Page::Routes));
        assert!(!page_change_clears_message(Page::Routes, Page::Providers));
        assert!(!page_change_clears_message(Page::Routes, Page::Routes));
        assert!(page_change_clears_message(Page::Providers, Page::General));
        assert!(page_change_clears_message(Page::Codex, Page::Claude));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn background_launch_stays_hidden_until_the_first_snapshot_decides() {
        use super::launch_window_visibility;

        assert_eq!(launch_window_visibility(false, false, true), None);
        assert_eq!(launch_window_visibility(false, false, false), None);
        assert_eq!(launch_window_visibility(false, true, true), Some(false));
        assert_eq!(launch_window_visibility(false, true, false), Some(true));
        assert_eq!(launch_window_visibility(true, false, true), Some(true));
    }
}
impl eframe::App for YoungApp {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        if self.api.is_web() {
            egui::Rgba::from(visuals.panel_fill).to_array()
        } else {
            [0.; 4]
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // eframe skips ui() while hidden. Keep both shutdown and tray wakeups here.
        let requested = self
            .desktop_control
            .as_ref()
            .is_some_and(|control| control.load(std::sync::atomic::Ordering::Acquire) != 0);
        let worker_finished = self
            .shutdown
            .as_ref()
            .is_some_and(|signal| signal.finished.load(std::sync::atomic::Ordering::Acquire));
        if requested || worker_finished {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            if let Some(tray) = &mut self.tray {
                tray.quit(ctx);
                return;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if let Some(tray) = &mut self.tray {
            tray.set_language(self.api.english());
            tray.update(ctx);
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
    }

    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let owned_ctx = root_ui.ctx().clone();
        let ctx = &owned_ctx;
        let previous_children = begin_child_viewport_frame(ctx);
        self.api.poll();
        #[cfg(all(
            not(target_arch = "wasm32"),
            any(target_os = "macos", target_os = "windows")
        ))]
        self.tray_action(ctx);
        if self.api.epoch != self.login_epoch {
            self.login_epoch = self.api.epoch;
            self.providers = Providers::default();
            self.editor = Editor::default();
            self.assistant = Assistant::default();
            self.settings = Settings::default();
            self.language = Language::default();
            self.password.clear();
        }
        #[cfg(target_os = "macos")]
        if !self.api.login {
            self.apply_pending_deep_links(ctx, &previous_children);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !self.launch_presented {
            let background_enabled =
                self.api.snapshot["service"]["launch_background_state"] == "enabled";
            if let Some(present) = launch_window_visibility(
                self.api.login,
                !self.api.snapshot.is_null(),
                background_enabled,
            ) {
                self.launch_presented = true;
                if present {
                    Self::present_main_window(ctx);
                } else {
                    Self::hide_main_window(ctx);
                }
            }
        }
        if self.api.login {
            self.login(ctx)
        } else {
            let previous_child = previous_children.last().copied();
            let mut raise_child = false;
            if !previous_children.is_empty() {
                raise_child = ctx.input(|input| {
                    input.pointer.any_pressed()
                        || input.pointer.any_click()
                        || input.smooth_scroll_delta != Vec2::ZERO
                        || input.zoom_delta() != 1.0
                });
                ctx.input_mut(|input| {
                    input.events.clear();
                    input.pointer = egui::PointerState::default();
                    input.smooth_scroll_delta = Vec2::ZERO;
                });
            }
            self.app(ctx);
            self.assistant
                .render_direct_api_viewports(ctx, &mut self.api);
            let current_children = child_viewports_this_frame(ctx);
            if let Some(child) = current_children.last().copied() {
                main_child_shield(ctx);
                if raise_child || previous_child != Some(child) {
                    ctx.send_viewport_cmd_to(child, egui::ViewportCommand::Focus);
                }
            }
        }
    }
}

fn main_child_shield(ctx: &egui::Context) {
    let rect = ctx.content_rect();
    egui::Area::new(egui::Id::new("main-child-shield"))
        .order(egui::Order::Foreground)
        .fixed_pos(rect.min)
        .constrain(false)
        .movable(false)
        .show(ctx, |ui| {
            ui.set_min_size(rect.size());
            ui.allocate_response(rect.size(), egui::Sense::click_and_drag());
        });
}
fn install_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let semibold_family = egui::FontFamily::Name(SEMIBOLD_FAMILY.into());
    let medium_family = egui::FontFamily::Name(MEDIUM_FAMILY.into());
    let bold_family = egui::FontFamily::Name(BOLD_FAMILY.into());
    #[cfg(target_os = "macos")]
    {
        let system_fonts = macos_system_fonts();
        if let Some(data) = system_fonts.sans_regular.clone() {
            install_host_font_data(
                &mut fonts,
                "macos-sans",
                data,
                &[egui::FontFamily::Proportional],
                true,
            );
        } else {
            install_host_font(
                &mut fonts,
                "macos-sans",
                "/System/Library/Fonts/SFNS.ttf",
                0,
                &[egui::FontFamily::Proportional],
                true,
            );
        }
        if let Some(data) = system_fonts.sans_semibold.clone() {
            install_host_font_data(
                &mut fonts,
                "macos-semibold-latin",
                data,
                &[semibold_family.clone()],
                true,
            );
        } else {
            install_host_font(
                &mut fonts,
                "macos-semibold-latin",
                "/System/Library/Fonts/HelveticaNeue.ttc",
                10,
                &[semibold_family.clone()],
                true,
            );
        }
        if let Some(data) = system_fonts.sans_medium.clone() {
            install_host_font_data(
                &mut fonts,
                "macos-medium-latin",
                data,
                &[medium_family.clone()],
                true,
            );
        }
        if let Some(data) = system_fonts.sans_bold.clone() {
            install_host_font_data(
                &mut fonts,
                "macos-bold-latin",
                data,
                &[bold_family.clone()],
                true,
            );
        } else {
            install_host_font(
                &mut fonts,
                "macos-bold-latin",
                "/System/Library/Fonts/SFNS.ttf",
                0,
                &[bold_family.clone()],
                true,
            );
        }
        if let Some(data) = system_fonts.mono_regular.clone() {
            install_host_font_data(
                &mut fonts,
                "macos-mono",
                data,
                &[egui::FontFamily::Monospace],
                true,
            );
        } else {
            install_host_font(
                &mut fonts,
                "macos-mono",
                "/System/Library/Fonts/SFNSMono.ttf",
                0,
                &[egui::FontFamily::Monospace],
                true,
            );
        }
        let installed = macos_pingfang_font_path().is_some_and(|path| {
            let regular = install_host_font(
                &mut fonts,
                "macos-cjk",
                &path,
                3,
                &[egui::FontFamily::Proportional, egui::FontFamily::Monospace],
                false,
            );
            let medium = install_host_font(
                &mut fonts,
                "macos-cjk-medium",
                &path,
                7,
                &[medium_family.clone()],
                false,
            );
            let semibold = install_host_font(
                &mut fonts,
                "macos-cjk-semibold",
                &path,
                11,
                &[semibold_family.clone()],
                false,
            );
            let bold = install_host_font(
                &mut fonts,
                "macos-cjk-bold",
                &path,
                6,
                &[bold_family.clone()],
                false,
            );
            regular && medium && semibold && bold
        });
        if !installed {
            install_host_font(
                &mut fonts,
                "macos-cjk",
                "/System/Library/Fonts/Hiragino Sans GB.ttc",
                0,
                &[egui::FontFamily::Proportional, egui::FontFamily::Monospace],
                false,
            );
            install_host_font(
                &mut fonts,
                "macos-cjk-semibold",
                "/System/Library/Fonts/Hiragino Sans GB.ttc",
                2,
                &[semibold_family.clone()],
                false,
            );
            install_host_font(
                &mut fonts,
                "macos-cjk-medium",
                "/System/Library/Fonts/Hiragino Sans GB.ttc",
                1,
                &[medium_family.clone()],
                false,
            );
            install_host_font(
                &mut fonts,
                "macos-cjk-bold",
                "/System/Library/Fonts/Hiragino Sans GB.ttc",
                2,
                &[bold_family.clone()],
                false,
            );
        }
    }
    #[cfg(target_os = "windows")]
    {
        let root = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let fonts_dir = root.join("Fonts");
        for (name, file, families, front) in [
            (
                "windows-sans",
                "segoeui.ttf",
                &[egui::FontFamily::Proportional][..],
                true,
            ),
            (
                "windows-mono",
                "consola.ttf",
                &[egui::FontFamily::Monospace][..],
                true,
            ),
            (
                "windows-cjk",
                "msyh.ttc",
                &[egui::FontFamily::Proportional, egui::FontFamily::Monospace][..],
                false,
            ),
        ] {
            if let Some(path) = fonts_dir.join(file).to_str() {
                install_host_font(&mut fonts, name, path, 0, families, front);
            }
        }
        if let Some(path) = fonts_dir.join("seguisb.ttf").to_str() {
            install_host_font(
                &mut fonts,
                "windows-semibold-latin",
                path,
                0,
                &[semibold_family.clone()],
                true,
            );
            install_host_font(
                &mut fonts,
                "windows-medium-latin",
                path,
                0,
                &[medium_family.clone()],
                true,
            );
        }
        if let Some(path) = fonts_dir.join("segoeuib.ttf").to_str() {
            install_host_font(
                &mut fonts,
                "windows-bold-latin",
                path,
                0,
                &[bold_family.clone()],
                true,
            );
        }
        if let Some(path) = fonts_dir.join("msyhbd.ttc").to_str() {
            install_host_font(
                &mut fonts,
                "windows-cjk-semibold",
                path,
                0,
                &[semibold_family.clone()],
                false,
            );
            install_host_font(
                &mut fonts,
                "windows-cjk-medium",
                path,
                0,
                &[medium_family.clone()],
                false,
            );
            install_host_font(
                &mut fonts,
                "windows-cjk-bold",
                path,
                0,
                &[bold_family.clone()],
                false,
            );
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        fonts.font_data.insert(
            "bundled-sc".into(),
            egui::FontData::from_static(include_bytes!("../assets/NotoSansSC.ttf")).into(),
        );
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("bundled-sc".into());
        }
        fonts
            .families
            .entry(semibold_family.clone())
            .or_default()
            .push("bundled-sc".into());
        fonts
            .families
            .entry(medium_family.clone())
            .or_default()
            .push("bundled-sc".into());
        fonts
            .families
            .entry(bold_family.clone())
            .or_default()
            .push("bundled-sc".into());
    }
    let fallback_names = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let semibold_names = fonts.families.entry(semibold_family).or_default();
    for name in &fallback_names {
        if !semibold_names.contains(name) {
            semibold_names.push(name.clone());
        }
    }
    let medium_names = fonts.families.entry(medium_family).or_default();
    for name in &fallback_names {
        if !medium_names.contains(name) {
            medium_names.push(name.clone());
        }
    }
    let bold_names = fonts.families.entry(bold_family).or_default();
    for name in &fallback_names {
        if !bold_names.contains(name) {
            bold_names.push(name.clone());
        }
    }
    #[cfg(target_os = "macos")]
    for (name, scale) in [
        ("macos-sans", 0.9917),
        ("macos-medium-latin", 0.9825),
        ("macos-semibold-latin", 0.9832),
        ("macos-bold-latin", 1.0),
        ("macos-cjk", 0.9922),
        ("macos-cjk-medium", 0.9922),
        ("macos-cjk-semibold", 0.9922),
        ("macos-cjk-bold", 0.9922),
    ] {
        if let Some(data) = fonts.font_data.get_mut(name) {
            std::sync::Arc::make_mut(data).tweak.scale = scale;
        }
    }
    ctx.set_theme(egui::ThemePreference::Light);
    shadcn_egui::Preset::default()
        .theme()
        .apply_with_fonts(ctx, fonts);
    let tokens = ctx.tokens();
    // Keep the original layout metrics and persistent AppKit scroll capsules
    // on top of the shadcn palette and component recipes.
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        ctx.style_mut_of(theme, |style| {
            style.spacing.item_spacing = Vec2::new(6., 4.);
            style.spacing.button_padding = Vec2::new(8., 2.);
            style.spacing.interact_size.y = 21.;
            // Show the scrollbar immediately so its first frame is interactive.
            style.animation_time = 0.0;
            style.spacing.scroll.floating = true;
            style.spacing.scroll.bar_width = 6.;
            style.spacing.scroll.floating_width = 6.;
            style.spacing.scroll.floating_allocated_width = 0.;
            style.spacing.scroll.bar_inner_margin = 2.;
            style.spacing.scroll.bar_outer_margin = 2.5;
            style.spacing.scroll.foreground_color = true;
            style.spacing.scroll.dormant_background_opacity = 0.;
            style.spacing.scroll.active_background_opacity = 0.;
            style.spacing.scroll.interact_background_opacity = 0.;
            // `LiteLLMPersistentScroller.drawKnob` picks its alpha from
            // `hitPart == .knob` only: the pointer anywhere else on the capsule's
            // strip leaves the idle look.  egui's interact opacity covers the whole
            // scroll-bar response, so pin it to the dormant value and let the
            // knob-only `is_hovering_handle` branch pick the hovered ink instead.
            style.spacing.scroll.dormant_handle_opacity = 0.55;
            style.spacing.scroll.active_handle_opacity = 0.55;
            style.spacing.scroll.interact_handle_opacity = 0.55;
            // The remaining hand-painted AppKit controls and the native scroll
            // capsule still derive their state ink and 3 pt radius from egui's
            // widget visuals.  shadcn components use the theme recipes instead.
            style.visuals.widgets.inactive.fg_stroke.color = tokens.muted_foreground;
            style.visuals.widgets.hovered.fg_stroke.color = tokens.foreground;
            style.visuals.widgets.active.fg_stroke.color = tokens.foreground;
            style.visuals.widgets.open.fg_stroke.color = tokens.foreground;
            style.visuals.widgets.inactive.bg_fill = tokens.control();
            style.visuals.widgets.inactive.weak_bg_fill = tokens.control();
            style.visuals.widgets.hovered.bg_fill = tokens.control_hover();
            style.visuals.widgets.hovered.weak_bg_fill = tokens.control_hover();
            style.visuals.widgets.active.bg_fill = tokens.control_pressed();
            style.visuals.widgets.active.weak_bg_fill = tokens.control_pressed();
            style.visuals.widgets.open.bg_fill = tokens.control_hover();
            style.visuals.widgets.open.weak_bg_fill = tokens.control_hover();
            style.visuals.selection.bg_fill = tokens.selection_fill();
            style.visuals.selection.stroke.color = tokens.foreground;
            style.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(3);
            style.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(3);
            style.visuals.widgets.active.corner_radius = egui::CornerRadius::same(3);
            style
                .text_styles
                .insert(egui::TextStyle::Body, egui::FontId::proportional(13.));
            style
                .text_styles
                .insert(egui::TextStyle::Button, egui::FontId::proportional(13.));
            style.text_styles.insert(
                egui::TextStyle::Small,
                egui::FontId::proportional(UI_TIP_FONT_SIZE),
            );
            style
                .text_styles
                .insert(egui::TextStyle::Heading, egui::FontId::proportional(21.));
            style
                .text_styles
                .insert(egui::TextStyle::Monospace, egui::FontId::monospace(14.));
        });
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn install_host_font(
    fonts: &mut egui::FontDefinitions,
    name: &str,
    path: &str,
    index: u32,
    families: &[egui::FontFamily],
    first: bool,
) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let mut data = egui::FontData::from_owned(bytes);
    data.index = index;
    install_font_data(fonts, name, data, families, first);
    true
}

#[cfg(target_os = "macos")]
fn install_host_font_data(
    fonts: &mut egui::FontDefinitions,
    name: &str,
    bytes: Vec<u8>,
    families: &[egui::FontFamily],
    first: bool,
) {
    install_font_data(
        fonts,
        name,
        egui::FontData::from_owned(bytes),
        families,
        first,
    );
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn install_font_data(
    fonts: &mut egui::FontDefinitions,
    name: &str,
    data: egui::FontData,
    families: &[egui::FontFamily],
    first: bool,
) {
    fonts.font_data.insert(name.to_owned(), data.into());
    for family in families {
        let names = fonts.families.entry(family.clone()).or_default();
        if first {
            names.insert(0, name.to_owned());
        } else if !names.iter().any(|item| item == name) {
            names.insert(1.min(names.len()), name.to_owned());
        }
    }
}

#[cfg(target_os = "macos")]
struct MacosSystemFonts {
    sans_regular: Option<Vec<u8>>,
    sans_semibold: Option<Vec<u8>>,
    sans_medium: Option<Vec<u8>>,
    sans_bold: Option<Vec<u8>>,
    mono_regular: Option<Vec<u8>>,
}

#[cfg(target_os = "macos")]
fn macos_system_fonts() -> &'static MacosSystemFonts {
    static FONTS: std::sync::OnceLock<MacosSystemFonts> = std::sync::OnceLock::new();
    FONTS.get_or_init(|| MacosSystemFonts {
        sans_regular: instantiate_macos_font(
            "/System/Library/Fonts/SFNS.ttf",
            &[("opsz", 17.), ("wdth", 100.), ("wght", 400.)],
        ),
        sans_semibold: instantiate_macos_font(
            "/System/Library/Fonts/SFNS.ttf",
            &[("opsz", 17.), ("wdth", 100.), ("wght", 590.)],
        ),
        sans_medium: instantiate_macos_font(
            "/System/Library/Fonts/SFNS.ttf",
            &[("opsz", 17.), ("wdth", 100.), ("wght", 510.)],
        ),
        sans_bold: instantiate_macos_font(
            "/System/Library/Fonts/SFNS.ttf",
            &[("opsz", 17.), ("wdth", 100.), ("wght", 700.)],
        ),
        mono_regular: instantiate_macos_font(
            "/System/Library/Fonts/SFNSMono.ttf",
            &[("YAXS", 324.3341), ("wght", 400.)],
        ),
    })
}

#[cfg(target_os = "macos")]
fn instantiate_macos_font(path: &str, axes: &[(&str, f64)]) -> Option<Vec<u8>> {
    use fontoxide_ttlib::{Font, ReadOptions, WriteOptions};
    use fontoxide_varlib::instancer::{
        AxisLimits, AxisTriple, InstancerOptions, OverlapMode, instantiate_variable_font,
    };

    let bytes = std::fs::read(path).ok()?;
    let mut font = Font::read(
        bytes,
        ReadOptions {
            recalc_timestamp: false,
            recalc_bboxes: false,
            ..Default::default()
        },
    )
    .ok()?;
    let limits: AxisLimits = axes
        .iter()
        .map(|(tag, value)| ((*tag).to_owned(), Some(AxisTriple::pin(*value))))
        .collect();
    instantiate_variable_font(
        &mut font,
        &limits,
        &InstancerOptions {
            optimize: true,
            overlap: OverlapMode::KeepAndSetFlags,
            make_static: true,
            update_font_names: false,
            downgrade_cff2: false,
        },
    )
    .ok()?;
    font.write(&WriteOptions::default()).ok()
}

#[cfg(target_os = "macos")]
fn macos_pingfang_font_path() -> Option<String> {
    let mut asset_dirs: Vec<_> = std::fs::read_dir("/System/Library/AssetsV2")
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("com_apple_MobileAsset_Font")
        })
        .map(|entry| entry.path())
        .collect();
    asset_dirs.sort();
    asset_dirs.into_iter().find_map(|asset_dir| {
        std::fs::read_dir(asset_dir)
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("AssetData/PingFang.ttc"))
            .find(|path| path.is_file())
            .and_then(|path| path.to_str().map(str::to_owned))
    })
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn macos_system_fonts_match_native_text_metrics() {
    let ctx = egui::Context::default();
    install_style(&ctx);
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |_| {});
    });
    ctx.fonts_mut(|fonts| {
        let mut width = |text: &str, font| {
            fonts
                .layout_no_wrap(text.to_owned(), font, egui::Color32::BLACK)
                .size()
                .x
        };

        let regular = width("flux-code", egui::FontId::proportional(13.));
        let medium = width("flux-code", medium_font(13.));
        let semibold = width("flux-code", semibold_font(13.));
        assert!((57. ..=60.).contains(&regular), "{regular}");
        assert!((59. ..=62.).contains(&medium), "{medium}");
        assert!((60. ..=63.).contains(&semibold), "{semibold}");

        let cjk = width("供应商名称", egui::FontId::proportional(13.));
        assert!((63. ..=67.).contains(&cjk), "{cjk}");
    });
}

#[test]
fn install_style_applies_the_shadcn_light_palette() {
    let ctx = egui::Context::default();
    install_style(&ctx);
    let expected = shadcn_egui::Preset::default().theme();
    let light = expected.palette_of(egui::Theme::Light);

    assert_eq!(
        shadcn_egui::Theme::current(&ctx).palette().primary,
        light.primary
    );
    assert_eq!(
        shadcn_egui::Theme::current(&ctx).palette().foreground,
        light.foreground
    );
    assert_eq!(
        ctx.style_of(egui::Theme::Light).visuals.panel_fill,
        light.background
    );
    assert_eq!(
        ctx.style_of(egui::Theme::Light).visuals.window_fill,
        light.card
    );

    let tokens = ctx.tokens();
    assert_eq!(tokens.background.to_array(), [255, 255, 255, 255]);
    assert_eq!(tokens.sidebar.to_array(), [250, 250, 250, 255]);
    assert_ne!(tokens.sidebar, tokens.background);
    assert_eq!(tokens.selection_fill(), tokens.menu_active());
    assert_eq!(tokens.menu_active().to_array(), [235, 235, 235, 255]);
    assert_eq!(tokens.menu_hover(), light.accent);
    assert_eq!(tokens.menu_ink(true), light.accent_foreground);
    assert_ne!(tokens.menu_active(), light.primary);
    assert!(
        tokens.menu_active().r() < tokens.menu_hover().r(),
        "active rows must be more visible than hover feedback"
    );
    assert!(
        tokens.menu_active().r() < tokens.control_hover().r()
            && tokens.control_hover().r() < tokens.control().r(),
        "selected rows, hovered controls, and resting controls need distinct light tiers"
    );
    assert!(
        tokens.menu_active().r() > 200
            && tokens.menu_active().g() > 200
            && tokens.menu_active().b() > 200,
        "active menu rows use a quiet neutral surface, got {:?}",
        tokens.menu_active()
    );
    let style = ctx.style_of(egui::Theme::Light);
    assert_eq!(style.visuals.selection.bg_fill, tokens.menu_active());
    assert_eq!(style.visuals.selection.stroke.color, tokens.foreground);
    assert_eq!(
        style.visuals.widgets.hovered.bg_fill,
        tokens.control_hover()
    );
    assert_eq!(
        style.visuals.widgets.active.bg_fill,
        tokens.control_pressed()
    );
}

#[test]
fn selected_popup_rows_use_a_light_surface_and_dark_ink() {
    let ctx = egui::Context::default();
    install_style(&ctx);
    let output = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(260., 90.),
            )),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ui.selectable_label(true, "Selected menu item");
            });
        },
    );
    let tokens = ctx.tokens();
    assert!(
        output.shapes.iter().any(|clipped| matches!(
            &clipped.shape,
            egui::Shape::Rect(shape) if shape.fill == tokens.menu_active()
        )),
        "selected egui menu rows should use the light menu surface"
    );
    let ink = output
        .shapes
        .iter()
        .find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(shape) if shape.galley.text() == "Selected menu item" => {
                Some(shape.fallback_color)
            }
            _ => None,
        })
        .expect("selected menu item text");
    assert_eq!(ink, tokens.foreground);
    assert_ne!(tokens.menu_active(), tokens.primary);
}

#[test]
fn navigation_icons_use_the_bundled_lucide_outline_set() {
    let icons = navigation_icons();
    assert_eq!(
        icons.map(|(_, icon)| icon.name),
        [
            "settings",
            "database",
            "timer",
            "plug",
            "cloud",
            "scroll-text",
        ]
    );
}

#[cfg(test)]
#[test]
fn persistent_scroll_capsule_darkens_when_the_knob_is_hovered_or_pressed() {
    fn over_white(color: egui::Color32) -> u16 {
        u16::from(color.r()) + 255 - u16::from(color.a())
    }

    let ctx = egui::Context::default();
    install_style(&ctx);
    let tokens = ctx.tokens();

    fn run(ctx: &egui::Context, events: Vec<egui::Event>) -> (egui::Rect, egui::Color32, u8) {
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(220., 140.),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    crate::scroll::PersistentVertical::new()
                        .id_salt("debug-scroll")
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
                        .max_height(80.)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add_space(400.);
                        });
                });
            },
        );
        let scroll_rects: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) if (rect.rect.width() - 6.).abs() < 0.1 => {
                    Some((rect.rect, rect.fill, rect.corner_radius.nw))
                }
                _ => None,
            })
            .collect();
        assert_eq!(scroll_rects.len(), 2, "one empty track and one knob");
        assert_eq!(scroll_rects[0].1.a(), 0, "the track stays invisible");
        let (rect, fill, radius) = scroll_rects[1];
        assert!(fill.a() > 0, "the knob stays visible while idle");
        (rect, fill, radius)
    }

    let idle = run(&ctx, Vec::new());
    let center = idle.0.center();
    let strip_point = egui::pos2(center.x, idle.0.bottom() + 6.);
    let strip_hover = run(&ctx, vec![egui::Event::PointerMoved(strip_point)]);
    let hover = run(&ctx, vec![egui::Event::PointerMoved(center)]);
    let press = run(
        &ctx,
        vec![egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
    );

    assert_eq!(idle.0, hover.0, "hover must not widen the capsule");
    assert_eq!(hover.0, press.0);
    assert_eq!(strip_hover.0, idle.0);
    let expected_idle = over_white(tokens.muted_foreground.gamma_multiply(0.55));
    let expected_hover = over_white(tokens.foreground.gamma_multiply(0.55));
    assert!((expected_idle.saturating_sub(2)..=expected_idle + 2).contains(&over_white(idle.1)));
    assert!((expected_hover.saturating_sub(2)..=expected_hover + 2).contains(&over_white(hover.1)));
    assert_eq!(hover.1, press.1, "a pressed knob matches hover");
    assert_eq!(idle.2, 3, "the 6 pt capsule is fully rounded");
    assert_eq!(hover.2, 3);
    assert_eq!(press.2, 3);
    assert_eq!(
        over_white(strip_hover.1),
        over_white(idle.1),
        "hovering the strip outside the knob leaves the idle alpha"
    );
}
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub struct DesktopShutdown {
    finished: std::sync::atomic::AtomicBool,
    context: std::sync::OnceLock<egui::Context>,
}

#[cfg(not(target_arch = "wasm32"))]
impl DesktopShutdown {
    pub fn finish(&self) {
        self.finished
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(context) = self.context.get() {
            context.request_repaint();
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod desktop_shutdown_tests {
    use super::*;
    use std::sync::{Arc, atomic::Ordering, mpsc};

    #[test]
    fn core_exit_before_window_creation_is_observable_on_first_frame() {
        let shutdown = DesktopShutdown::default();
        shutdown.finish();
        shutdown.context.get_or_init(egui::Context::default);
        assert!(shutdown.finished.load(Ordering::Acquire));
    }

    #[test]
    fn core_exit_wakes_the_root_viewport_without_a_ui_frame() {
        let shutdown = Arc::new(DesktopShutdown::default());
        let ctx = shutdown.context.get_or_init(egui::Context::default);
        let (sender, receiver) = mpsc::channel();
        ctx.set_request_repaint_callback(move |request| {
            sender.send(request.viewport_id).unwrap();
        });
        let worker = shutdown.clone();
        std::thread::spawn(move || worker.finish()).join().unwrap();
        assert_eq!(receiver.try_recv(), Ok(egui::ViewportId::ROOT));
        assert!(shutdown.finished.load(Ordering::Acquire));
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn run_native(
    origin: String,
    token: String,
    shutdown: std::sync::Arc<DesktopShutdown>,
    desktop_control: std::sync::Arc<std::sync::atomic::AtomicU8>,
) -> eframe::Result {
    #[cfg(target_os = "macos")]
    deep_link::install();
    let viewport = egui::ViewportBuilder::default()
        .with_title("漾路由")
        .with_visible(false)
        .with_transparent(true)
        .with_inner_size(if cfg!(target_os = "windows") {
            [960., 660.]
        } else if cfg!(target_os = "macos") {
            [990., 660.]
        } else {
            [990., 628.]
        })
        .with_min_inner_size(if cfg!(target_os = "windows") {
            [900., 560.]
        } else if cfg!(target_os = "macos") {
            [960., 560.]
        } else {
            [860., 560.]
        });
    #[cfg(target_os = "macos")]
    let viewport = viewport
        .with_fullsize_content_view(true)
        .with_title_shown(false)
        .with_titlebar_shown(false);
    let mut options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport,
        ..Default::default()
    };
    let backend = if cfg!(target_os = "macos") {
        eframe::wgpu::Backends::METAL
    } else if cfg!(target_os = "windows") {
        eframe::wgpu::Backends::DX12
    } else {
        eframe::wgpu::Backends::VULKAN
    };
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.instance_descriptor.backends = backend;
    }
    eframe::run_native(
        "",
        options,
        Box::new(move |cc| {
            let mut app = YoungApp::new(cc, origin, Some(token), None);
            shutdown.context.get_or_init(|| cc.egui_ctx.clone());
            app.shutdown = Some(shutdown);
            app.desktop_control = Some(desktop_control);
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            {
                app.tray = Some(tray::Tray::new(app.api.english()).map_err(std::io::Error::other)?);
            }
            Ok(Box::new(app))
        }),
    )
}
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn start(canvas: web_sys::HtmlCanvasElement) -> Result<(), wasm_bindgen::JsValue> {
    let mut options = eframe::WebOptions::default();
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.instance_descriptor.backends =
            eframe::wgpu::Backends::BROWSER_WEBGPU | eframe::wgpu::Backends::GL;
    }
    eframe::WebRunner::new()
        .start(
            canvas,
            options,
            Box::new(move |cc| Ok(Box::new(YoungApp::new(cc, String::new(), None, None)))),
        )
        .await
}
