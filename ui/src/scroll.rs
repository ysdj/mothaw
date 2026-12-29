//! The persistent scrollbar capsule shared by every vertical scroll surface.
//!
//! AppKit's `LiteLLMPersistentScroller` floats an 11 pt overlay strip over the
//! content's trailing edge with a 6 pt knob inside it, and picks its alpha from
//! `hitPart == .knob` only: the strip outside the knob stays at the idle alpha.
//! egui's built-in bar paints the same 6 pt knob geometry, but its pointer
//! response covers the whole bar and darkens the knob for a press anywhere on
//! it, and a track press jumps the handle to the pointer instead of paging.
//!
//! This wrapper keeps egui's knob (so dragging the knob and the wheel stay
//! egui's own code paths) and adds the AppKit strip semantics around it: the
//! 11 pt strip outside the knob is an overlay that leaves the knob at its idle
//! alpha and pages the content on press.

use crate::theme::ThemeTokens;
use eframe::egui::{self, Rect, Sense, Ui};

pub(crate) const SCROLLER_STRIP_WIDTH: f32 = 11.;
pub(crate) const SCROLLER_KNOB_THICKNESS: f32 = 6.;
/// egui's `ScrollStyle::handle_min_length` default, mirrored so the knob rect we
/// derive matches the one the built-in bar paints.
const SCROLLER_MIN_HANDLE: f32 = 12.;
const TIMELINE_TRACK_INSET: f32 = 14.;
const TIMELINE_TRACK_BOTTOM: f32 = 4.;
const TIMELINE_TRACK_HEIGHT: f32 = 10.;
const TIMELINE_MIN_THUMB_WIDTH: f32 = 32.;

pub(crate) struct PersistentVertical {
    area: egui::ScrollArea,
    timeline_axes: bool,
}

impl PersistentVertical {
    pub(crate) fn new() -> Self {
        Self {
            area: egui::ScrollArea::vertical().scroll_source(egui::scroll_area::ScrollSource {
                scroll_bar: true,
                // AppKit's NSScrollView does not pan its content on a mouse
                // drag; the original never enables such a gesture either.
                drag: false,
                mouse_wheel: true,
            }),
            timeline_axes: false,
        }
    }

    /// The route-trace timeline is the app's one two-axis scroll area.  Its
    /// vertical side takes the shared AppKit strip and its horizontal side is
    /// the original's explicit 10 pt track (not egui's floating scroll bar).
    /// Both built-in bars are hidden; the helpers below paint and drive the
    /// original geometry themselves.
    pub(crate) fn both() -> Self {
        Self {
            area: egui::ScrollArea::both()
                .scroll_source(egui::scroll_area::ScrollSource {
                    scroll_bar: true,
                    drag: false,
                    mouse_wheel: true,
                })
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden),
            timeline_axes: true,
        }
    }

    pub(crate) fn id_salt(mut self, id_salt: impl std::hash::Hash) -> Self {
        self.area = self.area.id_salt(id_salt);
        self
    }

    pub(crate) fn auto_shrink(mut self, auto_shrink: impl Into<egui::Vec2b>) -> Self {
        self.area = self.area.auto_shrink(auto_shrink);
        self
    }

    pub(crate) fn max_height(mut self, max_height: f32) -> Self {
        self.area = self.area.max_height(max_height);
        self
    }

    pub(crate) fn min_scrolled_height(mut self, min_scrolled_height: f32) -> Self {
        self.area = self.area.min_scrolled_height(min_scrolled_height);
        self
    }

    pub(crate) fn scroll_bar_visibility(
        mut self,
        visibility: egui::scroll_area::ScrollBarVisibility,
    ) -> Self {
        self.area = self.area.scroll_bar_visibility(visibility);
        self
    }

    pub(crate) fn show<R>(
        self,
        ui: &mut Ui,
        add_contents: impl FnOnce(&mut Ui) -> R,
    ) -> egui::scroll_area::ScrollAreaOutput<R> {
        let timeline_axes = self.timeline_axes;
        let mut output = self.area.show(ui, add_contents);
        if timeline_axes {
            persistent_timeline_strips(ui, &output);
            if let Some(state) = egui::scroll_area::State::load(ui.ctx(), output.id) {
                output.state = state;
            }
        } else {
            persistent_vertical_strip(ui, &output);
        }
        output
    }

    pub(crate) fn show_viewport<R>(
        self,
        ui: &mut Ui,
        add_contents: impl FnMut(&mut Ui, Rect) -> R,
    ) -> egui::scroll_area::ScrollAreaOutput<R> {
        let timeline_axes = self.timeline_axes;
        let mut output = self.area.show_viewport(ui, add_contents);
        if timeline_axes {
            persistent_timeline_strips(ui, &output);
            if let Some(state) = egui::scroll_area::State::load(ui.ctx(), output.id) {
                output.state = state;
            }
        } else {
            persistent_vertical_strip(ui, &output);
        }
        output
    }

    /// A virtualised vertical list: only the rows inside the viewport are
    /// laid out and drawn, so a table with thousands of rows costs the same
    /// per frame as one with ten. `add_contents` receives the visible row
    /// range. Mirrors [`egui::ScrollArea::show_rows`] over this capsule.
    pub(crate) fn show_rows<R>(
        self,
        ui: &mut Ui,
        row_height: f32,
        total_rows: usize,
        add_contents: impl FnOnce(&mut Ui, std::ops::Range<usize>) -> R,
    ) -> egui::scroll_area::ScrollAreaOutput<R> {
        let spacing = ui.spacing().item_spacing.y;
        let pitch = row_height + spacing;
        let mut add_contents = Some(add_contents);
        self.show_viewport(ui, |ui, viewport| {
            ui.set_height((pitch * total_rows as f32 - spacing).max(0.0));
            let mut min_row = (viewport.min.y / pitch).floor() as usize;
            let mut max_row = (viewport.max.y / pitch).ceil() as usize + 1;
            if max_row > total_rows {
                let diff = max_row.saturating_sub(min_row);
                max_row = total_rows;
                min_row = total_rows.saturating_sub(diff);
            }
            let y_min = ui.max_rect().top() + min_row as f32 * pitch;
            let y_max = ui.max_rect().top() + max_row as f32 * pitch;
            let rect = Rect::from_x_y_ranges(ui.max_rect().x_range(), y_min..=y_max);
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |viewport_ui| {
                viewport_ui.skip_ahead_auto_ids(min_row);
                match add_contents.take() {
                    Some(add_contents) => add_contents(viewport_ui, min_row..max_row),
                    None => unreachable!("show_rows draws its rows once per call"),
                }
            })
            .inner
        })
    }
}

