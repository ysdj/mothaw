//! Shared shadcn controls, layout metrics and painted table primitives.

use std::hash::Hash;

use eframe::egui::{self, Color32, Context, FontId, Rect, Response, RichText, Sense, Ui, Vec2};
use shadcn_egui::components::button::{Button, ButtonSize, ButtonVariant};
use shadcn_egui::components::input::Input;
use shadcn_egui::components::label::description;
use shadcn_egui::components::select::Select;
use shadcn_egui::components::separator::Separator;
use shadcn_egui::icons::lucide;
use shadcn_egui::{Icon, Theme};

use crate::theme::ThemeTokens;

pub(crate) const PAGE_GUTTER: i8 = 20;
pub(crate) const TABLE_HEADER_HEIGHT: f32 = 30.;
pub(crate) const TABLE_ROW_HEIGHT: f32 = 28.;
pub(crate) const PANEL_GAP: f32 = 12.;

pub(crate) fn page_inset(width: f32) -> egui::Margin {
    let side = if width < 560. { 12 } else { PAGE_GUTTER };
    egui::Margin {
        left: side,
        right: side,
        top: 12,
        bottom: 16,
    }
}

pub(crate) struct WorkspaceLayout {
    pub list: Vec2,
    pub inspector: Vec2,
    pub stacked: bool,
}

impl WorkspaceLayout {
    pub fn new(available: Vec2) -> Self {
        let stacked = available.x < 660.;
        let inspector_width = 320.;
        let list_height = (available.y * 0.48)
            .max(180.)
            .min((available.y - 112.).max(120.));
        if stacked {
            Self {
                list: Vec2::new(available.x, list_height),
                inspector: Vec2::new(available.x, (available.y - list_height - PANEL_GAP).max(0.)),
                stacked,
            }
        } else {
            Self {
                list: Vec2::new(available.x - inspector_width - PANEL_GAP, available.y),
                inspector: Vec2::new(inspector_width, available.y),
                stacked,
            }
        }
    }

    pub fn layout(&self) -> egui::Layout {
        if self.stacked {
            egui::Layout::top_down(egui::Align::LEFT)
        } else {
            egui::Layout::left_to_right(egui::Align::TOP)
        }
    }
}

/// Side padding shared by a dialog body and its footer.
pub(crate) const DIALOG_INSET: i8 = 24;

/// Gap between a field label and its control.
pub(crate) const ROW_GAP: f32 = 4.0;

/// Width of the label column in a settings / inspector form row.
pub(crate) const LABEL_COLUMN: f32 = 128.0;

/// Title size of a page section or dialog heading (15 pt, semibold).
pub(crate) const TITLE_SIZE: f32 = crate::PAGE_TITLE_FONT_SIZE;

/// Secondary text size for captions and hints (12 pt).
pub(crate) const CAPTION_SIZE: f32 = crate::UI_TIP_FONT_SIZE;

/// A theme radius rung in points (sm 6, md 8, lg 10, xl 14 on the default
/// preset).
pub(crate) fn radius(ctx: &Context, rung: shadcn_egui::style::Rung) -> f32 {
    Theme::current(ctx).rung(rung)
}

/// One theme hairline width in points at the current pixel density.
pub(crate) fn hairline(ctx: &Context) -> f32 {
    shadcn_egui::components::shared::line_width(
        Theme::current(ctx).metrics.border,
        ctx.pixels_per_point(),
    )
}

/// A page body inside a panel that has no margin of its own.
pub(crate) fn page_body<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::NONE
        .inner_margin(page_inset(ui.available_width()))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A vertically scrolling page body with the shared inset.
pub(crate) fn scroll_body<R>(ui: &mut Ui, id_salt: impl Hash, add: impl FnOnce(&mut Ui) -> R) -> R {
    crate::scroll::PersistentVertical::new()
        .id_salt(id_salt)
        .auto_shrink([false, false])
        .show(ui, |ui| page_body(ui, add))
        .inner
}

