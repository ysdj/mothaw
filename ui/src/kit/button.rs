//! Actions are not selections. Only this module maps an action to its shadcn
//! recipe. Primary commits the main change, secondary runs a command or
//! cancels, destructive discards data, and tools are named icon-only actions.
//! Menus open choices; links, rows, tabs, fields and switches are not actions.

use std::hash::Hash;

use eframe::egui::{self, Rect, Response, Sense, Ui, Vec2};
use shadcn_egui::components::shared::{
    ActivationKeys, RecipeBox, interaction_state, part_painter, pressable, shift,
};
use shadcn_egui::components::text::TextLook;
use shadcn_egui::icons::lucide;
use shadcn_egui::style::{Prop, Radius, Rung, State, pick};
use shadcn_egui::{Icon, Theme};

use super::tooltip;
use crate::theme::ThemeTokens;

pub(crate) const BUTTON_HEIGHT: f32 = crate::form::INPUT_HEIGHT;
pub(crate) const ANSWER_HEIGHT: f32 = 28.;
pub(crate) const TOOL_SIZE: f32 = 24.;
const PAD: f32 = 10.;
const GLYPH: f32 = 14.;
const GAP: f32 = 4.;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Role {
    Primary,
    Secondary,
    Destructive,
    Tool,
}

/// A menu trigger is a secondary command or a tool, never a form submit.
/// These distinctions are internal so callers cannot style a tool as a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Intent {
    Primary,
    Secondary,
    Destructive,
    Menu,
    InlineMenu,
    ToolMenu,
    Suggestion,
    Composer,
    Filter(bool),
    Help,
    Tool,
    Login,
}

impl Intent {
    fn role(self) -> Role {
        match self {
            Self::Primary | Self::Login | Self::Composer => Role::Primary,
            Self::Secondary | Self::Menu => Role::Secondary,
            Self::Destructive => Role::Destructive,
            Self::Tool
            | Self::Help
            | Self::Filter(_)
            | Self::InlineMenu
            | Self::ToolMenu
            | Self::Suggestion => Role::Tool,
        }
    }
}

fn button_font(ui: &Ui) -> egui::FontId {
    let theme = Theme::current(ui.ctx());
    let s = &theme.style;
    TextLook::resolve(ui, &[&s.button, &s.button_size_sm], State::NONE).font_id(ui.ctx())
}

/// Width for a plain action. Use measured text, not a character count:
/// proportional Latin, CJK and fallback fonts differ on every platform.
pub(crate) fn button_width(ui: &Ui, label: &str) -> f32 {
    let text = ui
        .painter()
        .layout_no_wrap(label.into(), button_font(ui), ui.tokens().foreground);
    (text.size().x + 2. * PAD).ceil().max(44.)
}

/// Keep a running action available for its owning component while excluding
/// sibling commands; callers still reject a second dispatch themselves.
pub(crate) fn busy_action_enabled(own_busy: bool, other_busy: bool) -> bool {
    own_busy || !other_busy
}

#[must_use]
pub(crate) struct Button<'a> {
    intent: Intent,
    label: &'a str,
    enabled: bool,
    busy: bool,
    reserve_busy_slot: bool,
    icon: Option<&'a Icon>,
    width: Option<f32>,
    height: Option<f32>,
}

impl<'a> Button<'a> {
    fn new(intent: Intent, label: &'a str) -> Self {
        debug_assert!(
            !label.trim().is_empty(),
            "a button needs an accessible name"
        );
        Self {
            intent,
            label,
            enabled: true,
            busy: false,
            reserve_busy_slot: false,
            icon: None,
            width: None,
            height: None,
        }
    }

    pub(crate) fn primary(label: &'a str) -> Self {
        Self::new(Intent::Primary, label)
    }

    pub(crate) fn secondary(label: &'a str) -> Self {
        Self::new(Intent::Secondary, label)
    }

    pub(crate) fn destructive(label: &'a str) -> Self {
        Self::new(Intent::Destructive, label)
    }

    pub(crate) fn menu_trigger(label: &'a str) -> Self {
        Self::new(Intent::Menu, label)
    }

    fn tool(name: &'a str, icon: &'a Icon) -> Self {
        Self::new(Intent::Tool, name).icon(icon)
    }