#[derive(Clone, Default)]
struct StripClaims {
    pass: u64,
    rects: Vec<Rect>,
}

fn strip_claim_id() -> egui::Id {
    egui::Id::new("persistent-scroll-strip-claims")
}

/// Records `strip` for this pass and returns the strips already claimed that
/// overlap it.  Scroll areas draw inner-first (a nested list is inside its
/// page's content), so those are the inner bars: the part of this strip they
/// cover belongs to them.
fn claim_strip(ui: &Ui, strip: Rect) -> Vec<Rect> {
    let pass = ui.ctx().cumulative_pass_nr();
    ui.ctx().data_mut(|data| {
        let mut claims = data
            .get_temp::<StripClaims>(strip_claim_id())
            .unwrap_or_default();
        if claims.pass != pass {
            claims = StripClaims {
                pass,
                rects: Vec::new(),
            };
        }
        let blocked = claims
            .rects
            .iter()
            .copied()
            .filter(|rect| rect.intersects(strip))
            .collect();
        claims.rects.push(strip);
        data.insert_temp(strip_claim_id(), claims);
        blocked
    })
}

/// `rect` minus each blocked rectangle, as non-overlapping axis-aligned pieces.
fn subtract_rects(rect: Rect, blocked: &[Rect]) -> Vec<Rect> {
    let mut pieces = vec![rect];
    for blocked in blocked {
        let mut next = Vec::new();
        for piece in pieces {
            let cut = piece.intersect(*blocked);
            if cut.width() <= 0. || cut.height() <= 0. {
                next.push(piece);
                continue;
            }
            if cut.top() > piece.top() {
                next.push(Rect::from_min_max(
                    piece.left_top(),
                    egui::pos2(piece.right(), cut.top()),
                ));
            }
            if cut.bottom() < piece.bottom() {
                next.push(Rect::from_min_max(
                    egui::pos2(piece.left(), cut.bottom()),
                    piece.right_bottom(),
                ));
            }
            if cut.left() > piece.left() {
                next.push(Rect::from_min_max(
                    egui::pos2(piece.left(), cut.top()),
                    egui::pos2(cut.left(), cut.bottom()),
                ));
            }
            if cut.right() < piece.right() {
                next.push(Rect::from_min_max(
                    egui::pos2(cut.right(), cut.top()),
                    egui::pos2(piece.right(), cut.bottom()),
                ));
            }
        }
        pieces = next;
    }
    pieces.retain(|rect| rect.width() > 0.5 && rect.height() > 0.5);
    pieces
}

/// The knob rect the built-in bar paints for a vertical scroll area whose
/// scroll-bar rect is the inner rect (the floating default).
fn vertical_knob_rect_in(
    inner: Rect,
    clip_right: f32,
    content_height: f32,
    offset: f32,
) -> Option<Rect> {
    if content_height <= inner.height() + 0.5 {
        return None;
    }
    let outer_margin = 2.5;
    let right = (inner.right() - outer_margin).min(clip_right - outer_margin);
    vertical_knob_rect_with_right(inner, right, content_height, offset)
}

fn vertical_knob_rect(inner: Rect, content_height: f32, offset: f32) -> Option<Rect> {
    vertical_knob_rect_in(inner, f32::INFINITY, content_height, offset)
}

fn vertical_knob_rect_with_right(
    inner: Rect,
    right: f32,
    content_height: f32,
    offset: f32,
) -> Option<Rect> {
    let max_offset = content_height - inner.height();
    let handle = (inner.height() * inner.height() / content_height)
        .max(SCROLLER_MIN_HANDLE)
        .min(inner.height());
    let travel = (inner.height() - handle).max(0.);
    let top = inner.top()
        + if max_offset > 0. {
            (offset.clamp(0., max_offset) / max_offset) * travel
        } else {
            0.
        };
    Some(Rect::from_min_max(
        egui::pos2(right - SCROLLER_KNOB_THICKNESS, top),
        egui::pos2(right, top + handle),
    ))
}