/// Busy state controls the glyph. The caller owns availability.
pub(crate) fn action_button(
    ui: &mut Ui,
    label: &str,
    variant: ButtonVariant,
    size: ButtonSize,
    enabled: bool,
    busy: bool,
) -> Response {
    let mut button = Button::new(label)
        .variant(variant)
        .size(size)
        .enabled(enabled);
    if busy {
        button = button.icon(&lucide::LOADER_CIRCLE);
    }
    ui.add(button)
}

/// A square icon-only shadcn button. `accessible` is its name for assistive
/// technology; wrap it in [`tooltip`] to show that name on hover.
pub(crate) fn icon_button(
    ui: &mut Ui,
    icon: &Icon,
    accessible: &str,
    size: ButtonSize,
    enabled: bool,
    busy: bool,
) -> Response {
    let glyph: &Icon = if busy { &lucide::LOADER_CIRCLE } else { icon };
    ui.add(
        Button::new(accessible)
            .icon(glyph)
            .variant(ButtonVariant::Ghost)
            .size(size)
            .enabled(enabled),
    )
}

pub(crate) fn tool_button(ui: &mut Ui, icon: &Icon, name: &str, enabled: bool) -> Response {
    busy_tool_button(ui, icon, name, enabled, false)
}

pub(crate) fn busy_tool_button(
    ui: &mut Ui,
    icon: &Icon,
    name: &str,
    enabled: bool,
    busy: bool,
) -> Response {
    let response = icon_button(ui, icon, name, ButtonSize::IconXs, enabled, busy);
    tooltip(ui, &response, name);
    response
}

/// The shadcn tooltip for a control, showing `text` while the pointer rests
/// on it.
pub(crate) fn tooltip(ui: &mut Ui, response: &Response, text: &str) {
    shadcn_egui::components::tooltip::Tooltip::new(response).show(ui, |ui| {
        ui.label(text);
    });
}

/// Sidebar and compact top bar share selection, keyboard and hover feedback.
pub(crate) fn navigation_item(
    ui: &mut Ui,
    size: Vec2,
    icon: &Icon,
    title: &str,
    selected: bool,
    show_text: bool,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let tokens = ui.tokens();
    let corner = radius(ui.ctx(), shadcn_egui::style::Rung::Md);
    if selected || response.hovered() {
        ui.painter().rect_filled(
            rect,
            corner,
            if selected {
                tokens.menu_active()
            } else {
                tokens.menu_hover()
            },
        );
    }
    if selected {
        selection_marker(ui, rect.shrink(3.));
    }
    if response.has_focus() && !response.hovered() {
        ui.painter().rect_stroke(
            rect,
            corner,
            egui::Stroke::new(1_f32, tokens.ring),
            egui::StrokeKind::Inside,
        );
    }
    let ink = if selected || response.hovered() {
        tokens.accent_foreground
    } else {
        tokens.foreground
    };
    let center = if show_text {
        rect.left_center() + Vec2::new(20., 0.)
    } else {
        rect.center()
    };
    shadcn_egui::components::icon::paint_icon(
        ui.painter(),
        Rect::from_center_size(center, Vec2::splat(18.)),
        icon,
        if selected || response.hovered() {
            ink
        } else {
            tokens.muted_foreground
        },
        Theme::current(ui.ctx()).metrics.icon_stroke,
    );
    if show_text {
        let font = if selected {
            crate::semibold_font(crate::SOURCE_LIST_FONT_SIZE)
        } else {
            crate::medium_font(crate::SOURCE_LIST_FONT_SIZE)
        };
        ui.painter().with_clip_rect(rect).text(
            rect.left_center() + Vec2::new(38., 0.),
            egui::Align2::LEFT_CENTER,
            title,
            font,
            ink,
        );
    } else {
        tooltip(ui, &response, title);
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, title)
    });
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(crate) fn text_field(
    ui: &mut Ui,
    id: impl Hash,
    value: &mut String,
    width: f32,
    enabled: bool,
    hint: &str,
    invalid: bool,
    secret: bool,
) -> Response {
    let mut response = ui.add(
        Input::new(value)
            .id_salt(id)
            .max_width(width.max(38.))
            .enabled(enabled)
            .invalid(invalid)
            .password(secret)
            .hint(hint.to_owned()),
    );
    crate::form::edit_menu(ui, &mut response, value, secret, false);
    response
}

