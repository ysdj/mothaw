mod api;
mod assistant;
mod chatbox;
#[cfg(target_os = "macos")]
mod deep_link;
mod editor;
mod form;
#[allow(dead_code)] // shared control layer; call sites move over file by file
mod kit;
mod language;
mod mobile;
#[cfg(target_os = "macos")]
mod native_relay_login;
#[cfg(target_os = "macos")]
pub use native_relay_login::{RelayHost, RelayRequest};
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

use providers::Providers;
use settings::Settings;
use theme::ThemeTokens;

const SEMIBOLD_FAMILY: &str = "semibold";
const MEDIUM_FAMILY: &str = "medium";
const BOLD_FAMILY: &str = "bold";
pub(crate) const UI_FONT_SIZE: f32 = 13.;
pub(crate) const UI_TIP_FONT_SIZE: f32 = 12.;
pub(crate) const SOURCE_LIST_FONT_SIZE: f32 = 13.5;
pub(crate) const PAGE_TITLE_FONT_SIZE: f32 = 15.;
/// Compact 24 pt select for the online-usage pager.
pub(crate) const PAGER_SELECT_SIZE: shadcn_egui::style::AppVariant<
    shadcn_egui::components::select::SelectSize,
> = shadcn_egui::components::select::SelectSize::app("usage-pager");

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
    Assistant,
    More,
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
    Assistant,
    More,
}
impl Nav {
    fn is_primary_mobile(self) -> bool {
        matches!(self, Self::Assistant | Self::Providers | Self::Activity)
    }

    fn title(self, en: bool) -> &'static str {
        match (self, en) {
            (Self::General, true) => "General",
            (Self::General, false) => "常规",
            (Self::Providers, true) => "Providers and models",
            (Self::Providers, false) => "供应商与模型",
            (Self::Runtime, true) => "Runtime",
            (Self::Runtime, false) => "运行时",
            (Self::External, true) => "External clients",
            (Self::External, false) => "外部客户端",
            (Self::Sync, true) => "Backup and sync",
            (Self::Sync, false) => "备份与同步",
            (Self::Activity, true) => "Tasks and logs",
            (Self::Activity, false) => "任务与日志",
            (Self::Assistant, true) => "Assistant",
            (Self::Assistant, false) => "助手",
            (Self::More, true) => "More",
            (Self::More, false) => "更多",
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
            Self::Assistant => Page::Assistant,
            Self::More => Page::More,
        }
    }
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
    kit::tool_button(ui, &shadcn_egui::icons::lucide::LOG_OUT, label, true)
}

fn section_tabs(ui: &mut egui::Ui, id: &str, selected: &mut usize, labels: &[&str]) {
    if mobile::active(ui.ctx()) {
        mobile::tabs(ui, id, selected, labels);
        return;
    }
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
        kit::select(
            ui,
            id,
            selected,
            labels,
            ui.available_width().min(440.),
            true,
            shadcn_egui::components::select::SelectSize::Sm,
        );
    }
}

/// A shadcn `Tabs` list in the `Line` variant. Tabs that do not fit the
/// width of `ui` continue on another line, so a long list (the runtime
/// categories) stays visible instead of overflowing the pane.
fn line_tabs(ui: &mut egui::Ui, selected: &mut usize, labels: &[&str]) {
    use shadcn_egui::components::tabs::{Tabs, TabsVariant};
    use shadcn_egui::style::{Recipe, State, pick};
    let theme = shadcn_egui::Theme::current(ui.ctx());
    let state = theme.state(ui.ctx(), State::HORIZONTAL.or(State::VARIANT_LINE));
    let trigger = [&*theme.style.tabs_trigger];
    let list = [
        &*theme.style.tabs_list,
        &*theme.style.tabs_list_variant_line,
    ];
    let look = shadcn_egui::components::text::TextLook::resolve(ui, &trigger, state);
    let len = |layers: &[&Recipe], field: fn(&Recipe) -> &shadcn_egui::style::Prop<f32>| {
        pick(layers, field, state).unwrap_or(0.)
    };
    let (pad_l, pad_r) = (
        len(&trigger, |r| &r.pad_left),
        len(&trigger, |r| &r.pad_right),
    );
    let border = shadcn_egui::components::shared::line_width(
        len(&trigger, |r| &r.border_width),
        ui.ctx().pixels_per_point(),
    );
    let gap = len(&list, |r| &r.gap);
    let list_pad = len(&list, |r| &r.pad_left) + len(&list, |r| &r.pad_right);
    let widths: Vec<f32> = labels
        .iter()
        .map(|label| {
            look.layout(ui, *label, egui::TextWrapMode::Extend, f32::INFINITY)
                .size()
                .x
                + pad_l
                + pad_r
                + border * 2.
        })
        .collect();
    let room = ui.available_width() - 1.;
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    let mut used = list_pad;
    for (index, width) in widths.iter().enumerate() {
        let step = if index == start { *width } else { gap + *width };
        if index > start && used + step > room {
            lines.push((start, index));
            start = index;
            used = list_pad + *width;
        } else {
            used += step;
        }
    }
    lines.push((start, labels.len()));
    // Each line is its own tab list: the line holding the selection draws it
    // active, the others none. A line's indicator reaches a few points below
    // its list, so the lines are spaced to clear it.
    let focus_key = ui.id().with("wrapped-tabs-focus");
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 6.;
        let previous = ui
            .data(|data| data.get_temp::<Vec<egui::Id>>(focus_key))
            .unwrap_or_default();
        let focused = ui.memory(|memory| memory.focused());
        let mut key_target = None;
        if let Some(index) = previous.iter().position(|id| Some(*id) == focused) {
            let pressed = |key| ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, key));
            key_target = if pressed(egui::Key::ArrowRight) {
                Some((index + 1) % labels.len())
            } else if pressed(egui::Key::ArrowLeft) {
                Some((index + labels.len() - 1) % labels.len())
            } else if pressed(egui::Key::Home) {
                Some(0)
            } else if pressed(egui::Key::End) {
                Some(labels.len() - 1)
            } else {
                None
            };
            if let Some(index) = key_target {
                *selected = index;
                ui.memory_mut(|memory| memory.request_focus(previous[index]));
            }
        }
        let mut ids = Vec::with_capacity(labels.len());
        for (from, to) in lines {
            let mut local = if (from..to).contains(&*selected) {
                *selected - from
            } else {
                to - from
            };
            let response =
                ui.add(Tabs::new(&mut local, &labels[from..to]).variant(TabsVariant::Line));
            ids.extend((0..to - from).map(|index| response.id.with(("tab", index))));
            if response.changed() {
                *selected = from + local;
            }
        }
        if let Some(index) = key_target {
            *selected = index;
            ui.memory_mut(|memory| memory.request_focus(ids[index]));
        }
        ui.data_mut(|data| data.insert_temp(focus_key, ids));
    });
}

/// Resolve the active tab before drawing its body so both change in the same pass.
fn settings_tabs<T: Clone + PartialEq>(
    ui: &mut egui::Ui,
    id: &str,
    rows: &[(T, impl AsRef<str>)],
    selected: &T,
) -> T {
    let mut index = rows
        .iter()
        .position(|(value, _)| value == selected)
        .unwrap_or_default();
    let labels = rows
        .iter()
        .map(|(_, label)| label.as_ref())
        .collect::<Vec<_>>();
    let gutter = kit::page_inset(ui.available_width()).left;
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(gutter, 4))
        .show(ui, |ui| {
            if mobile::active(ui.ctx()) || ui.available_width() < 500. {
                section_tabs(ui, id, &mut index, &labels);
            } else {
                line_tabs(ui, &mut index, &labels);
            }
        });
    kit::divider(ui);
    rows[index].0.clone()
}