fn persistent_vertical_strip<R>(ui: &Ui, output: &egui::scroll_area::ScrollAreaOutput<R>) {
    let inner = output.inner_rect;
    let content_height = output.content_size.y;
    // A vertical scroller inside a horizontal one expands `inner_rect.width()`
    // to the full content width.  egui's own bar moves back to `clip_rect.right()`
    // so it stays on the visible viewport edge; use that same edge for our knob
    // and strip so track clicks land on the visible bar, not off-screen.
    let strip_right = inner.right().min(ui.clip_rect().right());
    let Some(knob) = vertical_knob_rect_in(
        inner,
        ui.clip_rect().right(),
        content_height,
        output.state.offset.y,
    ) else {
        return;
    };
    let strip = Rect::from_min_max(
        egui::pos2(strip_right - SCROLLER_STRIP_WIDTH, inner.top()),
        egui::pos2(strip_right, inner.bottom()),
    );
    let blocked = claim_strip(ui, strip);

    // A nested list's strip sits inside this page's strip.  egui registers the
    // page's own scroll-bar widget after the inner list's strip widgets, so it
    // would win the hit test over the inner knob.  Keep only the unclaimed
    // part of this area's knob on egui's widget: what the inner strip covers
    // belongs to its knob, and the rest of this strip is the page-step track.
    if !blocked.is_empty() {
        let own_knob = subtract_rects(knob, &blocked);
        let keep = own_knob
            .into_iter()
            .max_by(|a, b| (a.width() * a.height()).total_cmp(&(b.width() * b.height())))
            .unwrap_or(Rect::NOTHING);
        ui.interact(keep, output.id.with(1usize), Sense::click_and_drag());
    }

    // The strip outside the knob: the two tracks above/below it and the thin
    // slivers beside the 6 pt knob inside the 11 pt strip.
    let mut tracks: Vec<Rect> = Vec::new();
    let above = Rect::from_min_max(strip.left_top(), egui::pos2(strip.right(), knob.top()));
    if above.height() > 0.5 {
        tracks.push(above);
    }
    let below = Rect::from_min_max(
        egui::pos2(strip.left(), knob.bottom()),
        strip.right_bottom(),
    );
    if below.height() > 0.5 {
        tracks.push(below);
    }
    let left_sliver = Rect::from_min_max(
        egui::pos2(strip.left(), knob.top()),
        egui::pos2(knob.left(), knob.bottom()),
    );
    if left_sliver.width() > 0.5 {
        tracks.push(left_sliver);
    }
    let right_sliver = Rect::from_min_max(
        egui::pos2(knob.right(), knob.top()),
        egui::pos2(strip.right(), knob.bottom()),
    );
    if right_sliver.width() > 0.5 {
        tracks.push(right_sliver);
    }

    let pressed = ui.input(|input| input.pointer.primary_pressed());
    let pointer = ui.input(|input| input.pointer.interact_pos());
    for (index, track) in tracks.iter().enumerate() {
        for (piece_index, rect) in subtract_rects(*track, &blocked).into_iter().enumerate() {
            let response = ui.interact(
                rect,
                output
                    .id
                    .with(("persistent-scroll-track", index, piece_index)),
                Sense::click_and_drag(),
            );
            if pressed
                && response.is_pointer_button_down_on()
                && let Some(pointer) = pointer
            {
                let up = pointer.y < knob.center().y;
                let page = inner.height();
                let max_offset = (content_height - inner.height()).max(0.);
                let target =
                    (output.state.offset.y + if up { -page } else { page }).clamp(0., max_offset);
                if target != output.state.offset.y
                    && let Some(mut state) = egui::scroll_area::State::load(ui.ctx(), output.id)
                {
                    state.offset.y = target;
                    state.store(ui.ctx(), output.id);
                    ui.ctx().request_repaint();
                }
            }
        }
    }
}

fn timeline_horizontal_metrics<R>(
    output: &egui::scroll_area::ScrollAreaOutput<R>,
) -> Option<(Rect, Rect)> {
    let inner = output.inner_rect;
    let content_width = output.content_size.x;
    if content_width <= inner.width() + 0.5 {
        return None;
    }
    let track = Rect::from_min_max(
        egui::pos2(
            inner.left() + TIMELINE_TRACK_INSET,
            inner.bottom() - TIMELINE_TRACK_BOTTOM - TIMELINE_TRACK_HEIGHT,
        ),
        egui::pos2(
            inner.right() - TIMELINE_TRACK_INSET,
            inner.bottom() - TIMELINE_TRACK_BOTTOM,
        ),
    );
    if track.width() <= 0. {
        return None;
    }
    let thumb_width = (track.width() * inner.width() / content_width)
        .max(TIMELINE_MIN_THUMB_WIDTH)
        .min(track.width());
    let travel = (track.width() - thumb_width).max(0.);
    let max_offset = (content_width - inner.width()).max(0.);
    let fraction = if max_offset > 0. {
        (output.state.offset.x / max_offset).clamp(0., 1.)
    } else {
        0.
    };
    let thumb = Rect::from_min_size(
        egui::pos2(track.left() + travel * fraction, track.top()),
        egui::vec2(thumb_width, track.height()),
    );
    Some((track, thumb))
}

fn persistent_timeline_horizontal_strip<R>(
    ui: &Ui,
    output: &egui::scroll_area::ScrollAreaOutput<R>,
) {
    let Some((track, hit_thumb)) = timeline_horizontal_metrics(output) else {
        return;
    };
    let response = ui.interact(
        track,
        output.id.with("timeline-horizontal-track"),
        Sense::click_and_drag(),
    );
    let mut offset_x = output.state.offset.x;
    if response.is_pointer_button_down_on()
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let travel = (track.width() - hit_thumb.width()).max(0.);
        let max_offset = (output.content_size.x - output.inner_rect.width()).max(0.);
        if travel > 0. && max_offset > 0. {
            let thumb_left = (pointer.x - track.left() - hit_thumb.width() / 2.).clamp(0., travel);
            let target = max_offset * thumb_left / travel;
            if (target - offset_x).abs() > 0.5 {
                offset_x = target;
                if let Some(mut state) = egui::scroll_area::State::load(ui.ctx(), output.id) {
                    state.offset.x = target;
                    state.store(ui.ctx(), output.id);
                }
                ui.ctx().request_repaint();
            }
        }
    }
    // Paint from the offset written this pass, matching egui's built-in
    // scrollbar (`Avoid frame-delay by calculating a new handle rect`).
    let max_offset = (output.content_size.x - output.inner_rect.width()).max(0.);
    let travel = (track.width() - hit_thumb.width()).max(0.);
    let fraction = if max_offset > 0. {
        (offset_x / max_offset).clamp(0., 1.)
    } else {
        0.
    };
    let thumb = Rect::from_min_size(
        egui::pos2(track.left() + travel * fraction, track.top()),
        egui::vec2(hit_thumb.width(), track.height()),
    );
    let tokens = ui.tokens();
    ui.painter().rect_filled(track, 5., tokens.border);
    ui.painter().rect_filled(thumb, 5., tokens.ring);
}