    pub(crate) fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Keep the outer width stable without painting a slot for an idle spinner.
    pub(crate) fn busy(mut self, busy: bool) -> Self {
        self.busy = busy;
        self.reserve_busy_slot = true;
        self
    }

    pub(crate) fn icon(mut self, icon: &'a Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    pub(crate) fn width(mut self, width: f32) -> Self {
        self.width = Some(width.max(0.));
        self
    }

    pub(crate) fn height(mut self, height: f32) -> Self {
        self.height = Some(height);
        self
    }

    fn opens_popup(&self) -> bool {
        self.has_chevron()
            || matches!(
                self.intent,
                Intent::ToolMenu | Intent::Filter(_) | Intent::Help
            )
    }

    fn has_chevron(&self) -> bool {
        matches!(self.intent, Intent::Menu | Intent::InlineMenu)
    }

    pub(crate) fn measured_width(&self, ui: &Ui) -> f32 {
        let slots = usize::from(self.icon.is_some() || self.reserve_busy_slot)
            + usize::from(self.has_chevron());
        button_width(ui, self.label) + slots as f32 * (GLYPH + GAP)
    }

    pub(crate) fn show(self, ui: &mut Ui) -> Response {
        let width = self.width.unwrap_or_else(|| self.measured_width(ui));
        let height = self.height.unwrap_or(BUTTON_HEIGHT);
        self.allocate(ui, Vec2::new(width, height))
    }

    /// Equal-width decision buttons use a single shared 28 pt geometry.
    pub(crate) fn answer(self, ui: &mut Ui, width: f32) -> Response {
        self.allocate(ui, Vec2::new(width.max(0.), ANSWER_HEIGHT))
    }

    /// Place an action in a fixed cell without advancing the parent cursor.
    pub(crate) fn at(self, ui: &mut Ui, slot: Rect, salt: impl Hash) -> Response {
        self.in_slot(ui, slot, salt, BUTTON_HEIGHT)
    }

    pub(crate) fn answer_at(self, ui: &mut Ui, slot: Rect, salt: impl Hash) -> Response {
        self.in_slot(ui, slot, salt, ANSWER_HEIGHT)
    }

    fn in_slot(self, ui: &mut Ui, slot: Rect, salt: impl Hash, height: f32) -> Response {
        let rect = Rect::from_center_size(slot.center(), Vec2::new(slot.width().max(0.), height));
        let id = ui.id().with(("action", self.intent, salt));
        self.paint(ui, rect, id)
    }

    fn allocate(self, ui: &mut Ui, size: Vec2) -> Response {
        let (id, space) = ui.allocate_space(size);
        let rect = ui.layout().align_size_within_rect(size, space);
        // A localized menu label can change with state without losing popup memory.
        let id = if self.opens_popup() {
            id.with("menu-trigger")
        } else {
            id.with((self.intent, self.label))
        };
        self.paint(ui, rect, id)
    }