fn sidebar_logo(ctx: &egui::Context) -> egui::TextureHandle {
    // Match the neutral navigation without altering the app or tray artwork.
    let rgba = image::load_from_memory_with_format(
        include_bytes!("../assets/sidebar/YoungRouter.png"),
        image::ImageFormat::Png,
    )
    .expect("embedded icon")
    .grayscale()
    .into_rgba8();
    ctx.load_texture(
        "YoungRouter",
        egui::ColorImage::from_rgba_unmultiplied(
            [rgba.width() as usize, rgba.height() as usize],
            &rgba,
        ),
        egui::TextureOptions::LINEAR,
    )
}
type Navigation = [(Nav, &'static shadcn_egui::Icon); 7];
#[cfg(target_os = "macos")]
#[derive(Default)]
struct TitlebarClicks {
    last: Option<(f64, egui::Pos2)>,
}

#[cfg(target_os = "macos")]
impl TitlebarClicks {
    fn record(&mut self, time: f64, pos: egui::Pos2, delay: f64, max_distance: f32) -> bool {
        let paired = self.last.is_some_and(|(last_time, last_pos)| {
            time - last_time < delay && last_pos.distance(pos) < max_distance
        });
        if paired {
            self.last = None;
        } else {
            self.last = Some((time, pos));
        }
        paired
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq)]
struct NormalWindowGeometry {
    inner_position_pixels: Option<egui::Pos2>,
    outer_position_pixels: Option<egui::Pos2>,
    inner_size_points: egui::Vec2,
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct WindowGeometryPersistence {
    normal: Option<NormalWindowGeometry>,
    candidate: Option<NormalWindowGeometry>,
    candidate_since: Option<std::time::Instant>,
    pending_restore: Option<NormalWindowGeometry>,
    seen_restricted: bool,
    fullscreen: bool,
    maximized: bool,
}

#[cfg(target_os = "macos")]
impl WindowGeometryPersistence {
    fn observe(
        &mut self,
        maximized: bool,
        fullscreen: bool,
        normal: Option<NormalWindowGeometry>,
        now: std::time::Instant,
    ) -> Option<std::time::Duration> {
        const SETTLE: std::time::Duration = std::time::Duration::from_millis(250);
        self.maximized = maximized;
        self.fullscreen = fullscreen;
        let Some(current) = normal else {
            self.candidate = None;
            self.candidate_since = None;
            if maximized || fullscreen {
                self.seen_restricted = true;
            }
            return None;
        };
        if self.normal.is_none() && !self.seen_restricted {
            self.normal = Some(current);
            return None;
        }
        if self.normal.as_ref() == Some(&current) {
            self.candidate = None;
            self.candidate_since = None;
            return None;
        }
        if self.candidate.as_ref() == Some(&current) {
            let since = self.candidate_since.unwrap_or(now);
            let elapsed = now.saturating_duration_since(since);
            if elapsed >= SETTLE {
                self.normal = Some(current);
                self.candidate = None;
                self.candidate_since = None;
                return None;
            }
            return Some(SETTLE - elapsed);
        }
        self.candidate = Some(current);
        self.candidate_since = Some(now);
        Some(SETTLE)
    }

    fn serialized(&mut self) -> Option<String> {
        if self.normal.is_none() {
            if !self.seen_restricted {
                return None;
            }
            // The old eframe persisted a maximized frame as the normal size.
            // Use the app's startup size when no normal geometry was observed.
            self.normal = Some(NormalWindowGeometry {
                inner_position_pixels: None,
                outer_position_pixels: None,
                inner_size_points: egui::vec2(990., 700.),
            });
        }
        let normal = self.normal.as_ref()?;
        let pos = |point: Option<egui::Pos2>| match point {
            Some(point) => format!("Some((x:{:?},y:{:?}))", point.x, point.y),
            None => "None".to_owned(),
        };
        Some(format!(
            "(inner_position_pixels:{},outer_position_pixels:{},fullscreen:{},maximized:{},inner_size_points:Some((x:{:?},y:{:?})))",
            pos(normal.inner_position_pixels),
            pos(normal.outer_position_pixels),
            self.fullscreen,
            self.maximized,
            normal.inner_size_points.x,
            normal.inner_size_points.y,
        ))
    }

    fn request_restore(&mut self) {
        self.pending_restore = self.normal.clone().or_else(|| {
            self.seen_restricted.then(|| NormalWindowGeometry {
                inner_position_pixels: None,
                outer_position_pixels: None,
                inner_size_points: egui::vec2(990., 700.),
            })
        });
    }

    fn restore(&mut self, encoded: &str) {
        let Some(value) = serde_json::from_str::<serde_json::Value>(encoded).ok() else {
            return;
        };
        let position = |key: &str| -> Option<Option<egui::Pos2>> {
            match &value[key] {
                serde_json::Value::Array(coords) if coords.len() == 2 => Some(Some(egui::pos2(
                    coords[0].as_f64()? as f32,
                    coords[1].as_f64()? as f32,
                ))),
                serde_json::Value::Null => Some(None),
                _ => None,
            }
        };
        if let (Some(size), Some(inner_position_pixels), Some(outer_position_pixels)) = (
            value["size"].as_array(),
            position("inner"),
            position("outer"),
        ) && size.len() == 2
        {
            if let (Some(width), Some(height)) = (size[0].as_f64(), size[1].as_f64()) {
                self.normal = Some(NormalWindowGeometry {
                    inner_position_pixels,
                    outer_position_pixels,
                    inner_size_points: egui::vec2(width as f32, height as f32),
                });
            }
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let Some(window) = self.serialized() else {
            return;
        };
        let normal = self
            .normal
            .as_ref()
            .expect("serialized geometry has normal size");
        let point = |point: Option<egui::Pos2>| match point {
            Some(point) => serde_json::json!([point.x, point.y]),
            None => serde_json::Value::Null,
        };
        let saved = serde_json::json!({
            "inner": point(normal.inner_position_pixels),
            "outer": point(normal.outer_position_pixels),
            "size": [normal.inner_size_points.x, normal.inner_size_points.y],
        });
        storage.set_string("window", window);
        storage.set_string("window_normal", saved.to_string());
    }

    fn observe_frame(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let Some(window) = frame.winit_window() else {
            return;
        };
        let maximized = window.is_maximized();
        let fullscreen = window.fullscreen().is_some();
        let minimized = window.is_minimized().unwrap_or(false);
        let normal = (!maximized && !fullscreen && !minimized).then(|| {
            let scale = ctx.zoom_factor() as f64 * window.scale_factor();
            let size = window.inner_size().to_logical::<f32>(scale);
            NormalWindowGeometry {
                inner_position_pixels: window
                    .inner_position()
                    .ok()
                    .map(|p| egui::pos2(p.x as f32, p.y as f32)),
                outer_position_pixels: window
                    .outer_position()
                    .ok()
                    .map(|p| egui::pos2(p.x as f32, p.y as f32)),
                inner_size_points: egui::vec2(size.width, size.height),
            }
        });
        if let Some(wait) = self.observe(maximized, fullscreen, normal, std::time::Instant::now()) {
            ctx.request_repaint_after(wait);
        }
        if let Some(target) = self.pending_restore.clone() {
            if maximized || fullscreen {
                ctx.request_repaint_after(std::time::Duration::from_millis(30));
            } else {
                if let Some(position) = target.outer_position_pixels {
                    let pixels_per_point = ctx.pixels_per_point();
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                        position.x / pixels_per_point,
                        position.y / pixels_per_point,
                    )));
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(target.inner_size_points));
                self.pending_restore = None;
            }
        }
    }
}

struct YoungApp {
    icons: Navigation,
    logo: egui::TextureHandle,
    api: Api,
    nav: Nav,
    page: Page,
    providers: Providers,
    settings: Settings,

    editor: Editor,
    assistant: Assistant,
    chatbox: chatbox::Chatbox,
    password: String,
    login_epoch: u64,
    #[cfg(not(target_arch = "wasm32"))]
    launch_presented: bool,
    #[cfg(not(target_arch = "wasm32"))]
    shutdown: Option<std::sync::Arc<DesktopShutdown>>,
    #[cfg(not(target_arch = "wasm32"))]
    desktop_control: Option<std::sync::Arc<std::sync::atomic::AtomicU8>>,
    #[cfg(all(
        not(target_arch = "wasm32"),
        any(target_os = "macos", target_os = "windows")
    ))]
    tray: Option<tray::Tray>,
    #[cfg(target_os = "macos")]
    titlebar_clicks: TitlebarClicks,
    #[cfg(target_os = "macos")]
    window_geometry: WindowGeometryPersistence,
}
fn navigation_icons() -> Navigation {
    [
        (Nav::General, &shadcn_egui::icons::lucide::SETTINGS),
        (Nav::Providers, &shadcn_egui::icons::lucide::DATABASE),
        (Nav::Runtime, &shadcn_egui::icons::lucide::TIMER),
        (Nav::External, &shadcn_egui::icons::lucide::PLUG),
        (Nav::Sync, &shadcn_egui::icons::lucide::CLOUD),
        (Nav::Activity, &shadcn_egui::icons::lucide::SCROLL_TEXT),
        (Nav::Assistant, &shadcn_egui::icons::lucide::SPARKLES),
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
        let mut app = Self::with_api(Api::new(cc.egui_ctx.clone(), origin, token, launch));
        #[cfg(target_os = "macos")]
        if let Some(storage) = cc.storage
            && let Some(saved) = storage.get_string("window_normal")
        {
            app.window_geometry.restore(&saved);
        }
        app
    }

    fn with_api(api: Api) -> Self {
        let mut providers = Providers::default();
        providers.restore_media_filters(api.context());
        Self {
            logo: sidebar_logo(api.context()),
            icons: navigation_icons(),
            api,
            nav: Nav::Providers,
            page: Page::Providers,
            providers,
            settings: Settings::default(),
            editor: Editor::default(),
            assistant: Assistant::default(),
            chatbox: chatbox::Chatbox::default(),
            password: String::new(),
            login_epoch: 0,
            #[cfg(not(target_arch = "wasm32"))]
            launch_presented: false,
            #[cfg(not(target_arch = "wasm32"))]
            shutdown: None,
            #[cfg(not(target_arch = "wasm32"))]
            desktop_control: None,
            #[cfg(all(
                not(target_arch = "wasm32"),
                any(target_os = "macos", target_os = "windows")
            ))]
            tray: None,
            #[cfg(target_os = "macos")]
            titlebar_clicks: TitlebarClicks::default(),
            #[cfg(target_os = "macos")]
            window_geometry: WindowGeometryPersistence::default(),
        }
    }
    fn login(&mut self, root: &mut egui::Ui) {
        let en = self.api.english();
        egui::CentralPanel::default().show_inside(root, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(((ui.available_height() - 48.) * 0.5).max(0.));
                let invalid = matches!(self.api.message, Some((true, _)));
                let width = ui.available_width().min(320.);
                ui.allocate_ui_with_layout(
                    Vec2::new(width, 36.),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let r = kit::text_field(
                            ui,
                            "login-admin-key",
                            &mut self.password,
                            width - kit::BUTTON_HEIGHT - ui.spacing().item_spacing.x,
                            !self.api.busy,
                            "",
                            invalid,
                            true,
                        );
                        r.ctx.accesskit_node_builder(r.id, |node| {
                            node.set_label(if en { "Password" } else { "密码" });
                        });
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let enabled = !self.api.busy && !self.password.is_empty();
                        let submit = kit::login_submit(ui, en, enabled, self.api.busy);
                        if enabled && (submit.clicked() || enter) {
                            self.api.login(std::mem::take(&mut self.password));
                        }
                    },
                );
                if invalid {
                    kit::error_text(
                        ui,
                        if en {
                            "Unable to verify."
                        } else {
                            "验证失败。"
                        },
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
            self.api.clear_notice();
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
                self.api.dispatch_no_reply(
                    Some("service"),
                    if enabled {
                        "service.autostart_disable"
                    } else {
                        "service.autostart_enable"
                    },
                    serde_json::json!({}),
                );
            }
            "service-start" => {
                self.api
                    .dispatch_no_reply(None, "service.start", serde_json::json!({}));
            }
            "service-stop" => {
                self.api
                    .dispatch_no_reply(None, "service.stop", serde_json::json!({}));
            }
            "service-restart" => {
                self.api
                    .dispatch_no_reply(None, "service.restart", serde_json::json!({}));
            }
            "service-reload" => {
                self.api
                    .dispatch_no_reply(None, "service.reload", serde_json::json!({}));
            }
            "service-health" => {
                self.api
                    .dispatch_no_reply(None, "service.health", serde_json::json!({}));
            }
            "show-version" => {
                self.api
                    .attention(format!("Mothaw {}", env!("CARGO_PKG_VERSION")));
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
            self.api.clear_notice();
        }
        ctx.request_repaint();
    }
    fn navigate(&mut self, nav: Nav) {
        if self.nav != nav {
            self.nav = nav;
            self.page = nav.initial_page();
            self.api.clear_notice();
        }
    }

    fn navigation_item(
        &mut self,
        ui: &mut egui::Ui,
        nav: Nav,
        icon: &shadcn_egui::Icon,
        size: Vec2,
        label: kit::NavLabel,
    ) -> bool {
        let en = self.api.english();
        let waiting = nav == Nav::Assistant && self.chatbox.has_proposal();
        let selected = self.nav == nav || (nav == Nav::More && !self.nav.is_primary_mobile());
        let response = kit::navigation_item(ui, size, icon, nav.title(en), selected, label);
        if waiting {
            ui.painter().circle_filled(
                response.rect.right_top() + egui::vec2(-8., 8.),
                3.,
                ui.tokens().primary,
            );
            ui.ctx().accesskit_node_builder(response.id, |node| {
                node.set_description(if en {
                    "Route change pending"
                } else {
                    "有待确认的线路更改"
                });
            });
        }
        let clicked = response.clicked();
        if clicked {
            self.navigate(nav);
        }
        clicked
    }

    fn mobile_navigation(&mut self, root: &mut egui::Ui, english: bool) {
        use shadcn_egui::icons::lucide;
        let items = [
            (
                Nav::Providers,
                &lucide::DATABASE,
                if english { "Models" } else { "模型" },
            ),
            (
                Nav::Activity,
                &lucide::SCROLL_TEXT,
                if english {
                    "Activity"
                } else {
                    "任务与日志"
                },
            ),
            (
                Nav::Assistant,
                &lucide::SPARKLES,
                Nav::Assistant.title(english),
            ),
            (Nav::More, &lucide::ELLIPSIS, Nav::More.title(english)),
        ];
        egui::Panel::bottom("mobile-navigation")
            .exact_size(54.)
            .show_separator_line(true)
            .frame(
                egui::Frame::NONE
                    .fill(root.tokens().sidebar)
                    .inner_margin(egui::Margin::symmetric(4, 3)),
            )
            .show_inside(root, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.;
                    let size = Vec2::new(ui.available_width() / items.len() as f32, 48.);
                    for (nav, icon, caption) in items {
                        self.navigation_item(ui, nav, icon, size, kit::NavLabel::Bottom(caption));
                    }
                });
            });
        if root.ctx().content_rect().height() < 400. && self.nav != Nav::More {
            return;
        }
        let sign_out = if english { "Sign out" } else { "退出登录" };
        let target = mobile::TARGET;
        egui::Panel::top("mobile-header")
            .exact_size(target + 8.)
            .show_separator_line(true)
            .frame(
                egui::Frame::NONE
                    .fill(root.tokens().sidebar)
                    .inner_margin(egui::Margin::symmetric(8, 4)),
            )
            .show_inside(root, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.;
                    ui.add_space(4.);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if kit::touch_tool(ui, &lucide::LOG_OUT, sign_out, true).clicked() {
                            self.api.logout();
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(self.nav.title(english)).size(16.).semibold(),
                                )
                                .truncate(),
                            );
                        });
                    });
                });
            });
    }

    fn app(&mut self, root: &mut egui::Ui) {
        let context = root.ctx().clone();
        let ctx = &context;
        let english = self.api.english();
        let tokens = ctx.tokens();
        let chrome = tokens.background;
        let sidebar = if ctx.content_rect().width() < 860. {
            52.
        } else if english {
            200.
        } else {
            168.
        };
        // macOS uses a full-size content view with a transparent native title
        // bar, as Young Router 1 does.  Keep the traffic lights in the native
        // position and reserve the same 32 pt inset plus 38 pt header row.
        let titlebar_height = if cfg!(target_os = "macos") { 70. } else { 36. };
        mobile::set_web(ctx, self.api.is_web());
        let compact = mobile::active(ctx);
        if !compact && self.nav == Nav::More {
            self.navigate(Nav::General);
        }
        let page_title = self.nav.title(english);
        let previous_nav = self.nav;
        if compact {
            self.mobile_navigation(root, english);
        } else {
            egui::Panel::top("application-titlebar")
                .exact_size(titlebar_height)
                .show_separator_line(false)
                .frame(egui::Frame::NONE.fill(chrome))
                .show_inside(root, |ui| {
                    let bar = ui.max_rect();
                    #[cfg(target_os = "macos")]
                    {
                        let titlebar = ui.interact(
                            bar,
                            ui.id().with("window-zoom"),
                            egui::Sense::click_and_drag(),
                        );
                        if titlebar.drag_started() {
                            self.titlebar_clicks.last = None;
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                        if ctx.input(|input| input.pointer.any_click()) && !titlebar.clicked() {
                            self.titlebar_clicks.last = None;
                        }
                        if titlebar.clicked()
                            && self.titlebar_clicks.record(
                                ctx.input(|input| input.time),
                                titlebar.interact_pointer_pos().unwrap_or(bar.center()),
                                ctx.options(|options| options.input_options.max_double_click_delay),
                                ctx.options(|options| options.input_options.max_click_dist),
                            )
                        {
                            let maximized = self.window_geometry.maximized;
                            if maximized {
                                self.window_geometry.request_restore();
                            }
                            toggle_window_zoom(ctx, Some(maximized));
                        }
                    }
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
                            ui.add_space(if sidebar > 52. { 18. } else { 14. });
                            ui.add(egui::Image::new((self.logo.id(), Vec2::splat(24.))));
                            if sidebar > 52. {
                                ui.label(
                                    RichText::new(if english { "Mothaw" } else { "模畅" })
                                        .size(PAGE_TITLE_FONT_SIZE)
                                        .semibold(),
                                );
                            }
                            ui.add_space(
                                (sidebar + f32::from(kit::PAGE_GUTTER)
                                    - ui.next_widget_position().x)
                                    .max(0.),
                            );
                            ui.label(RichText::new(page_title).size(19.).semibold());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(f32::from(kit::PAGE_GUTTER));
                                },
                            );
                        },
                    );
                });
            egui::Panel::left("navigation")
                .exact_size(sidebar)
                .resizable(false)
                .show_separator_line(true)
                .frame(
                    egui::Frame::NONE
                        .fill(tokens.sidebar)
                        .inner_margin(egui::Margin::same(10)),
                )
                .show_inside(root, |ui| {
                    let gap = 4.;
                    ui.spacing_mut().item_spacing.y = gap;
                    let reserve = if self.api.is_web() {
                        kit::TOOL_SIZE + gap
                    } else {
                        0.
                    };
                    let height = (ui.available_height() - reserve).max(0.);
                    let row = ((height + gap) / self.icons.len() as f32 - gap)
                        .floor()
                        .clamp(28., 38.);
                    scroll::PersistentVertical::new()
                        .id_salt("navigation-items")
                        .min_scrolled_height(0.)
                        .max_height(height)
                        .show(ui, |ui| {
                            for (nav, icon) in self.icons {
                                self.navigation_item(
                                    ui,
                                    nav,
                                    icon,
                                    Vec2::new(ui.available_width(), row),
                                    if sidebar > 52. {
                                        kit::NavLabel::Full
                                    } else {
                                        kit::NavLabel::Icon
                                    },
                                );
                            }
                        });
                    if self.api.is_web() {
                        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                            if logout_button(ui, english).clicked() {
                                self.api.logout()
                            }
                        });
                    }
                });
        }
        self.chatbox.poll(&mut self.api, self.nav == Nav::Assistant);
        if self.nav != Nav::Providers {
            self.providers.conceal_keys(&mut self.api);
        }
        if self.nav != previous_nav {
            // The title and earlier navigation items were painted before the click.
            ctx.request_discard("update navigation title and selection");
            if ctx.will_discard() {
                return;
            }
        }
        self.workspace(root);
        self.providers.show_auth_challenge(ctx, &mut self.api);
        if self.providers.take_open_provider() {
            self.page = Page::Providers;
        }
        if self.providers.take_open_routes() {
            self.page = Page::Routes;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.settings.take_hide_window_request() {
            Self::hide_main_window(ctx);
        }
    }

    fn workspace_feedback(&mut self, ui: &mut egui::Ui) {
        use shadcn_egui::components::alert::{Alert, AlertAction, AlertVariant};
        use shadcn_egui::icons::lucide;

        let Some((error, message)) = self.api.message.as_ref() else {
            return;
        };
        if !error && !self.api.notice_requires_attention {
            return;
        }
        let en = self.api.english();
        let content = ui.ctx().content_rect();
        let compact = mobile::active(ui.ctx());
        let width = (content.width() - if compact { 24. } else { 40. })
            .min(900.)
            .max(120.);
        let x = content.center().x - width * 0.5;
        let y = content.top() + if compact { 58. } else { 78. };
        let mut dismiss = false;
        egui::Area::new(ui.id().with("workspace-feedback"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(x, y))
            .movable(false)
            .constrain(false)
            .show(ui.ctx(), |ui| {
                ui.set_width(width);
                Alert::new()
                    .id_salt("workspace-feedback-alert")
                    .variant(if *error {
                        AlertVariant::Destructive
                    } else {
                        AlertVariant::Default
                    })
                    .icon(if *error {
                        lucide::CIRCLE_ALERT
                    } else {
                        lucide::INFO
                    })
                    .show(ui, |ui| {
                        let height = (content.height() * 0.3_f32).clamp(80., 200.);
                        crate::scroll::PersistentVertical::new()
                            .id_salt("feedback-detail")
                            .max_height(height)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.add(egui::Label::new(message).wrap());
                            });
                        AlertAction::new().show(ui, |ui| {
                            dismiss = kit::tool_button(
                                ui,
                                &lucide::X,
                                if en { "Dismiss alert" } else { "关闭警示" },
                                true,
                            )
                            .clicked();
                        });
                    });
            });
        if dismiss {
            self.api.clear_message();
        }
    }

    fn provider_workspace(&mut self, ui: &mut egui::Ui, previous: Page) {
        let mut draw = |ui: &mut egui::Ui| {
            let routes = self
                .providers
                .provider_toolbar(ui, &self.api, previous == Page::Routes);
            self.page = if routes {
                Page::Routes
            } else {
                Page::Providers
            };
            self.providers.show(
                ui,
                &mut self.api,
                if routes { "routes" } else { "providers" },
            );
        };
        // Leave room for rows beneath the toolbars and the model key picker.
        // Scroll the full workbench when the keyboard or landscape reduces it.
        const MIN_WORKSPACE_HEIGHT: f32 = 360.;
        if mobile::active(ui.ctx()) && ui.available_height() < MIN_WORKSPACE_HEIGHT {
            crate::scroll::PersistentVertical::new()
                .id_salt("compact-provider-workspace")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.allocate_ui(Vec2::new(ui.available_width(), MIN_WORKSPACE_HEIGHT), draw);
                });
        } else {
            draw(ui);
        }
    }

    fn workspace(&mut self, root: &mut egui::Ui) {
        let english = self.api.english();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(root.tokens().background))
            .show_inside(root, |ui| {
                if self.api.snapshot.is_null() {
                    if self.api.loading {
                        kit::empty_state(
                            ui,
                            if english {
                                "Loading configuration…"
                            } else {
                                "正在读取配置…"
                            },
                            true,
                        );
                    } else {
                        ui.vertical_centered(|ui| {
                            ui.add_space((ui.available_height() * 0.33).min(120.));
                            ui.label(
                                RichText::new(if english {
                                    "Could not load configuration"
                                } else {
                                    "无法读取配置"
                                })
                                .size(16.)
                                .semibold(),
                            );
                            ui.add_space(8.);
                            if kit::Button::secondary(if english { "Retry" } else { "重试" })
                                .icon(&shadcn_egui::icons::lucide::REFRESH_CW)
                                .show(ui)
                                .clicked()
                            {
                                self.api.clear_notice();
                                self.api.refresh();
                            }
                        });
                    }
                    return;
                }
                let previous = self.page;
                match self.nav {
                    Nav::More => {
                        kit::scroll_body(ui, "mobile-more", |ui| {
                            for (nav, icon) in self.icons {
                                if !nav.is_primary_mobile() {
                                    let size = Vec2::new(ui.available_width(), 52.);
                                    if self.navigation_item(
                                        ui,
                                        nav,
                                        icon,
                                        size,
                                        kit::NavLabel::Full,
                                    ) {
                                        ui.ctx().request_repaint();
                                    }
                                }
                            }
                        });
                    }
                    Nav::Assistant => self.chatbox.show(ui, &mut self.api),
                    Nav::General => {
                        crate::scroll::PersistentVertical::new()
                            .id_salt("general-settings")
                            .auto_shrink([false, false])
                            .show(ui, |ui| self.settings.general(ui, &mut self.api));
                    }
                    Nav::Runtime => self.settings.runtime(ui, &mut self.api),
                    Nav::Sync => {
                        let tabs = [
                            (Page::Data, if english { "Import" } else { "导入" }),
                            (Page::Export, if english { "Export" } else { "导出" }),
                            (Page::Webdav, if english { "Sync" } else { "同步" }),
                        ];
                        self.page = settings_tabs(ui, "sync-tabs", &tabs, &previous);
                        if self.page == Page::Webdav {
                            self.settings.webdav(ui, &mut self.api);
                        } else {
                            self.editor.data_management(
                                ui,
                                &mut self.api,
                                self.page == Page::Export,
                            );
                        }
                    }
                    Nav::External => {
                        let tabs = [
                            (Page::Codex, "Codex"),
                            (Page::Claude, "Claude"),
                            (Page::Antigravity, "Antigravity"),
                            (Page::Pi, "Pi"),
                            (Page::Dsh, "DSH"),
                            (Page::OpenCode, "OpenCode"),
                        ];
                        self.page = settings_tabs(ui, "external-tabs", &tabs, &previous);
                        let client = match self.page {
                            Page::Codex => "codex",
                            Page::Claude => "claude",
                            Page::Antigravity => "antigravity",
                            Page::Pi => "pi",
                            Page::Dsh => "dsh",
                            Page::OpenCode => "opencode",
                            _ => unreachable!(),
                        };
                        if !mobile::active(ui.ctx()) {
                            self.assistant.header(ui, &self.api, client);
                        }
                        crate::scroll::PersistentVertical::new()
                            .id_salt(("client-settings", client))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if mobile::active(ui.ctx()) {
                                    self.assistant.header(ui, &self.api, client);
                                }
                                let margin = egui::Margin {
                                    top: 0,
                                    ..kit::page_inset(ui.available_width())
                                };
                                egui::Frame::NONE.inner_margin(margin).show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    self.assistant.show(ui, &mut self.api, client)
                                });
                            });
                    }
                    Nav::Providers | Nav::Activity => {
                        let margin = egui::Margin {
                            bottom: 8,
                            ..kit::page_inset(ui.available_width())
                        };
                        egui::Frame::NONE.inner_margin(margin).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            if self.nav == Nav::Activity {
                                self.settings.logs(ui, &mut self.api);
                            } else {
                                self.provider_workspace(ui, previous);
                            }
                        });
                    }
                }
                if page_change_clears_message(previous, self.page) {
                    self.api.clear_notice();
                }
            });
        self.workspace_feedback(root);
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
mod line_tabs_tests {
    use super::{install_style, line_tabs};
    use eframe::egui::{self, Event, PointerButton, RawInput};
    use std::cell::Cell;