/// Keep the clear affordance in a reserved slot so text and sibling buttons stay put.
pub(crate) fn search_field(
    ui: &mut Ui,
    id: impl Hash,
    value: &mut String,
    width: f32,
    hint: &str,
    en: bool,
) -> Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.;
        let mut response = text_field(
            ui,
            id,
            value,
            (width - 28.).max(40.),
            true,
            hint,
            false,
            false,
        );
        if value.is_empty() {
            ui.add_space(24.);
        } else {
            let name = if en { "Clear filter" } else { "清除筛选" };
            let clear = icon_button(ui, &lucide::X, name, ButtonSize::IconXs, true, false);
            tooltip(ui, &clear, name);
            if clear.clicked()
                || ((response.has_focus() || response.lost_focus())
                    && ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                    }))
            {
                value.clear();
                response.mark_changed();
                response.request_focus();
            }
        }
        response
    })
    .inner
}

pub(crate) fn select(
    ui: &mut Ui,
    id: &str,
    selected: &mut usize,
    options: &[&str],
    width: f32,
    enabled: bool,
    size: impl Into<shadcn_egui::components::select::SelectSize>,
) -> bool {
    ui.add(
        Select::new(id, selected, options)
            .size(size)
            .width(width)
            .enabled(enabled),
    )
    .changed()
}

/// A shadcn `Separator` across the available width.
pub(crate) fn divider(ui: &mut Ui) {
    ui.add(Separator::new());
}

/// Muted helper text under a field or setting (shadcn `description`).
pub(crate) fn hint(ui: &mut Ui, text: &str) -> Response {
    description(ui, text)
}

/// A validation message in the destructive role, wrapped.
pub(crate) fn error_text(ui: &mut Ui, text: &str) -> Response {
    let ink = ui.tokens().destructive;
    ui.add(egui::Label::new(RichText::new(text).color(ink)).wrap())
}

/// A pane or dialog heading: one semibold size from the type scale and an
/// optional muted subtitle beside it.
pub(crate) fn section_header(ui: &mut Ui, title: &str, subtitle: Option<&str>) -> Response {
    let tokens = ui.tokens();
    let font = crate::semibold_font(TITLE_SIZE);
    let galley = ui
        .painter()
        .layout_no_wrap(title.to_owned(), font, tokens.foreground);
    let sub = subtitle.filter(|text| !text.is_empty()).map(|text| {
        ui.painter().layout_no_wrap(
            text.to_owned(),
            FontId::proportional(CAPTION_SIZE),
            tokens.muted_foreground,
        )
    });
    let sub_width = sub.as_ref().map_or(0., |galley| 8. + galley.size().x);
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.), Sense::hover());
    ui.painter().with_clip_rect(rect).galley(
        egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.),
        galley.clone(),
        tokens.foreground,
    );
    if let Some(sub) = sub {
        let x = (rect.left() + galley.size().x + 8.).min(rect.right() - sub.size().x);
        if rect.left() + galley.size().x + 8. + sub_width <= rect.right() + 0.5 {
            ui.painter().galley(
                egui::pos2(x, rect.center().y - sub.size().y / 2.),
                sub,
                tokens.muted_foreground,
            );
        }
    }
    response
}

/// A labelled form row: a fixed label column and a control to its right,
/// both centred in one band. The label truncates with a tooltip when the
/// column is too narrow.
pub(crate) fn field_row(ui: &mut Ui, label: &str, label_width: f32, control: impl FnOnce(&mut Ui)) {
    let height = 24.;
    let tokens = ui.tokens();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.;
        let (label_rect, label_response) =
            ui.allocate_exact_size(Vec2::new(label_width, height), Sense::hover());
        if truncated_line(
            ui,
            label_rect,
            label,
            FontId::proportional(crate::UI_FONT_SIZE),
            tokens.foreground,
        ) {
            tooltip(ui, &label_response, label);
        }
        control(ui);
    });
}