    fn paint(self, ui: &mut Ui, rect: Rect, id: egui::Id) -> Response {
        let enabled = self.enabled && ui.is_enabled();
        let busy = self.busy;
        let has_icon = busy || self.icon.is_some();
        // Flow actions have already allocated their space. Fixed actions must never
        // advance the cursor. Register exactly one interactive node in either case.
        let mut response =
            ui.add_enabled(enabled, |ui: &mut Ui| ui.interact(rect, id, Sense::click()));
        pressable(&mut response, ActivationKeys::Button);
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, self.label)
        });
        let is_menu = self.opens_popup();
        let popup_open = is_menu
            && egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&response));
        if is_menu || busy {
            ui.ctx().accesskit_node_builder(id, |node| {
                if is_menu {
                    node.set_has_popup(egui::accesskit::HasPopup::Menu);
                    node.set_expanded(popup_open);
                }
                if busy {
                    node.set_busy();
                }
            });
        }
        if !ui.is_rect_visible(rect) {
            return response;
        }

        // Stock Button grows to fit its AtomRow; this bounded variant also fits
        // table cells, keeps a stable spinner slot and truncates long labels.
        let theme = Theme::current(ui.ctx());
        let style = &theme.style;
        let role = self.intent.role();
        let variant = match role {
            Role::Primary => &style.button_variant_default,
            Role::Secondary => &style.button_variant_secondary,
            Role::Destructive => &style.button_variant_destructive,
            Role::Tool => &style.button_variant_ghost,
        };
        let icon_only = matches!(
            self.intent,
            Intent::Tool | Intent::ToolMenu | Intent::Help | Intent::Filter(_)
        );
        let size_recipe = if icon_only {
            &style.button_size_icon_xs
        } else {
            &style.button_size_sm
        };
        static ROUND: std::sync::LazyLock<shadcn_egui::style::Recipe> =
            std::sync::LazyLock::new(|| shadcn_egui::style::Recipe {
                radius: Prop::fixed(Radius::Rung(Rung::Full)),
                ..Default::default()
            });
        let layers: &[_] = if self.intent == Intent::Composer {
            &[&*style.button, &**variant, &**size_recipe, &*ROUND]
        } else {
            &[&*style.button, &**variant, &**size_recipe]
        };
        let state = interaction_state(
            &theme,
            &response,
            State::NONE
                .with(State::DISABLED, !enabled)
                .with(State::ICON_START, has_icon)
                .with(State::ICON_END, self.has_chevron())
                .with(State::HAS_POPUP, is_menu)
                .with(State::EXPANDED, popup_open),
        );
        let painter = part_painter(ui, id, &[layers], state);
        let ink = pick(layers, |recipe| &recipe.text, state)
            .map_or(theme.palette().foreground, |paint| theme.paint(paint));
        let painted_rect = shift(
            rect,
            pick(layers, |recipe| &recipe.shift_x, state),
            pick(layers, |recipe| &recipe.shift_y, state),
        );
        RecipeBox::resolve(ui.ctx(), &theme, layers, state).paint(&painter, painted_rect);
        let center = painted_rect.center();
        let glyph = |pos, icon: &Icon| {
            shadcn_egui::components::icon::paint_icon(
                &painter,
                Rect::from_center_size(
                    pos,
                    Vec2::splat(if self.intent == Intent::Composer {
                        16.
                    } else {
                        GLYPH
                    }),
                ),
                icon,
                ink,
                theme.metrics.icon_stroke,
            )
        };
        let lead = |pos| {
            if busy {
                crate::spinner::paint(ui, pos, GLYPH, ink);
            } else if let Some(icon) = self.icon {
                glyph(pos, icon);
            }
        };
        match self.intent {
            Intent::Login | Intent::Composer => lead(center),
            Intent::Tool | Intent::ToolMenu | Intent::Help => {
                lead(center);
                tooltip(ui, &response, self.label);
            }
            Intent::Filter(active) => {
                glyph(
                    center,
                    if active {
                        &lucide::FILTER
                    } else {
                        &lucide::LIST_FILTER
                    },
                );
                tooltip(ui, &response, self.label);
                if active {
                    ui.painter().rect_stroke(
                        painted_rect,
                        super::radius(ui.ctx(), shadcn_egui::style::Rung::Md),
                        egui::Stroke::new(1_f32, ui.tokens().foreground),
                        egui::StrokeKind::Inside,
                    );
                }
            }
            _ => {
                let has_menu = self.has_chevron();
                let slots = usize::from(has_icon) + usize::from(has_menu);
                let extra = slots as f32 * (GLYPH + GAP);
                let inset = if self.intent == Intent::Suggestion {
                    2. * PAD
                } else {
                    12.
                };
                let text_room = (painted_rect.width() - inset - extra).max(0.);
                let mut job = egui::text::LayoutJob::simple_singleline(
                    self.label.into(),
                    button_font(ui),
                    ink,
                );
                job.wrap = egui::text::TextWrapping::truncate_at_width(text_room);
                let text = ui.painter().layout_job(job);
                let elided = text.elided || text.size().x > text_room;
                let content_width = text.size().x.min(text_room) + extra;
                let mut x = if self.intent == Intent::Suggestion {
                    painted_rect.left() + PAD
                } else {
                    center.x - content_width / 2.
                };
                if has_icon && painted_rect.width() >= extra {
                    lead(egui::pos2(x + GLYPH / 2., center.y));
                    x += GLYPH + GAP;
                }
                if has_menu && painted_rect.width() >= extra {
                    glyph(
                        egui::pos2(center.x + content_width / 2. - GLYPH / 2., center.y),
                        &lucide::CHEVRON_DOWN,
                    );
                }
                if text_room > 0. {
                    painter.with_clip_rect(painted_rect).galley(
                        egui::pos2(x, center.y - text.size().y / 2.),
                        text,
                        ink,
                    );
                }
                if elided && self.intent != Intent::InlineMenu {
                    tooltip(ui, &response, self.label);
                }
            }
        }
        if enabled {
            response.on_hover_cursor(egui::CursorIcon::PointingHand)
        } else {
            response
        }
    }
}