fn timeline_vertical_knob_fill(ui: &Ui, response: &egui::Response, knob: Rect) -> egui::Color32 {
    // Same visual source as egui's built-in scrollbar handle under the shared
    // `install_style` settings (`LiteLLMPersistentScroller` capsule), so the
    // timeline's vertical capsule is indistinguishable from every other pane's.
    let scroll = &ui.style().spacing.scroll;
    let visuals = if response.is_pointer_button_down_on() {
        &ui.visuals().widgets.active
    } else if response.hovered()
        && ui
            .input(|input| input.pointer.latest_pos())
            .is_some_and(|pointer| knob.contains(pointer))
    {
        &ui.visuals().widgets.hovered
    } else {
        &ui.visuals().widgets.inactive
    };
    let opacity = if scroll.floating {
        if response.hovered() || response.dragged() {
            scroll.interact_handle_opacity
        } else {
            scroll.dormant_handle_opacity
        }
    } else {
        1.
    };
    visuals.fg_stroke.color.gamma_multiply(opacity)
}

fn persistent_timeline_vertical_strip<R>(ui: &Ui, output: &egui::scroll_area::ScrollAreaOutput<R>) {
    let inner = output.inner_rect;
    let content_height = output.content_size.y;
    let Some(hit_knob) = vertical_knob_rect(inner, content_height, output.state.offset.y) else {
        return;
    };
    let response = ui.interact(
        hit_knob,
        output.id.with("timeline-vertical-knob"),
        Sense::click_and_drag(),
    );

    let max_offset = (content_height - inner.height()).max(0.);
    let travel = (inner.height() - hit_knob.height()).max(0.);
    let mut offset_y = output.state.offset.y;
    if response.dragged() && travel > 0. {
        let delta = response.drag_delta().y * max_offset / travel;
        if delta != 0. {
            offset_y = (offset_y + delta).clamp(0., max_offset);
            if let Some(mut state) = egui::scroll_area::State::load(ui.ctx(), output.id) {
                state.offset.y = offset_y;
                state.store(ui.ctx(), output.id);
            }
            ui.ctx().request_repaint();
        }
    }

    let current_knob = vertical_knob_rect(inner, content_height, offset_y).unwrap_or(hit_knob);
    let strip = Rect::from_min_max(
        egui::pos2(inner.right() - SCROLLER_STRIP_WIDTH, inner.top()),
        egui::pos2(inner.right(), inner.bottom()),
    );
    let mut tracks: Vec<Rect> = Vec::new();
    let above = Rect::from_min_max(
        strip.left_top(),
        egui::pos2(strip.right(), current_knob.top()),
    );
    if above.height() > 0.5 {
        tracks.push(above);
    }
    let below = Rect::from_min_max(
        egui::pos2(strip.left(), current_knob.bottom()),
        strip.right_bottom(),
    );
    if below.height() > 0.5 {
        tracks.push(below);
    }
    let left_sliver = Rect::from_min_max(
        egui::pos2(strip.left(), current_knob.top()),
        egui::pos2(current_knob.left(), current_knob.bottom()),
    );
    if left_sliver.width() > 0.5 {
        tracks.push(left_sliver);
    }
    let right_sliver = Rect::from_min_max(
        egui::pos2(current_knob.right(), current_knob.top()),
        egui::pos2(strip.right(), current_knob.bottom()),
    );
    if right_sliver.width() > 0.5 {
        tracks.push(right_sliver);
    }
    let pressed = ui.input(|input| input.pointer.primary_pressed());
    let pointer = ui.input(|input| input.pointer.interact_pos());
    for (index, track) in tracks.iter().enumerate() {
        let response = ui.interact(
            *track,
            output.id.with(("timeline-vertical-track", index)),
            Sense::click_and_drag(),
        );
        if pressed
            && response.is_pointer_button_down_on()
            && let Some(pointer) = pointer
        {
            let page = inner.height();
            let target = (offset_y
                + if pointer.y < current_knob.center().y {
                    -page
                } else {
                    page
                })
            .clamp(0., max_offset);
            if target != offset_y {
                offset_y = target;
                if let Some(mut state) = egui::scroll_area::State::load(ui.ctx(), output.id) {
                    state.offset.y = target;
                    state.store(ui.ctx(), output.id);
                }
                ui.ctx().request_repaint();
            }
        }
    }

    if let Some(knob) = vertical_knob_rect(inner, content_height, offset_y) {
        let fill = timeline_vertical_knob_fill(ui, &response, knob);
        ui.painter()
            .rect_filled(knob, egui::CornerRadius::same(3), fill);
    }
}

fn persistent_timeline_strips<R>(ui: &Ui, output: &egui::scroll_area::ScrollAreaOutput<R>) {
    persistent_timeline_vertical_strip(ui, output);
    persistent_timeline_horizontal_strip(ui, output);
}