/// A centred muted sentence for "nothing here", with an optional spinner
/// while a read is in flight.
pub(crate) fn empty_state(ui: &mut Ui, text: &str, busy: bool) {
    let width = ui.available_width();
    let height = 96.;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let tokens = ui.tokens();
    if busy {
        crate::spinner::paint(
            ui,
            rect.center() - Vec2::new(0., 12.),
            crate::spinner::SIZE,
            tokens.muted_foreground,
        );
    }
    let text_center = rect.center() + if busy { Vec2::new(0., 14.) } else { Vec2::ZERO };
    let galley = ui.painter().layout(
        text.to_owned(),
        FontId::proportional(crate::UI_FONT_SIZE),
        tokens.muted_foreground,
        (width - 32.).max(40.),
    );
    ui.painter().galley(
        egui::pos2(
            text_center.x - galley.size().x / 2.,
            text_center.y - galley.size().y / 2.,
        ),
        galley,
        tokens.muted_foreground,
    );
}

/// A bordered surface: background fill, one theme hairline and a theme
/// radius. Every panel, card and bezel uses this instead of its own Frame.
pub(crate) fn surface<R>(
    ui: &mut Ui,
    rung: shadcn_egui::style::Rung,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let tokens = ui.tokens();
    let stroke = egui::Stroke::new(hairline(ui.ctx()), tokens.border);
    egui::Frame::NONE
        .fill(tokens.background)
        .stroke(stroke)
        .corner_radius(radius(ui.ctx(), rung))
        .inner_margin(0.)
        .show(ui, add)
        .inner
}

/// The frame of a dialog surface: card fill, hairline border, the theme's
/// extra-large radius and the shared dialog inset.
pub(crate) fn dialog_frame(ctx: &Context) -> egui::Frame {
    let tokens = ctx.tokens();
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(egui::Stroke::new(hairline(ctx), tokens.border))
        .corner_radius(radius(ctx, shadcn_egui::style::Rung::Xl))
        .inner_margin(egui::Margin::same(DIALOG_INSET))
}

/// Paint once, returning whether the caller needs a full-text tooltip.
pub(crate) fn truncated_line(ui: &Ui, rect: Rect, text: &str, font: FontId, ink: Color32) -> bool {
    if rect.width() <= 0. || !ui.is_rect_visible(rect) {
        return false;
    }
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, ink);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width());
    let galley = ui.painter().layout_job(job);
    let elided = galley.elided;
    ui.painter().with_clip_rect(rect).galley(
        egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.),
        galley,
        ink,
    );
    elided
}

/// A quiet inline link in the primary ink.
pub(crate) fn link(ui: &mut Ui, label: &str, enabled: bool) -> Response {
    let tokens = ui.tokens();
    let ink = if enabled {
        tokens.primary
    } else {
        tokens.muted_foreground
    };
    let response = ui.add(
        egui::Label::new(RichText::new(label).color(ink).underline()).sense(if enabled {
            Sense::click()
        } else {
            Sense::hover()
        }),
    );
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

pub(crate) fn table_frame<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    surface(ui, shadcn_egui::style::Rung::Md, |ui| {
        // Scroll areas normally leave room for shadows. Rows must stop at the bezel.
        ui.visuals_mut().clip_rect_margin = 0.;
        add(ui)
    })
}