/// A 24 pt icon-only tool with a localized tooltip and accessible name.
pub(crate) fn tool_button(ui: &mut Ui, icon: &Icon, name: &str, enabled: bool) -> Response {
    busy_tool_button(ui, icon, name, enabled, false)
}

pub(crate) fn tool_menu(ui: &mut Ui, icon: &Icon, label: &str) -> Response {
    Button::new(Intent::ToolMenu, label)
        .icon(icon)
        .allocate(ui, Vec2::splat(TOOL_SIZE))
}

pub(crate) fn touch_tool(ui: &mut Ui, icon: &Icon, label: &str, enabled: bool) -> Response {
    Button::tool(label, icon)
        .enabled(enabled)
        .allocate(ui, Vec2::splat(crate::mobile::TARGET))
}

pub(crate) fn inline_menu(ui: &mut Ui, value: &str, max_width: f32, enabled: bool) -> Response {
    let button = Button::new(Intent::InlineMenu, value).enabled(enabled);
    let width = button
        .measured_width(ui)
        .min(max_width)
        .min(ui.available_width());
    if crate::mobile::active(ui.ctx()) {
        button.width(width).height(crate::mobile::TARGET).show(ui)
    } else {
        button.answer(ui, width)
    }
}

pub(crate) fn suggestion(ui: &mut Ui, icon: &Icon, label: &str, width: f32) -> Response {
    Button::new(Intent::Suggestion, label)
        .icon(icon)
        .allocate(ui, Vec2::new(width, 34.))
}

pub(crate) fn composer_action(ui: &mut Ui, icon: &Icon, label: &str, enabled: bool) -> Response {
    let size = composer_height(ui.ctx());
    Button::new(Intent::Composer, label)
        .icon(icon)
        .enabled(enabled)
        .allocate(ui, Vec2::splat(size))
}

pub(crate) fn composer_height(ctx: &egui::Context) -> f32 {
    if crate::mobile::active(ctx) {
        crate::mobile::TARGET
    } else {
        ANSWER_HEIGHT
    }
}

pub(crate) fn busy_tool_button(
    ui: &mut Ui,
    icon: &Icon,
    name: &str,
    enabled: bool,
    busy: bool,
) -> Response {
    Button::tool(name, icon)
        .enabled(enabled)
        .busy(busy)
        .allocate(ui, Vec2::splat(TOOL_SIZE))
}

pub(crate) fn tool_at(
    ui: &mut Ui,
    slot: Rect,
    salt: impl Hash,
    icon: &Icon,
    name: &str,
    enabled: bool,
) -> Response {
    let size = if crate::mobile::active(ui.ctx()) {
        slot.width()
            .min(slot.height())
            .clamp(TOOL_SIZE, crate::mobile::TARGET)
    } else {
        TOOL_SIZE
    };
    let rect = Rect::from_center_size(slot.center(), Vec2::splat(size));
    Button::tool(name, icon)
        .enabled(enabled)
        .paint(ui, rect, ui.id().with(("tool", salt)))
}

/// The anonymous sign-in page has its own icon-only submit.
pub(crate) fn login_submit(ui: &mut Ui, english: bool, enabled: bool, busy: bool) -> Response {
    Button::new(Intent::Login, if english { "Continue" } else { "继续" })
        .icon(&lucide::ARROW_RIGHT)
        .enabled(enabled)
        .busy(busy)
        .allocate(ui, Vec2::splat(BUTTON_HEIGHT))
}

pub(crate) fn filter_menu(ui: &mut Ui, active: bool, name: &str) -> Response {
    let size = if crate::mobile::active(ui.ctx()) {
        crate::mobile::TARGET
    } else {
        TOOL_SIZE
    };
    Button::new(Intent::Filter(active), name).allocate(ui, Vec2::splat(size))
}