#[cfg(test)]
mod tests {
    use super::{
        PersistentVertical, SCROLLER_KNOB_THICKNESS, SCROLLER_STRIP_WIDTH,
        TIMELINE_MIN_THUMB_WIDTH, TIMELINE_TRACK_BOTTOM, TIMELINE_TRACK_HEIGHT,
        TIMELINE_TRACK_INSET,
    };
    use eframe::egui::{self, Color32, Event, PointerButton, RawInput, Rect, Shape, pos2, vec2};
    use std::cell::Cell;

    struct Probe {
        inner: Rect,
        offset: f32,
        knob: Rect,
        fill: Color32,
    }

    fn over_white(color: Color32) -> u16 {
        u16::from(color.r()) + 255 - u16::from(color.a())
    }

    fn run(ctx: &egui::Context, pass: u64, events: Vec<Event>, probe: &Cell<Option<Probe>>) {
        run_area(ctx, pass, events, probe, false);
    }

    fn run_both(ctx: &egui::Context, pass: u64, events: Vec<Event>, probe: &Cell<Option<Probe>>) {
        run_area(ctx, pass, events, probe, true);
    }

    fn run_area(
        ctx: &egui::Context,
        pass: u64,
        events: Vec<Event>,
        probe: &Cell<Option<Probe>>,
        both: bool,
    ) {
        let output = ctx.run(
            RawInput {
                time: Some(pass as f64 / 60.),
                screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(240., 160.))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let area = if both {
                        PersistentVertical::both()
                    } else {
                        PersistentVertical::new()
                    };
                    let output = area
                        .id_salt("persistent-scroll-test")
                        .auto_shrink([false, false])
                        .max_height(80.)
                        .show(ui, |ui| {
                            ui.add_space(400.);
                        });
                    probe.set(Some(Probe {
                        inner: output.inner_rect,
                        offset: output.state.offset.y,
                        knob: Rect::NOTHING,
                        fill: Color32::TRANSPARENT,
                    }));
                });
            },
        );
        let knob = output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                Shape::Rect(rect)
                    if (rect.rect.width() - SCROLLER_KNOB_THICKNESS).abs() < 0.1
                        && rect.fill.a() > 0 =>
                {
                    Some((rect.rect, rect.fill))
                }
                _ => None,
            });
        if let Some((rect, fill)) = knob {
            let mut value = probe.take().expect("probe");
            value.knob = rect;
            value.fill = fill;
            probe.set(Some(value));
        }
    }

    fn probe(cell: &Cell<Option<Probe>>) -> Probe {
        cell.take().expect("probe")
    }

    struct TimelineProbe {
        inner: Rect,
        content_size: egui::Vec2,
        offset_x: f32,
    }

    fn run_timeline(
        ctx: &egui::Context,
        pass: u64,
        events: Vec<Event>,
        probe: &Cell<Option<TimelineProbe>>,
    ) {
        let _ = ctx.run(
            RawInput {
                time: Some(pass as f64 / 60.),
                screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(240., 160.))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let output = PersistentVertical::both()
                        .id_salt("timeline-horizontal-test")
                        .auto_shrink([false, false])
                        .max_height(80.)
                        .show(ui, |ui| {
                            ui.set_min_width(600.);
                            ui.add_space(400.);
                        });
                    probe.set(Some(TimelineProbe {
                        inner: output.inner_rect,
                        content_size: output.content_size,
                        offset_x: output.state.offset.x,
                    }));
                });
            },
        );
    }

    #[test]
    fn timeline_horizontal_track_uses_the_original_geometry_and_drag_position() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let cell = Cell::new(None);
        run_timeline(&ctx, 0, Vec::new(), &cell);
        let idle = cell.take().expect("timeline probe");
        assert!(
            idle.content_size.x >= 600.,
            "content {}",
            idle.content_size.x
        );
        assert!(idle.content_size.x > idle.inner.width());
        assert_eq!(idle.offset_x, 0.);

        let track = Rect::from_min_max(
            pos2(
                idle.inner.left() + TIMELINE_TRACK_INSET,
                idle.inner.bottom() - TIMELINE_TRACK_BOTTOM - TIMELINE_TRACK_HEIGHT,
            ),
            pos2(
                idle.inner.right() - TIMELINE_TRACK_INSET,
                idle.inner.bottom() - TIMELINE_TRACK_BOTTOM,
            ),
        );
        assert_eq!(track.height(), 10.);
        let thumb_width = (track.width() * idle.inner.width() / idle.content_size.x)
            .max(TIMELINE_MIN_THUMB_WIDTH)
            .min(track.width());
        assert!(thumb_width >= TIMELINE_MIN_THUMB_WIDTH);

        let point = pos2(track.right() - 2., track.center().y);
        run_timeline(
            &ctx,
            1,
            vec![
                Event::PointerMoved(point),
                Event::PointerButton {
                    pos: point,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &cell,
        );
        let _ = cell.take();
        run_timeline(
            &ctx,
            2,
            vec![Event::PointerButton {
                pos: point,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let moved = cell.take().expect("moved timeline probe");
        assert!(
            moved.offset_x > (moved.content_size.x - moved.inner.width()) * 0.8,
            "a press near the track's end should move near the end, got {}",
            moved.offset_x
        );
    }

    #[test]
    fn persistent_scrollbar_strip_press_keeps_the_knob_idle_and_pages() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let cell = Cell::new(None);

        run(&ctx, 0, Vec::new(), &cell);
        let idle = probe(&cell);
        let expected_idle = over_white(
            crate::theme::Tokens::from_context(&ctx)
                .muted_foreground
                .gamma_multiply(0.55),
        );
        assert!(
            (expected_idle.saturating_sub(2)..=expected_idle + 2).contains(&over_white(idle.fill)),
            "idle knob"
        );
        assert_eq!(idle.offset, 0.);

        // A press in the track below the knob (at the strip's left edge, outside
        // egui's 6 pt bar) must leave the knob at its idle alpha and page.
        let strip_left = idle.inner.right() - SCROLLER_STRIP_WIDTH + 0.5;
        let point = pos2(strip_left, idle.knob.bottom() + 8.);
        run(
            &ctx,
            1,
            vec![
                Event::PointerMoved(point),
                Event::PointerButton {
                    pos: point,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &cell,
        );
        let pressed = probe(&cell);
        assert_eq!(
            over_white(pressed.fill),
            over_white(idle.fill),
            "a strip press must not darken the knob"
        );

        run(
            &ctx,
            2,
            vec![Event::PointerButton {
                pos: point,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let paged = probe(&cell);
        assert!(
            paged.offset >= idle.inner.height() - 0.5,
            "one page down, got {}",
            paged.offset
        );
    }

    #[test]
    fn persistent_scrollbar_sliver_beside_the_knob_pages() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let cell = Cell::new(None);
        run(&ctx, 0, Vec::new(), &cell);
        let idle = probe(&cell);

        // Inside the 11 pt strip, outside the 6 pt knob, level with the knob.
        let point = pos2(idle.knob.left() - 1., idle.knob.center().y);
        assert!(point.x > idle.inner.right() - SCROLLER_STRIP_WIDTH);
        run(
            &ctx,
            1,
            vec![
                Event::PointerMoved(point),
                Event::PointerButton {
                    pos: point,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &cell,
        );
        let _ = probe(&cell);
        run(
            &ctx,
            2,
            vec![Event::PointerButton {
                pos: point,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let paged = probe(&cell);
        assert!(paged.offset > 0., "the sliver beside the knob pages");
    }

    #[test]
    fn persistent_scrollbar_keeps_knob_drag_and_wheel() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let cell = Cell::new(None);
        run(&ctx, 0, Vec::new(), &cell);
        let idle = probe(&cell);

        // Dragging the knob still scrolls through egui's own scroll-bar drag.
        let start = idle.knob.center();
        let end = pos2(start.x, start.y + 20.);
        run(&ctx, 1, vec![Event::PointerMoved(start)], &cell);
        let _ = probe(&cell);
        run(
            &ctx,
            2,
            vec![Event::PointerButton {
                pos: start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let _ = probe(&cell);
        run(&ctx, 3, vec![Event::PointerMoved(end)], &cell);
        let dragged = probe(&cell);
        assert!(dragged.offset > 0., "dragging the knob scrolls");
        run(
            &ctx,
            4,
            vec![Event::PointerButton {
                pos: end,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let _ = probe(&cell);

        // The wheel still scrolls (drag-to-pan is off, wheel stays on).
        let hover = idle.inner.center();
        run(&ctx, 5, vec![Event::PointerMoved(hover)], &cell);
        let before = probe(&cell);
        run(
            &ctx,
            6,
            vec![Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: vec2(0., -3.),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let wheeled = probe(&cell);
        assert!(wheeled.offset > before.offset, "the wheel still scrolls");
    }

    struct NestedProbe {
        outer: Rect,
        inner: Rect,
        outer_offset: f32,
        inner_offset: f32,
    }

    fn run_nested(
        ctx: &egui::Context,
        pass: u64,
        events: Vec<Event>,
        probe: &Cell<Option<NestedProbe>>,
    ) -> Vec<(Rect, Color32)> {
        let output = ctx.run(
            RawInput {
                time: Some(pass as f64 / 60.),
                screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(240., 200.))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut inner_rect = Rect::NOTHING;
                    let mut inner_offset = 0.;
                    let outer = PersistentVertical::new()
                        .id_salt("nested-outer")
                        .auto_shrink([false, false])
                        .max_height(120.)
                        .show(ui, |ui| {
                            ui.add_space(10.);
                            let inner = PersistentVertical::new()
                                .id_salt("nested-inner")
                                .auto_shrink([false, false])
                                .max_height(60.)
                                .show(ui, |ui| {
                                    ui.add_space(200.);
                                });
                            inner_rect = inner.inner_rect;
                            inner_offset = inner.state.offset.y;
                            ui.add_space(200.);
                        });
                    probe.set(Some(NestedProbe {
                        outer: outer.inner_rect,
                        inner: inner_rect,
                        outer_offset: outer.state.offset.y,
                        inner_offset,
                    }));
                });
            },
        );
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                Shape::Rect(rect)
                    if (rect.rect.width() - SCROLLER_KNOB_THICKNESS).abs() < 0.1
                        && rect.fill.a() > 0 =>
                {
                    Some((rect.rect, rect.fill))
                }
                _ => None,
            })
            .collect()
    }

    fn nested_knobs(
        knobs: &[(Rect, Color32)],
        probe: &NestedProbe,
    ) -> ((Rect, Color32), (Rect, Color32)) {
        let inner = knobs
            .iter()
            .find(|(rect, _)| probe.inner.contains_rect(*rect))
            .copied()
            .expect("inner knob");
        let outer = knobs
            .iter()
            .find(|(rect, _)| !probe.inner.contains_rect(*rect))
            .copied()
            .expect("outer knob");
        (inner, outer)
    }

    #[test]
    fn nested_scrollbar_keeps_the_inner_knob() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let cell = Cell::new(None);
        let knobs = run_nested(&ctx, 0, Vec::new(), &cell);
        let idle = cell.take().expect("idle probe");
        let (inner_knob, outer_knob) = nested_knobs(&knobs, &idle);
        let idle_inner = over_white(inner_knob.1);
        let idle_outer = over_white(outer_knob.1);

        // Hovering the inner knob must darken the inner knob only.
        let center = inner_knob.0.center();
        let knobs = run_nested(&ctx, 1, vec![Event::PointerMoved(center)], &cell);
        let hovered = cell.take().expect("hover probe");
        let (inner_hover, outer_hover) = nested_knobs(&knobs, &hovered);
        assert!(
            (120..=130).contains(&over_white(inner_hover.1)),
            "inner hover {}",
            over_white(inner_hover.1)
        );
        assert_eq!(over_white(outer_hover.1), idle_outer, "outer stays idle");
        assert_ne!(over_white(inner_hover.1), idle_inner);

        // Dragging the inner knob scrolls the inner area, not the outer page.
        let _ = run_nested(&ctx, 2, vec![Event::PointerMoved(center)], &cell);
        let _ = cell.take();
        let _ = run_nested(
            &ctx,
            3,
            vec![Event::PointerButton {
                pos: center,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let _ = cell.take();
        let moved = pos2(center.x, center.y + 20.);
        let _ = run_nested(&ctx, 4, vec![Event::PointerMoved(moved)], &cell);
        let dragged = cell.take().expect("drag probe");
        assert!(dragged.inner_offset > 0., "inner knob drag scrolls inner");
        assert_eq!(dragged.outer_offset, 0., "the outer page stays put");
        let _ = run_nested(
            &ctx,
            5,
            vec![Event::PointerButton {
                pos: moved,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let _ = cell.take();
    }

    #[test]
    fn nested_scrollbar_outer_track_pages_the_outer_page() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let cell = Cell::new(None);
        let _ = run_nested(&ctx, 0, Vec::new(), &cell);
        let idle = cell.take().expect("idle probe");
        let point = pos2(idle.outer.right() - 5., idle.inner.bottom() + 20.);
        assert!(idle.outer.contains(point) && !idle.inner.contains(point));
        let _ = run_nested(
            &ctx,
            1,
            vec![
                Event::PointerMoved(point),
                Event::PointerButton {
                    pos: point,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &cell,
        );
        let _ = cell.take();
        let _ = run_nested(
            &ctx,
            2,
            vec![Event::PointerButton {
                pos: point,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let paged = cell.take().expect("paged probe");
        assert!(
            paged.outer_offset >= idle.outer.height() - 0.5,
            "outer track pages the outer page, got {}",
            paged.outer_offset
        );
        assert_eq!(paged.inner_offset, 0.);
    }

    #[test]
    fn nested_scrollbar_inner_track_and_wheel_stay_inner() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let cell = Cell::new(None);
        let _ = run_nested(&ctx, 0, Vec::new(), &cell);
        let idle = cell.take().expect("idle probe");
        let point = pos2(idle.inner.right() - 5., idle.inner.bottom() - 5.);
        let _ = run_nested(
            &ctx,
            1,
            vec![
                Event::PointerMoved(point),
                Event::PointerButton {
                    pos: point,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &cell,
        );
        let _ = cell.take();
        let _ = run_nested(
            &ctx,
            2,
            vec![Event::PointerButton {
                pos: point,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let paged = cell.take().expect("paged probe");
        assert!(paged.inner_offset >= idle.inner.height() - 0.5);
        assert_eq!(paged.outer_offset, 0.);

        // The wheel over the inner list stays with the inner list.
        let center = idle.inner.center();
        let _ = run_nested(&ctx, 3, vec![Event::PointerMoved(center)], &cell);
        let before = cell.take().expect("before wheel");
        let _ = run_nested(
            &ctx,
            4,
            vec![Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: vec2(0., -3.),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let wheeled = cell.take().expect("wheel probe");
        assert!(
            wheeled.inner_offset > before.inner_offset,
            "inner wheel scrolls"
        );
        assert_eq!(wheeled.outer_offset, 0.);
    }

    #[test]
    fn persistent_both_vertical_strip_pages_the_vertical_axis() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let cell = Cell::new(None);
        run_both(&ctx, 0, Vec::new(), &cell);
        let idle = probe(&cell);
        assert_eq!(idle.offset, 0.);

        let point = pos2(
            idle.inner.right() - SCROLLER_STRIP_WIDTH + 0.5,
            idle.knob.bottom() + 8.,
        );
        run_both(
            &ctx,
            1,
            vec![
                Event::PointerMoved(point),
                Event::PointerButton {
                    pos: point,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &cell,
        );
        let _ = probe(&cell);
        run_both(
            &ctx,
            2,
            vec![Event::PointerButton {
                pos: point,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let paged = probe(&cell);
        assert!(
            paged.offset >= idle.inner.height() - 0.5,
            "the both() vertical strip pages, got {}",
            paged.offset
        );
    }

    #[test]
    fn persistent_both_vertical_strip_keeps_knob_drag() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let cell = Cell::new(None);
        run_both(&ctx, 0, Vec::new(), &cell);
        let idle = probe(&cell);
        let start = idle.knob.center();
        let end = pos2(start.x, start.y + 20.);
        run_both(&ctx, 1, vec![Event::PointerMoved(start)], &cell);
        let _ = probe(&cell);
        run_both(
            &ctx,
            2,
            vec![Event::PointerButton {
                pos: start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let _ = probe(&cell);
        run_both(&ctx, 3, vec![Event::PointerMoved(end)], &cell);
        let dragged = probe(&cell);
        assert!(dragged.offset > 0., "dragging the vertical knob scrolls");
        run_both(
            &ctx,
            4,
            vec![Event::PointerButton {
                pos: end,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &cell,
        );
        let _ = probe(&cell);
    }

    fn run_timeline_full(
        ctx: &egui::Context,
        pass: u64,
        events: Vec<Event>,
    ) -> (egui::Vec2, Vec<(Rect, Color32)>) {
        let mut offset = egui::Vec2::ZERO;
        let output = ctx.run(
            RawInput {
                time: Some(pass as f64 / 60.),
                screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(240., 160.))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let out = PersistentVertical::both()
                        .id_salt("timeline-shapes-test")
                        .auto_shrink([false, false])
                        .max_height(80.)
                        .show(ui, |ui| {
                            ui.set_min_width(600.);
                            ui.add_space(400.);
                        });
                    offset = out.state.offset;
                });
            },
        );
        let rects = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                Shape::Rect(rect) if rect.fill.a() > 0 => Some((rect.rect, rect.fill)),
                _ => None,
            })
            .collect();
        (offset, rects)
    }

    #[test]
    fn timeline_vertical_knob_matches_the_shared_persistent_capsule() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let cell = Cell::new(None);
        run(&ctx, 0, Vec::new(), &cell);
        let normal = probe(&cell);

        let (offset, rects) = run_timeline_full(&ctx, 0, Vec::new());
        assert_eq!(offset, egui::Vec2::ZERO);
        let (inner_w, inner_h) = (150.0_f32, 80.0_f32);
        let _ = (inner_w, inner_h);
        // Find the vertical 6 pt knob in the timeline pass.
        let timeline_knob = rects
            .iter()
            .find(|(rect, _)| (rect.width() - SCROLLER_KNOB_THICKNESS).abs() < 0.1)
            .copied()
            .expect("timeline vertical knob");
        assert_eq!(
            timeline_knob.1, normal.fill,
            "timeline vertical capsule must use the shared translucent knob fill"
        );
    }

    #[test]
    fn timeline_horizontal_thumb_tracks_the_drag_in_the_same_pass() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let _ = run_timeline_full(&ctx, 0, Vec::new());
        let (_, idle_rects) = run_timeline_full(&ctx, 1, Vec::new());
        let track_rect = idle_rects
            .iter()
            .find(|(rect, _)| (rect.height() - TIMELINE_TRACK_HEIGHT).abs() < 0.1)
            .map(|(rect, _)| *rect)
            .expect("horizontal track");
        let (offset_after_press, press_rects) = {
            let press = pos2(track_rect.left() + 80., track_rect.center().y);
            let _ = run_timeline_full(&ctx, 2, vec![Event::PointerMoved(press)]);
            run_timeline_full(
                &ctx,
                3,
                vec![Event::PointerButton {
                    pos: press,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            )
        };
        let press_thumb = press_rects
            .iter()
            .find(|(rect, _)| {
                (rect.height() - TIMELINE_TRACK_HEIGHT).abs() < 0.1
                    && (rect.width() - track_rect.width()).abs() > 0.5
            })
            .map(|(rect, _)| *rect)
            .expect("horizontal thumb after press");
        let moved = pos2(
            press_thumb.left() + press_thumb.width() / 2. + 30.,
            press_thumb.center().y,
        );
        let (offset, moved_rects) = run_timeline_full(&ctx, 4, vec![Event::PointerMoved(moved)]);
        assert!(offset.x > offset_after_press.x);
        let thumb = moved_rects
            .iter()
            .find(|(rect, _)| {
                (rect.height() - TIMELINE_TRACK_HEIGHT).abs() < 0.1
                    && (rect.width() - track_rect.width()).abs() > 0.5
            })
            .map(|(rect, _)| *rect)
            .expect("horizontal thumb after move");
        assert!(
            (thumb.center().x - moved.x).abs() < 2.0,
            "thumb center {} should follow pointer {} in the same pass",
            thumb.center().x,
            moved.x
        );
    }

    fn run_nested_vertical_probe(ctx: &egui::Context, events: Vec<egui::Event>) -> (f32, egui::Id) {
        let mut inner_right = 0.0f32;
        let mut state_id = egui::Id::NULL;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400., 300.),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt("outer-horizontal-probe")
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                        )
                        .auto_shrink([false, false])
                        .max_height(280.)
                        .show(ui, |ui| {
                            ui.set_min_width(900.);
                            let out = PersistentVertical::new()
                                .id_salt("inner-vertical-probe")
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                )
                                .max_height(250.)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.set_min_width(900.);
                                    for _ in 0..40 {
                                        ui.allocate_exact_size(
                                            egui::vec2(800., 24.),
                                            egui::Sense::hover(),
                                        );
                                    }
                                });
                            inner_right = out.inner_rect.right();
                            state_id = out.id;
                        });
                });
            },
        );
        (inner_right, state_id)
    }

    #[test]
    fn vertical_strip_inside_horizontal_scroll_stays_on_visible_edge() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut inner_right = 0.0f32;
        let mut state_id = egui::Id::NULL;
        for _ in 0..3 {
            let (r, id) = run_nested_vertical_probe(&ctx, Vec::new());
            inner_right = r;
            state_id = id;
        }
        assert!(
            inner_right > 800.,
            "inner_rect expanded to content width: {inner_right}"
        );

        let before = egui::scroll_area::State::load(&ctx, state_id)
            .unwrap()
            .offset
            .y;
        let click = egui::pos2(392.0 - 4.0, 235.0);
        let (_, _) = run_nested_vertical_probe(
            &ctx,
            vec![egui::Event::PointerButton {
                pos: click,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let after = egui::scroll_area::State::load(&ctx, state_id)
            .unwrap()
            .offset
            .y;
        assert!(
            after > before,
            "track press did not page inner vertical scroll: {before} -> {after}"
        );
    }
}