    /// The twelve runtime categories, in the order the page lists them.
    const LABELS: [&str; 12] = [
        "超时",
        "恢复与续写",
        "视觉回退",
        "模型上下文",
        "附件上下文",
        "路由与故障转移",
        "网页搜索",
        "MCP",
        "日志",
        "网络",
        "服务",
        "Our Free Model",
    ];

    #[test]
    fn line_tabs_wrap_and_select_on_any_line() {
        let ctx = egui::Context::default();
        install_style(&ctx);
        let selected = Cell::new(0usize);
        let frame = |events| {
            ctx.run(
                RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(742., 300.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut index = selected.get();
                        line_tabs(ui, &mut index, &LABELS);
                        selected.set(index);
                    });
                },
            )
        };
        let centers = |out: egui::FullOutput| {
            out.shapes
                .into_iter()
                .filter_map(|clipped| match clipped.shape {
                    egui::epaint::Shape::Text(text) => Some((
                        text.galley.text().to_owned(),
                        text.visual_bounding_rect().center(),
                    )),
                    _ => None,
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let click = |point: egui::Pos2| {
            vec![
                Event::PointerMoved(point),
                Event::PointerButton {
                    pos: point,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: point,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        // Every category is drawn, and the list continues on a second line.
        let drawn = centers(frame(vec![]));
        for label in LABELS {
            assert!(drawn.contains_key(label), "{label} is missing");
        }
        assert!(
            drawn["Our Free Model"].y > drawn["超时"].y,
            "the list did not wrap: {drawn:?}"
        );
        assert_eq!(selected.get(), 0);

        // A tab on the second line selects its own category.
        frame(click(drawn["Our Free Model"]));
        assert_eq!(selected.get(), 11);

        // And one on the first line selects its own.
        let drawn = centers(frame(vec![]));
        frame(click(drawn["路由与故障转移"]));
        assert_eq!(selected.get(), 5);

        let mut row_focus = None;
        frame_for_focus(&ctx, &selected, &mut row_focus, vec![]);
        let focus = row_focus.expect("wrapped tab focus ID");
        let ids = ctx
            .data(|data| data.get_temp::<Vec<egui::Id>>(focus))
            .unwrap();
        ctx.memory_mut(|memory| memory.request_focus(ids[5]));
        let key = |key, pressed| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame_for_focus(
            &ctx,
            &selected,
            &mut row_focus,
            vec![key(egui::Key::ArrowRight, true)],
        );
        assert_eq!(selected.get(), 6, "right moves across a wrapped line");
        assert_eq!(ctx.memory(|memory| memory.focused()), Some(ids[6]));
        frame_for_focus(
            &ctx,
            &selected,
            &mut row_focus,
            vec![key(egui::Key::End, true)],
        );
        assert_eq!(
            selected.get(),
            LABELS.len() - 1,
            "End reaches the last category"
        );
        assert_eq!(
            ctx.memory(|memory| memory.focused()),
            Some(ids[LABELS.len() - 1])
        );
        frame_for_focus(
            &ctx,
            &selected,
            &mut row_focus,
            vec![key(egui::Key::ArrowRight, true)],
        );
        assert_eq!(selected.get(), 0, "right wraps to the first category");
    }

    fn frame_for_focus(
        ctx: &egui::Context,
        selected: &Cell<usize>,
        row_focus: &mut Option<egui::Id>,
        events: Vec<Event>,
    ) {
        ctx.run_ui(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(742., 300.),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                *row_focus = Some(ui.id().with("wrapped-tabs-focus"));
                let mut index = selected.get();
                line_tabs(ui, &mut index, &LABELS);
                selected.set(index);
            },
        );
    }
}

#[cfg(test)]
mod status_navigation_tests {
    use super::*;

    fn feedback_anchor_positions(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
        ["Filter models", "Models", "sample-model"]
            .into_iter()
            .map(|label| {
                let pos = output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text() == label => Some(text.pos),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing layout anchor {label}"));
                (label.to_owned(), pos)
            })
            .collect()
    }

    fn provider_frame(app: &mut YoungApp, ctx: &egui::Context) -> egui::FullOutput {
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(990., 620.),
                )),
                ..Default::default()
            },
            |ui| app.app(ui),
        )
    }

    #[test]
    fn ordinary_feedback_reserves_no_space_and_errors_wrap_in_an_alert() {
        let ctx = egui::Context::default();
        install_style(&ctx);
        let mut app = YoungApp::with_api(Api::new(
            ctx.clone(),
            "http://ui-fixture.invalid".into(),
            None,
            None,
        ));
        app.api.snapshot = serde_json::json!({
            "language":"en",
            "revision":1,
            "domains":{"providers_models":{"providers":[{
                "id":"sample-provider",
                "display_name":"Sample provider",
                "enabled":true,
                "models":[{
                    "id":"sample-model-id",
                    "model_name":"sample-model",
                    "upstream_model":"sample-model",
                    "enabled":true
                }]
            }]}}
        })
        .into();
        let baseline = feedback_anchor_positions(&provider_frame(&mut app, &ctx));
        let message = "Could not save the configuration. The file changed externally. Reload the latest settings and retry.";
        app.api.error(message);
        let error_output = provider_frame(&mut app, &ctx);
        assert_eq!(feedback_anchor_positions(&error_output), baseline);
        let text = error_output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == message => Some(text),
                _ => None,
            })
            .expect("error is visible");
        assert!(!text.galley.elided);

        app.api.clear_message();
        let dismissed = feedback_anchor_positions(&provider_frame(&mut app, &ctx));
        assert_eq!(dismissed, baseline);
        app.api.attention("Restart the client to apply the change.");
        let attention = provider_frame(&mut app, &ctx);
        assert_eq!(feedback_anchor_positions(&attention), baseline);
        assert!(attention.shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Restart the client to apply the change.")
        }));
        app.api.notice("Changes saved.");
        assert!(!app.api.notice_requires_attention);
        let quiet = provider_frame(&mut app, &ctx);
        assert_eq!(feedback_anchor_positions(&quiet), baseline);
        assert!(!quiet.shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Changes saved.")
        }));
    }

    #[test]
    fn clean_pages_show_no_idle_or_running_status_in_both_languages() {
        let ctx = egui::Context::default();
        install_style(&ctx);
        let mut app = YoungApp::with_api(Api::new(
            ctx.clone(),
            "http://ui-fixture.invalid".into(),
            None,
            None,
        ));
        for english in [true, false] {
            app.api.snapshot = serde_json::json!({
                "language":if english {"en"} else {"zh-Hans"},
                "service":{"state":"running","port":12390},
                "domains":{"providers_models":{"providers":[]}}
            })
            .into();
            for width in [320., 375., 760., 990.] {
                let output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(width, 620.),
                        )),
                        ..Default::default()
                    },
                    |ui| app.app(ui),
                );
                for shape in output.shapes {
                    if let egui::Shape::Text(text) = shape.shape {
                        assert!(!matches!(
                            text.galley.text(),
                            "Ready"
                                | "就绪"
                                | "Running"
                                | "运行中"
                                | "Running (port 12390)"
                                | "运行中 (端口 12390)"
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn short_mobile_workspace_scrolls_to_provider_rows_without_moving_navigation() {
        let ctx = egui::Context::default();
        install_style(&ctx);
        let mut app = YoungApp::with_api(Api::new(
            ctx.clone(),
            "http://127.0.0.1:9".into(),
            None,
            None,
        ));
        app.nav = Nav::Providers;
        app.page = Page::Providers;
        let providers: Vec<_> = (0..8)
            .map(|index| {
                let name = if index == 0 {
                    "Alpha fixture".to_owned()
                } else {
                    format!("Provider {index}")
                };
                serde_json::json!({
                    "id":format!("provider-{index}"),
                    "display_name":name,
                    "enabled":true,
                    "models":[{"id":"model", "model_name":"Fixture chat", "upstream_model":"chat"}]
                })
            })
            .collect();
        app.api.snapshot = serde_json::json!({
            "language":"en", "revision":1,
            "domains":{"providers_models":{"providers":providers}}
        })
        .into();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320., 300.));
        let mut frame = |events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| app.app(ui),
            )
        };
        let visible_text = |output: &egui::FullOutput, label: &str| {
            output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        let rect = text.galley.rect.translate(text.pos.to_vec2());
                        clipped.clip_rect.contains_rect(rect).then_some(rect)
                    }
                    _ => None,
                })
        };
        let _ = frame(vec![]);
        let before = frame(vec![]);
        let nav = visible_text(&before, "Activity").expect("fixed bottom navigation");
        assert!(nav.top() > 246. && screen.contains_rect(nav));
        assert!(visible_text(&before, "Alpha fixture").is_some());
        assert!(visible_text(&before, "Provider 7").is_none());
        let _ = frame(vec![egui::Event::PointerMoved(egui::pos2(165., 220.))]);
        for _ in 0..3 {
            let _ = frame(vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0., -180.),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            }]);
        }
        let after = frame(vec![]);
        let reached = (1..8)
            .filter_map(|index| {
                let label = format!("Provider {index}");
                visible_text(&after, &label)
            })
            .collect::<Vec<_>>();
        assert!(!reached.is_empty(), "scroll reaches later providers");
        assert!(reached.iter().all(|row| row.bottom() < 246.));
        assert_eq!(visible_text(&after, "Activity"), Some(nav));
    }

    #[test]
    fn a_clean_main_page_has_no_manual_apply_or_review_action() {
        let ctx = egui::Context::default();
        install_style(&ctx);
        let mut app = YoungApp::with_api(Api::new(
            ctx.clone(),
            "http://ui-fixture.invalid".into(),
            None,
            None,
        ));
        app.api.loading = false;
        for english in [true, false] {
            app.api.snapshot = serde_json::json!({
                "language":if english {"en"} else {"zh-Hans"},
                "service":{"state":"stopped","port":12390},
                "drafts":{"providers_models":{"dirty":false,"validation":{"valid":true}}},
                "disk":{"providers_models":{"changed":false}},
                "domains":{"providers_models":{"providers":[]}}
            })
            .into();
            let out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(990., 620.),
                    )),
                    ..Default::default()
                },
                |ui| app.app(ui),
            );
            for shape in out.shapes {
                if let egui::Shape::Text(text) = shape.shape {
                    assert!(!matches!(
                        text.galley.text(),
                        "Apply changes"
                            | "应用暂存更改"
                            | "Review changes"
                            | "检查待处理更改"
                            | "Apply pending changes"
                            | "应用待处理更改"
                    ));
                }
            }
            assert!(!app.api.committing, "rendering never applies a draft");
        }
    }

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
        #[cfg(all(target_os = "macos", not(test)))]
        self.window_geometry.observe_frame(ctx, _frame);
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

    #[cfg(target_os = "macos")]
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.window_geometry.save(storage);
    }

    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let owned_ctx = root_ui.ctx().clone();
        let ctx = &owned_ctx;
        let previous_children = begin_child_viewport_frame(ctx);
        self.api.poll();
        crate::form::set_language(ctx, self.api.english());
        self.assistant.poll_claude_api(&mut self.api);
        #[cfg(all(
            not(target_arch = "wasm32"),
            any(target_os = "macos", target_os = "windows")
        ))]
        self.tray_action(ctx);
        if self.api.epoch != self.login_epoch {
            self.login_epoch = self.api.epoch;
            self.providers = Providers::default();
            self.providers.restore_media_filters(ctx);
            self.editor = Editor::default();
            self.assistant = Assistant::default();
            self.settings = Settings::default();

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
            self.chatbox.poll(&mut self.api, false);
            self.login(root_ui)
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
                    // Keep keyboard, text and IME events so the main window
                    // stays typeable while a child dialog is open; only the
                    // pointer and wheel belong to the child viewport.
                    input.events.retain(|event| {
                        !matches!(
                            event,
                            egui::Event::PointerMoved(_)
                                | egui::Event::PointerButton { .. }
                                | egui::Event::PointerGone
                                | egui::Event::MouseWheel { .. }
                        )
                    });
                    input.pointer = egui::PointerState::default();
                    input.smooth_scroll_delta = Vec2::ZERO;
                });
            }
            self.app(root_ui);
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
fn install_style(ctx: &egui::Context, #[cfg(target_arch = "wasm32")] sc_font: Vec<u8>) {
    let mut fonts = egui::FontDefinitions::default();
    let semibold_family = egui::FontFamily::Name(SEMIBOLD_FAMILY.into());
    let medium_family = egui::FontFamily::Name(MEDIUM_FAMILY.into());
    let bold_family = egui::FontFamily::Name(BOLD_FAMILY.into());
    #[cfg(target_os = "macos")]
    {
        let system_fonts = macos_system_fonts();
        if let Some(data) = system_fonts.sans_regular.as_deref() {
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
        if let Some(data) = system_fonts.sans_semibold.as_deref() {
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
        if let Some(data) = system_fonts.sans_medium.as_deref() {
            install_host_font_data(
                &mut fonts,
                "macos-medium-latin",
                data,
                &[medium_family.clone()],
                true,
            );
        }
        if let Some(data) = system_fonts.sans_bold.as_deref() {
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
        if let Some(data) = system_fonts.mono_regular.as_deref() {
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
        #[cfg(target_arch = "wasm32")]
        let data = egui::FontData::from_owned(sc_font);
        #[cfg(not(target_arch = "wasm32"))]
        let data = egui::FontData::from_static(include_bytes!("../assets/NotoSansSC.ttf"));
        fonts.font_data.insert("noto-sans-sc".into(), data.into());
        for family in [
            egui::FontFamily::Proportional,
            egui::FontFamily::Monospace,
            semibold_family.clone(),
            medium_family.clone(),
            bold_family.clone(),
        ] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("noto-sans-sc".into());
        }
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
    // The app's hand-painted text is 13 pt; bring the shadcn type scale's
    // body size to the same 13 pt so a shadcn Button and a painted label
    // beside it share one baseline and one size.
    let mut theme = shadcn_egui::Preset::default().theme();
    // Native child passes age egui's frame cache between parent paints. Avoid
    // rebuilding the selected tab's expensive clipped shadow mesh each time.
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::sync::Arc::make_mut(&mut theme.style)
            .tabs_trigger
            .shadow = Default::default();
    }
    theme.metrics.text_sm = 13.0;
    theme.metrics.text_xs = 12.0;
    crate::form::install_theme(&mut theme);
    theme = theme.variant(
        kit::SEARCH_INPUT,
        shadcn_egui::components::input::InputVariant::Default,
        |recipes, _| {
            recipes.input.pad_left.set(28.);
            recipes.input.pad_right.set(28.);
        },
    );
    theme = theme.variant(
        kit::COMPACT_SEARCH_INPUT,
        shadcn_egui::components::input::InputVariant::Default,
        |recipes, _| {
            recipes.input.height.set(mobile::TARGET);
            recipes.input.pad_left.set(28.);
            recipes.input.pad_right.set(mobile::TARGET);
        },
    );
    // The page-size picker shares the pager navigation buttons’ height.
    theme = theme.size(
        PAGER_SELECT_SIZE,
        shadcn_egui::components::select::SelectSize::Sm,
        |recipes, _| {
            recipes.select_trigger.height.set(24.0);
            recipes.select_trigger.pad_top.set(4.0);
            recipes.select_trigger.pad_bottom.set(4.0);
        },
    );
    theme.apply_with_fonts(ctx, fonts);
    crate::theme::invalidate_tokens_cache(ctx);
    let tokens = ctx.tokens();
    // Keep the original layout metrics and persistent AppKit scroll capsules
    // on top of the shadcn palette and component recipes.
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        ctx.style_mut_of(theme, |style| {
            style.spacing.item_spacing = Vec2::new(6., 4.);
            style.spacing.button_padding = Vec2::new(8., 2.);
            style.spacing.interact_size.y = 21.;
            // Different tabs intentionally reuse the same bounds with independent
            // scroll and resize IDs. egui 0.34 outlines those changes in red.
            #[cfg(debug_assertions)]
            {
                style.debug.warn_if_rect_changes_id = false;
            }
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
            // The remaining hand-painted controls and the native scroll
            // capsule still derive their state ink and 3 pt radius from egui's
            // widget visuals (the 6 pt capsule is a full pill at 3 pt).
            // shadcn components use the theme recipes instead.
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
            style.visuals.hyperlink_color = tokens.primary;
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
    #[cfg(target_os = "macos")]
    let Some(bytes) = macos_host_font_bytes(path) else {
        return false;
    };
    #[cfg(target_os = "windows")]
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    #[cfg(target_os = "macos")]
    let mut data = egui::FontData::from_static(bytes);
    #[cfg(target_os = "windows")]
    let mut data = egui::FontData::from_owned(bytes);
    data.index = index;
    install_font_data(fonts, name, data, families, first);
    true
}

#[cfg(target_os = "macos")]
fn install_host_font_data(
    fonts: &mut egui::FontDefinitions,
    name: &str,
    bytes: &'static [u8],
    families: &[egui::FontFamily],
    first: bool,
) {
    install_font_data(
        fonts,
        name,
        egui::FontData::from_static(bytes),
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
fn macos_host_font_bytes(path: &str) -> Option<&'static [u8]> {
    static FILES: std::sync::OnceLock<std::collections::BTreeMap<String, memmap2::Mmap>> =
        std::sync::OnceLock::new();
    let files = FILES.get_or_init(|| {
        let mut paths = vec![
            "/System/Library/Fonts/SFNS.ttf".to_owned(),
            "/System/Library/Fonts/SFNSMono.ttf".to_owned(),
            "/System/Library/Fonts/HelveticaNeue.ttc".to_owned(),
            "/System/Library/Fonts/Hiragino Sans GB.ttc".to_owned(),
        ];
        paths.extend(macos_pingfang_font_path());
        paths
            .into_iter()
            .filter_map(|path| {
                let file = std::fs::File::open(&path).ok()?;
                // System font files are not modified in place. Keep one read-only
                // mapping so every face and renderer shares the same backing bytes.
                let bytes = unsafe { memmap2::Mmap::map(&file) }.ok()?;
                Some((path, bytes))
            })
            .collect()
    });
    files.get(path).map(|bytes| &bytes[..])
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

#[cfg(all(test, target_os = "macos"))]
#[test]
fn macos_fonts_share_borrowed_data_and_exclude_noto() {
    let context = egui::Context::default();
    install_style(&context);
    let _ = context.run(Default::default(), |_| {});
    let definitions = context.fonts(|fonts| fonts.definitions().clone());
    assert!(
        definitions
            .font_data
            .keys()
            .all(|name| !name.contains("noto"))
    );
    let cjk = &definitions.font_data["macos-cjk"];
    for name in ["macos-cjk-medium", "macos-cjk-semibold", "macos-cjk-bold"] {
        let face = &definitions.font_data[name];
        assert!(matches!(face.font, std::borrow::Cow::Borrowed(_)));
        assert_eq!(face.font.as_ptr(), cjk.font.as_ptr());
    }
    for (name, data) in &definitions.font_data {
        if name.starts_with("macos-") {
            assert!(matches!(data.font, std::borrow::Cow::Borrowed(_)), "{name}");
        }
    }
}

#[test]
fn install_style_applies_the_same_light_palette_to_shadcn_and_painted_controls() {
    let ctx = egui::Context::default();
    install_style(&ctx);
    let light = shadcn_egui::Preset::default().theme().light;
    assert_eq!(*shadcn_egui::Theme::current(&ctx).palette(), light);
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
    for (name, neutral) in [
        ("sidebar", tokens.sidebar),
        ("active row", tokens.menu_active()),
        ("primary", light.primary),
        ("foreground", light.foreground),
        ("secondary", light.secondary),
        ("muted", light.muted),
        ("accent", light.accent),
        ("border", light.border),
        ("input", light.input),
        ("ring", light.ring),
    ] {
        assert_eq!(neutral.r(), neutral.g(), "{name} is neutral");
        assert_eq!(neutral.g(), neutral.b(), "{name} is neutral");
    }
    assert_ne!(tokens.sidebar, tokens.background);
    assert_eq!(tokens.selection_fill(), tokens.menu_active());
    assert_eq!(tokens.menu_hover(), light.accent);
    assert_eq!(tokens.menu_ink(true), light.accent_foreground);
    assert_ne!(tokens.menu_active(), light.primary);
    assert_eq!(light.primary, shadcn_egui::Palette::light().primary);
    assert!(
        tokens.menu_active().r() > 200,
        "active rows use a light selection tint"
    );
    assert!(
        tokens.menu_active().r() < tokens.control_hover().r()
            && tokens.control_hover().r() < tokens.control().r(),
        "selected rows, hovered controls, and resting controls need distinct neutral tiers"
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
fn titlebar_zoom_toggles_the_native_window_maximized_state() {
    let ctx = egui::Context::default();
    for maximized in [false, true] {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(960., 660.),
            )),
            ..Default::default()
        };
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .maximized = Some(maximized);
        let output = ctx.run(input, |ctx| toggle_window_zoom(ctx, None));
        assert!(
            output.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .contains(&egui::ViewportCommand::Maximized(!maximized))
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn consecutive_titlebar_double_clicks_each_toggle_window_zoom() {
    let mut clicks = TitlebarClicks::default();
    let pos = egui::pos2(400., 20.);

    assert!(!clicks.record(1.0, pos, 0.3, 6.));
    assert!(clicks.record(1.12, pos, 0.3, 6.));
    assert!(!clicks.record(1.24, pos, 0.3, 6.));
    assert!(clicks.record(1.36, pos, 0.3, 6.));

    assert!(!clicks.record(2.0, pos, 0.3, 6.));
    assert!(!clicks.record(2.5, pos, 0.3, 6.));
    assert!(!clicks.record(2.6, egui::pos2(410., 20.), 0.3, 6.));
    assert!(clicks.record(2.68, egui::pos2(412., 20.), 0.3, 6.));
}

#[cfg(all(target_os = "macos", test))]
fn normal_window_geometry(width: f32, height: f32) -> NormalWindowGeometry {
    NormalWindowGeometry {
        inner_position_pixels: Some(egui::pos2(0., 68.)),
        outer_position_pixels: Some(egui::pos2(0., 68.)),
        inner_size_points: egui::vec2(width, height),
    }
}

#[cfg(target_os = "macos")]
#[test]
fn maximized_window_geometry_keeps_the_last_normal_frame() {
    let mut geometry = WindowGeometryPersistence::default();
    let normal = normal_window_geometry(1690., 988.);
    let now = std::time::Instant::now();

    assert_eq!(
        geometry.observe(false, false, Some(normal.clone()), now),
        None
    );
    assert_eq!(geometry.normal.as_ref(), Some(&normal));
    assert_eq!(geometry.observe(true, false, None, now), None);
    assert!(geometry.maximized);
    assert_eq!(geometry.normal.as_ref(), Some(&normal));

    let text = geometry.serialized().expect("saved window settings");
    assert_eq!(
        text,
        "(inner_position_pixels:Some((x:0.0,y:68.0)),outer_position_pixels:Some((x:0.0,y:68.0)),fullscreen:false,maximized:true,inner_size_points:Some((x:1690.0,y:988.0)))"
    );

    let resized = normal_window_geometry(1200., 800.);
    assert!(
        geometry
            .observe(false, false, Some(resized.clone()), now)
            .is_some()
    );
    assert_eq!(
        geometry.observe(
            false,
            false,
            Some(resized.clone()),
            now + std::time::Duration::from_millis(100)
        ),
        Some(std::time::Duration::from_millis(150))
    );
    assert_eq!(
        geometry.observe(
            false,
            false,
            Some(resized.clone()),
            now + std::time::Duration::from_millis(250)
        ),
        None
    );
    assert_eq!(geometry.normal.as_ref(), Some(&resized));
}

#[cfg(target_os = "macos")]
#[test]
fn window_geometry_persists_across_restart() {
    #[derive(Default)]
    struct Storage(std::collections::HashMap<String, String>);
    impl eframe::Storage for Storage {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.to_owned(), value);
        }
        fn flush(&mut self) {}
    }

    let normal = normal_window_geometry(1690., 988.);
    let mut geometry = WindowGeometryPersistence::default();
    geometry.observe(
        false,
        false,
        Some(normal.clone()),
        std::time::Instant::now(),
    );
    geometry.observe(true, false, None, std::time::Instant::now());
    let mut storage = Storage::default();
    geometry.save(&mut storage);

    assert!(storage.0["window"].contains("maximized:true"));
    assert!(storage.0["window"].contains("inner_size_points:Some((x:1690.0,y:988.0))"));
    let mut restored = WindowGeometryPersistence::default();
    restored.restore(&storage.0["window_normal"]);
    assert_eq!(restored.normal.as_ref(), Some(&normal));
}

#[cfg(target_os = "macos")]
#[test]
fn a_maximized_window_without_a_normal_frame_falls_back_to_the_startup_size() {
    let mut geometry = WindowGeometryPersistence::default();
    geometry.observe(true, false, None, std::time::Instant::now());
    geometry.request_restore();
    assert_eq!(
        geometry
            .pending_restore
            .as_ref()
            .map(|g| g.inner_size_points),
        Some(egui::vec2(990., 700.))
    );
    assert!(
        geometry
            .serialized()
            .unwrap()
            .contains("inner_size_points:Some((x:990.0,y:700.0))")
    );
}

#[test]
fn navigation_icons_use_the_bundled_lucide_outline_set() {
    let icons = navigation_icons();
    assert!(icons[5].0 == Nav::Activity && icons[6].0 == Nav::Assistant);
    assert_eq!(
        icons.map(|(_, icon)| icon.name),
        [
            "settings",
            "database",
            "timer",
            "plug",
            "cloud",
            "scroll-text",
            "sparkles",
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
    pub fn wake(&self) {
        if let Some(context) = self.context.get() {
            context.request_repaint();
        }
    }

    pub fn finish(&self) {
        self.finished
            .store(true, std::sync::atomic::Ordering::Release);
        self.wake();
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

    #[test]
    fn desktop_control_wakes_without_marking_the_core_finished() {
        let shutdown = DesktopShutdown::default();
        let ctx = shutdown.context.get_or_init(egui::Context::default);
        let (sender, receiver) = mpsc::channel();
        ctx.set_request_repaint_callback(move |request| {
            sender.send(request.viewport_id).unwrap();
        });
        shutdown.wake();
        assert_eq!(receiver.try_recv(), Ok(egui::ViewportId::ROOT));
        assert!(!shutdown.finished.load(Ordering::Acquire));
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn run_native(
    origin: String,
    token: String,
    shutdown: std::sync::Arc<DesktopShutdown>,
    desktop_control: std::sync::Arc<std::sync::atomic::AtomicU8>,
    #[cfg(target_os = "macos")] relay_host: RelayHost,
) -> eframe::Result {
    #[cfg(target_os = "macos")]
    deep_link::install();
    let viewport = egui::ViewportBuilder::default()
        .with_title("模畅")
        .with_visible(false)
        .with_transparent(true)
        .with_inner_size(if cfg!(target_os = "windows") {
            [960., 700.]
        } else if cfg!(target_os = "macos") {
            [990., 700.]
        } else {
            [990., 668.]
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
            install_style(&cc.egui_ctx);
            let mut app = YoungApp::new(cc, origin, Some(token), None);
            shutdown.context.get_or_init(|| cc.egui_ctx.clone());
            app.shutdown = Some(shutdown);
            app.desktop_control = Some(desktop_control);
            #[cfg(target_os = "macos")]
            {
                app.api.relay_host = Some(relay_host);
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            {
                app.tray = Some(
                    tray::Tray::new(&cc.egui_ctx, app.api.english())
                        .map_err(std::io::Error::other)?,
                );
            }
            Ok(Box::new(app))
        }),
    )
}

fn toggle_window_zoom(ctx: &egui::Context, native_maximized: Option<bool>) {
    let maximized = native_maximized
        .unwrap_or_else(|| ctx.input(|input| input.viewport().maximized.unwrap_or(false)));
    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn start(
    canvas: web_sys::HtmlCanvasElement,
    sc_font: Vec<u8>,
) -> Result<(), wasm_bindgen::JsValue> {
    let mut options = eframe::WebOptions::default();
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.instance_descriptor.backends =
            eframe::wgpu::Backends::BROWSER_WEBGPU | eframe::wgpu::Backends::GL;
    }
    eframe::WebRunner::new()
        .start(
            canvas,
            options,
            Box::new(move |cc| {
                mobile::detect_touch(&cc.egui_ctx);
                install_style(&cc.egui_ctx, sc_font);
                Ok(Box::new(YoungApp::new(cc, String::new(), None, None)))
            }),
        )
        .await
}