/// Enter belongs to a focused widget or popup first. Never make a held key
/// from a previous view the default press in a newly opened dialog.
pub(crate) fn default_enter(ui: &Ui) -> bool {
    ui.is_enabled()
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.memory(|mem| mem.focused().is_none())
        && ui.input(|input| input.events.iter().any(|event| matches!(event,
            egui::Event::Key { key: egui::Key::Enter, pressed: true, repeat: false, modifiers, .. } if modifiers.is_none()
        )))
}

/// Only affirmative, non-destructive decisions can be a dialog default.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DecisionKind {
    Primary,
    Destructive,
}

fn help(en: bool) -> Button<'static> {
    Button::new(Intent::Help, if en { "Help" } else { "帮助" }).icon(&lucide::CIRCLE_HELP)
}

pub(crate) fn help_button(ui: &mut Ui, tip: &str, en: bool) -> Response {
    let response = help(en).allocate(ui, Vec2::splat(TOOL_SIZE));
    egui::Popup::menu(&response).width(300.).show(|ui| {
        ui.label(tip);
    });
    response
}

pub(crate) fn help_at(ui: &mut Ui, slot: Rect, salt: impl Hash, en: bool) -> Response {
    let rect = Rect::from_center_size(slot.center(), Vec2::splat(TOOL_SIZE));
    help(en).paint(ui, rect, ui.id().with(("help", salt)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(600., 360.))),
            events,
            ..Default::default()
        }
    }

    fn key(key: egui::Key, pressed: bool, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn actions_tools_and_decisions_have_bounded_distinct_geometry() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let _ = ctx.run_ui(input(vec![]), |ui| {
            assert_eq!(Button::primary("Save").show(ui).rect.height(), 26.);
            assert_eq!(Button::secondary("Refresh").show(ui).rect.height(), 26.);
            assert_eq!(
                Button::destructive("Delete").answer(ui, 132.).rect.size(),
                Vec2::new(132., 28.)
            );
            assert_eq!(
                tool_button(ui, &lucide::REFRESH_CW, "Refresh", true)
                    .rect
                    .size(),
                Vec2::splat(24.)
            );
            let cursor = ui.cursor();
            let slot = Rect::from_min_size(egui::pos2(320., 120.), Vec2::new(140., 40.));
            assert_eq!(
                Button::secondary("Close").at(ui, slot, "close").rect.size(),
                Vec2::new(140., 26.)
            );
            assert_eq!(
                ui.cursor(),
                cursor,
                "fixed actions must not allocate flow space"
            );
            assert_eq!(
                Button::primary("Confirm")
                    .answer_at(ui, slot, "confirm")
                    .rect
                    .size(),
                Vec2::new(140., 28.)
            );
            assert_eq!(
                ui.cursor(),
                cursor,
                "fixed decision must not advance its parent"
            );
            assert_eq!(
                tool_at(ui, slot, "refresh", &lucide::REFRESH_CW, "Refresh", true)
                    .rect
                    .size(),
                Vec2::splat(24.)
            );
            assert_eq!(ui.cursor(), cursor);
        });
    }

    #[test]
    fn busy_actions_center_visible_content_without_moving_neighbors() {
        for label in [
            "Save and Close",
            "保存并关闭",
            "A deliberately long localized action label",
        ] {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            let mut previous = None;
            for (busy, enabled) in [(false, false), (false, true), (true, true), (false, true)] {
                let mut geometry = None;
                let output = ctx.run_ui(input(vec![]), |ui| {
                    ui.horizontal(|ui| {
                        let action = Button::primary(label).enabled(enabled).busy(busy).show(ui);
                        let next = Button::secondary("Close").show(ui);
                        geometry = Some((action.rect, next.rect));
                    });
                });
                let text_center = output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text() == label => {
                            Some(text.pos.x + text.galley.size().x / 2.)
                        }
                        _ => None,
                    })
                    .expect("action label is drawn");
                let value = geometry.unwrap();
                let lead = if busy { GLYPH + GAP } else { 0. };
                assert!((text_center - lead / 2. - value.0.center().x).abs() < 0.5);
                if let Some(previous) = previous {
                    assert_eq!(
                        value, previous,
                        "busy state must not resize the button or shift neighbors"
                    );
                }
                previous = Some(value);
            }
        }
    }

    #[test]
    fn filter_state_and_localized_name_do_not_change_popup_identity() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut expected = None;
        for (active, name) in [
            (false, "Filter"),
            (true, "Filter (active)"),
            (true, "筛选（已启用）"),
        ] {
            let _ = ctx.run_ui(input(vec![]), |ui| {
                let response = filter_menu(ui, active, name);
                if let Some(expected) = expected {
                    assert_eq!(response.id, expected);
                } else {
                    expected = Some(response.id);
                }
            });
        }
    }

    #[test]
    fn focused_buttons_own_enter_and_disabled_buttons_ignore_it() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut id = None;
        let _ = ctx.run_ui(input(vec![]), |ui| {
            id = Some(Button::secondary("Cancel").show(ui).id);
        });
        ctx.memory_mut(|memory| memory.request_focus(id.unwrap()));
        let _ = ctx.run_ui(input(vec![key(egui::Key::Enter, true, false)]), |ui| {
            assert!(!default_enter(ui));
            assert!(Button::secondary("Cancel").show(ui).clicked());
        });
        let _ = ctx.run_ui(input(vec![key(egui::Key::Enter, false, false)]), |ui| {
            Button::secondary("Cancel").show(ui);
        });
        ctx.memory_mut(|memory| memory.request_focus(id.unwrap()));
        let _ = ctx.run_ui(input(vec![key(egui::Key::Enter, true, false)]), |ui| {
            let response = Button::secondary("Cancel").enabled(false).show(ui);
            assert!(!response.enabled());
            assert!(!response.clicked());
        });
    }

    #[test]
    fn default_enter_rejects_held_keys_modifiers_popups_and_disabled_scopes() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        for (repeat, expected) in [(false, true), (true, false)] {
            let _ = ctx.run_ui(input(vec![key(egui::Key::Enter, true, repeat)]), |ui| {
                assert_eq!(default_enter(ui), expected);
                ui.add_enabled_ui(false, |ui| assert!(!default_enter(ui)));
            });
        }
        let popup = egui::Id::new("test-open-menu");
        egui::Popup::open_id(&ctx, popup);
        let _ = ctx.run_ui(input(vec![key(egui::Key::Enter, true, false)]), |ui| {
            assert!(!default_enter(ui));
        });
        egui::Popup::close_id(&ctx, popup);
    }

    #[test]
    fn semantic_actions_expose_localized_names_disabled_busy_and_popup_state() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        ctx.enable_accesskit();
        let output = ctx.run_ui(input(vec![]), |ui| {
            Button::primary("保存").busy(true).show(ui);
            Button::destructive("删除").enabled(false).show(ui);
            Button::menu_trigger("Options").show(ui);
            tool_button(ui, &lucide::X, "关闭", true);
        });
        let tree = output
            .platform_output
            .accesskit_update
            .expect("accessibility tree");
        let node = |name: &str| {
            tree.nodes
                .iter()
                .find(|(_, node)| node.label() == Some(name))
                .map(|(_, node)| node)
                .unwrap_or_else(|| panic!("missing action {name}"))
        };
        assert_eq!(node("保存").role(), egui::accesskit::Role::Button);
        assert!(node("保存").is_busy());
        assert!(node("删除").is_disabled());
        assert_eq!(node("关闭").role(), egui::accesskit::Role::Button);
        assert_eq!(
            node("Options").has_popup(),
            Some(egui::accesskit::HasPopup::Menu)
        );
        assert_eq!(node("Options").is_expanded(), Some(false));
    }

    fn text_top(output: &egui::FullOutput, label: &str) -> f32 {
        output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => Some(text.pos.y),
                _ => None,
            })
            .expect("the button label is painted")
    }

    #[test]
    fn pressing_a_button_does_not_move_its_label() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut rect = Rect::NOTHING;
        let _ = ctx.run_ui(input(vec![]), |ui| {
            rect = Button::secondary("分组")
                .icon(&lucide::FOLDERS)
                .show(ui)
                .rect;
        });
        let center = rect.center();
        let frame = |events| {
            ctx.run_ui(input(events), |ui| {
                Button::secondary("分组").icon(&lucide::FOLDERS).show(ui);
            })
        };
        let hover = frame(vec![egui::Event::PointerMoved(center)]);
        let press = frame(vec![egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }]);
        let release = frame(vec![egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(text_top(&hover, "分组"), text_top(&press, "分组"));
        assert_eq!(text_top(&hover, "分组"), text_top(&release, "分组"));
    }
}