/// Shared header for fixed and resizable tables. A clipped cell never paints over its neighbour.
pub(crate) fn table_header<'a>(
    ui: &mut Ui,
    width: f32,
    columns: impl IntoIterator<Item = (&'a str, f32)>,
) -> Rect {
    let tokens = ui.tokens();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, TABLE_HEADER_HEIGHT), Sense::hover());
    let stroke = egui::Stroke::new(hairline(ui.ctx()), tokens.border);
    let mut x = rect.left();
    for (label, column_width) in columns {
        let cell = Rect::from_min_size(
            egui::pos2(x, rect.top()),
            Vec2::new(column_width, rect.height()),
        );
        if ui.is_rect_visible(cell) {
            if x > rect.left() {
                ui.painter().vline(x, rect.shrink(8.).y_range(), stroke);
            }
            let elided = truncated_line(
                ui,
                cell.shrink2(Vec2::new(8., 0.)),
                label,
                crate::table_header_font(),
                tokens.muted_foreground,
            );
            if elided {
                let response =
                    ui.interact(cell, ui.id().with(("column-title", label)), Sense::hover());
                tooltip(ui, &response, label);
            }
        }
        x += column_width;
    }
    ui.painter()
        .hline(rect.x_range(), rect.bottom() - stroke.width / 2., stroke);
    rect
}

fn selection_marker(ui: &Ui, rect: Rect) {
    let marker =
        Rect::from_center_size(rect.left_center() + Vec2::new(1.5, 0.), Vec2::new(3., 16.));
    ui.painter().rect_filled(marker, 1.5, ui.tokens().primary);
}

pub(crate) fn row_background(ui: &Ui, response: &Response, selected: bool, group: bool) {
    let rect = response.rect;
    if !ui.is_rect_visible(rect) {
        return;
    }
    let tokens = ui.tokens();
    if selected || response.hovered() || group {
        ui.painter().rect_filled(
            rect,
            0.,
            if selected {
                tokens.menu_active()
            } else if group && response.hovered() && response.sense.senses_click() {
                tokens.control_hover()
            } else if group {
                tokens.muted
            } else {
                tokens.sidebar
            },
        );
    }
    if selected {
        selection_marker(ui, rect);
    }
    if !group {
        ui.painter().hline(
            rect.x_range(),
            rect.bottom() - 0.5,
            egui::Stroke::new(hairline(ui.ctx()), tokens.border),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_background_is_painted_before_text() {
        let ctx = Context::default();
        crate::install_style(&ctx);
        let mut value = String::from("visible field value");
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            text_field(ui, "paint-order", &mut value, 200., true, "", false, false);
        });
        let (text_index, text_rect) = output
            .shapes
            .iter()
            .enumerate()
            .find_map(|(index, shape)| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == value => {
                    Some((index, text.galley.rect.translate(text.pos.to_vec2())))
                }
                _ => None,
            })
            .expect("field text");
        assert!(output.shapes[text_index + 1..].iter().all(|shape| {
            !matches!(&shape.shape, egui::Shape::Rect(rect) if rect.fill.a() == 255 && rect.rect.contains(text_rect.center()))
        }), "field background must not cover its text");
    }

    #[test]
    fn filter_escape_clears_and_retains_focus_without_moving_the_next_control() {
        let ctx = Context::default();
        crate::install_style(&ctx);
        let mut value = String::from("filter");
        let mut position = None;
        for frame in 0..3 {
            let mut input = egui::RawInput::default();
            if frame == 1 {
                input.events.push(egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = ctx.run_ui(input, |ui| {
                ui.horizontal(|ui| {
                    let response = search_field(ui, "test", &mut value, 200., "Search", true);
                    if frame == 0 {
                        response.request_focus();
                    }
                    if frame == 2 {
                        assert!(response.has_focus());
                    }
                    let x = ui.next_widget_position().x;
                    assert_eq!(*position.get_or_insert(x), x);
                });
            });
        }
        assert!(value.is_empty());
    }
}

/// A selectable table row: allocates the row and paints the selected or
/// hovered fill from the shared tokens.
pub(crate) fn table_row(
    ui: &mut Ui,
    height: f32,
    selected: bool,
    label: impl Into<String>,
) -> (Rect, Response) {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::click());
    row_background(ui, &response, selected, false);
    let label = label.into();
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            true,
            selected,
            label.clone(),
        )
    });
    (rect, response)
}
