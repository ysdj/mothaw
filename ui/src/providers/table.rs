use super::{Value, table_selected_ink, text};
use crate::kit::RowSelection;
use crate::theme::ThemeTokens;
use eframe::egui::{self, Color32, Key, Modifiers, Rect, Response, Ui};
use std::collections::BTreeSet;

use std::sync::{Arc, Weak};

#[derive(Default)]
pub(super) struct ModelIndex {
    source: Weak<Value>,
    provider: String,
    query: String,
    media: super::filter::MediaFilter,
    data: Arc<ModelList>,
}

pub(super) enum ModelRow {
    Group(String),
    Item(usize),
}

#[derive(Default)]
pub(super) struct ModelList {
    pub rows: Vec<ModelRow>,
    pub ids: Vec<String>,
    pub hidden_media: super::filter::HiddenMediaCounts,
    pub error: Option<String>,
}

impl ModelIndex {
    pub fn get(
        &mut self,
        snapshot: &Arc<Value>,
        provider: &Value,
        query: &super::filter::ModelFilter,
        slots: &[super::projection::KeySlot],
        media: super::filter::MediaFilter,
    ) -> Arc<ModelList> {
        let source = Arc::downgrade(snapshot);
        let provider_id = text(&provider["id"]);
        if self.source.ptr_eq(&source)
            && self.provider == provider_id
            && self.query == query.text
            && self.media == media
        {
            return self.data.clone();
        }
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        let mut positions = std::collections::HashMap::new();
        let models = provider["models"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut data = ModelList::default();
        data.error = query.error().map(str::to_owned);
        for (index, model) in models.iter().enumerate() {
            if !media.includes(model) {
                data.hidden_media.add(model);
                continue;
            }
            match query.matches(provider, model) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    data.error = Some(error);
                    groups.clear();
                    break;
                }
            }
            let group = super::projection::model_group_id(model, slots);
            let position = *positions.entry(group.clone()).or_insert_with(|| {
                groups.push((group, Vec::new()));
                groups.len() - 1
            });
            groups[position].1.push(index);
        }
        groups.sort_by_key(|(key, _)| {
            if key.is_empty() {
                return 0;
            }
            key.strip_prefix("custom:")
                .and_then(|id| slots.iter().position(|slot| slot.id == id))
                .map_or(usize::MAX, |position| position + 1)
        });
        for (group, items) in groups {
            data.rows.push(ModelRow::Group(group));
            for index in items {
                data.ids.push(text(&models[index]["id"]).to_owned());
                data.rows.push(ModelRow::Item(index));
            }
        }
        self.source = source;
        self.provider = provider_id.to_owned();
        self.query = query.text.clone();
        self.media = media;
        self.data = Arc::new(data);
        self.data.clone()
    }
}

#[derive(Default)]
pub(crate) struct Selection {
    pub selected: BTreeSet<String>,
    active: String,
    anchor: String,
    reveal: bool,
}

impl Selection {
    pub fn row_selection(&self, id: &str) -> RowSelection {
        if !self.selected.contains(id) {
            RowSelection::None
        } else if self.active == id {
            RowSelection::Current
        } else {
            RowSelection::Selected
        }
    }

    pub fn reveal_active(&mut self) {
        self.reveal = !self.active.is_empty();
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn sync(&mut self, current: &str) {
        if self.active != current {
            self.selected.clear();
            if !current.is_empty() {
                self.selected.insert(current.to_owned());
            }
            self.active = current.to_owned();
            self.anchor.clone_from(&self.active);
            self.reveal = !current.is_empty();
        }
    }

    pub fn click(&mut self, order: &[String], id: &str, modifiers: Modifiers) -> String {
        let extend = modifiers.shift && order.contains(&self.anchor);
        self.selected = super::model_selection_after_click(
            order,
            &self.selected,
            &self.anchor,
            id,
            modifiers.command || modifiers.ctrl,
            extend,
        );
        self.active = if self.selected.contains(id) {
            id.to_owned()
        } else {
            order
                .iter()
                .find(|key| self.selected.contains(*key))
                .cloned()
                .unwrap_or_default()
        };
        if !extend {
            self.anchor.clone_from(&self.active);
        }
        self.reveal = true;
        self.active.clone()
    }

    fn key(&mut self, order: &[String], key: Key, modifiers: Modifiers) {
        let index = order.iter().position(|id| *id == self.active);
        if key == Key::A {
            self.selected = order.iter().cloned().collect();
            if index.is_none() {
                self.active.clone_from(&order[0]);
                self.anchor.clone_from(&self.active);
            }
            return;
        }
        let target = match key {
            Key::Home => 0,
            Key::End => order.len() - 1,
            Key::ArrowUp => index.unwrap_or(0).saturating_sub(1),
            Key::ArrowDown => index.map_or(0, |i| (i + 1).min(order.len() - 1)),
            _ => return,
        };
        // AppKit anchors Shift-Home/End at the opposite edge of the selection.
        if modifiers.shift && matches!(key, Key::Home | Key::End) {
            let mut selected = order.iter().filter(|id| self.selected.contains(*id));
            if let Some(anchor) = if key == Key::Home {
                selected.next_back()
            } else {
                selected.next()
            } {
                self.anchor.clone_from(anchor);
            }
        }
        self.click(
            order,
            &order[target],
            Modifiers {
                shift: modifiers.shift,
                ..Default::default()
            },
        );
    }

    pub fn keyboard(
        &mut self,
        ui: &Ui,
        order: &[String],
        salt: impl std::hash::Hash,
    ) -> Option<String> {
        self.navigate(ui, order, salt, true)
    }

    pub fn keyboard_single(
        &mut self,
        ui: &Ui,
        order: &[String],
        salt: impl std::hash::Hash,
    ) -> Option<String> {
        self.navigate(ui, order, salt, false)
    }

    fn navigate(
        &mut self,
        ui: &Ui,
        order: &[String],
        salt: impl std::hash::Hash,
        multiple: bool,
    ) -> Option<String> {
        self.selected.retain(|id| order.contains(id));
        let focus = ui.interact(
            ui.clip_rect(),
            ui.make_persistent_id(("table-focus", salt)),
            egui::Sense::focusable_noninteractive(),
        );
        if !focus.has_focus() || order.is_empty() {
            return None;
        }
        let mut handled = false;
        ui.input_mut(|input| {
            input.events.retain(|event| {
                let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                else {
                    return true;
                };
                let all = multiple
                    && *key == Key::A
                    && (modifiers.command || modifiers.ctrl)
                    && !modifiers.shift;
                if modifiers.alt
                    || !(all || matches!(key, Key::ArrowUp | Key::ArrowDown | Key::Home | Key::End))
                {
                    return true;
                }
                self.key(
                    order,
                    *key,
                    if multiple {
                        *modifiers
                    } else {
                        Modifiers::NONE
                    },
                );
                handled = true;
                false
            })
        });
        if handled {
            ui.memory_mut(|mem| mem.move_focus(egui::FocusDirection::None));
            Some(self.active.clone())
        } else {
            None
        }
    }

    /// Target a row outside the virtual viewport without building the intervening widgets.
    pub fn reveal_virtual(&mut self, ui: &Ui, order: &[String], first: usize, height: f32) {
        self.reveal_mapped(ui, first, height, |active| {
            order.iter().position(|key| key == active)
        });
    }

    pub fn reveal_mapped(
        &mut self,
        ui: &Ui,
        first: usize,
        height: f32,
        locate: impl FnOnce(&str) -> Option<usize>,
    ) {
        if std::mem::take(&mut self.reveal)
            && let Some(index) = locate(&self.active)
        {
            let top =
                ui.max_rect().left_top() + egui::vec2(0., (index as f32 - first as f32) * height);
            ui.scroll_to_rect_animation(
                Rect::from_min_size(top, egui::vec2(ui.available_width(), height)),
                None,
                egui::style::ScrollAnimation::none(),
            );
        }
    }

    pub fn row(
        &mut self,
        ui: &Ui,
        response: &Response,
        id: &str,
        salt: impl std::hash::Hash,
    ) -> bool {
        if self.reveal && self.active == id {
            response.scroll_to_me_animation(None, egui::style::ScrollAnimation::none());
            self.reveal = false;
        }
        if response.clicked() {
            let focus = ui.make_persistent_id(("table-focus", salt));
            ui.memory_mut(|mem| mem.request_focus(focus));
        }
        response.clicked()
    }
}

/// Keep one height per virtual list, including group headers. On a phone the
/// upstream and public names share the same column instead of two tiny cells.
pub(super) struct ModelColumns {
    width: f32,
    names: f32,
    split: Option<f32>,
}

impl ModelColumns {
    pub fn new(width: f32, widest_rate: f32, english: bool) -> Self {
        let min_rate: f32 = if english && width >= 430. { 88. } else { 50. };
        let rate = min_rate
            .max(widest_rate.ceil() + 10. + crate::scroll::SCROLLER_STRIP_WIDTH)
            .min(width * 0.4);
        let names = width - rate;
        let split = (width >= 300.).then(|| (names * 0.5 + 8.).round());
        Self {
            width,
            names,
            split,
        }
    }

    pub fn stack_names(mut self, stack: bool) -> Self {
        if stack {
            self.split = None;
        }
        self
    }

    pub fn row_height(&self) -> f32 {
        if self.split.is_some() {
            crate::kit::TABLE_ROW_HEIGHT
        } else {
            42.
        }
    }

    pub fn header(&self, ui: &mut Ui, english: bool) {
        let rate = self.width - self.names;
        if let Some(first) = self.split {
            let labels = if english {
                [
                    "Upstream model",
                    "Public model",
                    if self.width < 430. {
                        "×"
                    } else {
                        "Multiplier"
                    },
                ]
            } else {
                ["上游模型", "公开模型", "倍率"]
            };
            crate::kit::table_header(
                ui,
                self.width,
                labels.into_iter().zip([first, self.names - first, rate]),
            );
        } else {
            let title = if english { "Model" } else { "上游 / 公开" };
            crate::kit::table_header(ui, self.width, [(title, self.names), ("×", rate)]);
        }
    }

    pub fn cells(
        &self,
        ui: &Ui,
        row: &Response,
        upstream: &str,
        public: &str,
        rate: &str,
        ink: Color32,
    ) {
        let rect = row.rect;
        let end = rect.left() + self.names;
        if let Some(first) = self.split {
            let middle = rect.left() + first;
            cell(ui, row, rect.left() + 16., middle, upstream, ink);
            cell(ui, row, middle + 8., end, public, ink);
        } else {
            let name_rect = Rect::from_x_y_ranges((rect.left() + 10.)..=end - 4., rect.y_range());
            let (top, bottom) = name_rect.split_top_bottom_at_y(rect.center().y);
            let mut elided = false;
            let secondary_ink = if crate::mobile::active(ui.ctx()) {
                ui.tokens().muted_foreground
            } else {
                ink
            };
            for (line, value, font, line_ink) in [
                (top, upstream, crate::medium_font(crate::UI_FONT_SIZE), ink),
                (
                    bottom,
                    public,
                    egui::FontId::proportional(crate::UI_TIP_FONT_SIZE),
                    secondary_ink,
                ),
            ] {
                elided |= crate::kit::truncated_line(ui, line, value, font, line_ink);
            }
            if elided && row.hover_pos().is_some_and(|p| name_rect.contains(p)) {
                row.clone()
                    .on_hover_text_at_pointer(format!("{upstream}\n{public}"));
            }
        }
        if !rate.is_empty() {
            let right = rect.right() - crate::scroll::SCROLLER_STRIP_WIDTH - 2.;
            let area = Rect::from_x_y_ranges((end + 6.)..=right, rect.y_range());
            if crate::kit::aligned_line(
                ui,
                area,
                rate,
                egui::FontId::proportional(crate::UI_FONT_SIZE),
                ink,
                egui::Align::RIGHT,
            ) && row.hover_pos().is_some_and(|p| area.contains(p))
            {
                row.clone().on_hover_text_at_pointer(rate);
            }
        }
    }
}

pub(super) fn key_row(ui: &mut Ui, label: &str, selected: bool, indent: bool) -> Response {
    let (rect, response) = crate::kit::table_row(
        ui,
        crate::kit::TABLE_ROW_HEIGHT,
        RowSelection::single(selected),
        label,
    );
    let x = rect.left() + if indent { 16. } else { 8. };
    cell(
        ui,
        &response,
        x,
        rect.right(),
        label,
        table_selected_ink(ui, selected),
    );
    response
}

pub(super) fn cell(ui: &Ui, row: &Response, x: f32, end: f32, value: &str, ink: Color32) {
    if !ui.is_rect_visible(row.rect) || value.is_empty() || end <= x + 8. {
        return;
    }
    let rect = Rect::from_x_y_ranges(x..=end - 8., row.rect.y_range());
    if crate::kit::truncated_line(
        ui,
        rect,
        value,
        egui::FontId::proportional(crate::UI_FONT_SIZE),
        ink,
    ) && row.hover_pos().is_some_and(|pos| rect.contains(pos))
    {
        row.clone().on_hover_text_at_pointer(value);
    }
}

/// The modifiers that were held for the primary-button click this frame.
///
/// `InputState::modifiers` is the current keyboard state and can already have
/// dropped Shift by the frame a quick press-click-release lands in. The pointer
/// event itself carries the modifiers at the moment of the click.
pub(crate) fn click_modifiers(ui: &Ui) -> Modifiers {
    ui.input(|input| {
        input
            .events
            .iter()
            .rev()
            .find_map(|event| match event {
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers,
                    ..
                } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or(input.modifiers)
    })
}

pub(super) fn ink(ui: &Ui, selected: bool, secondary: bool, alert: bool) -> Color32 {
    if selected {
        super::table_selected_ink(ui, true)
    } else if alert {
        crate::theme::WARNING
    } else if secondary {
        ui.tokens().muted_foreground
    } else {
        table_selected_ink(ui, selected)
    }
}

pub(super) fn model_enabled(model: &Value) -> bool {
    model["model_enabled"]
        .as_bool()
        .unwrap_or(model["enabled"] != false)
}

pub(super) fn needs_attention(model: &Value, english: bool) -> bool {
    let name = text(&model["model_name"]).trim();
    let name = if name.is_empty() {
        text(&model["name"]).trim()
    } else {
        name
    };
    let draft = if english { "New model" } else { "新建模型" };
    model_enabled(model)
        && (model["__validation_issue"] == true
            || name.is_empty()
            || name == draft
            || name
                .strip_prefix(draft)
                .is_some_and(|suffix| suffix.starts_with(' '))
            || (text(&model["litellm_model"]).trim().is_empty()
                && text(&model["upstream_model"]).trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::Selection;
    use crate::kit::RowSelection;
    use eframe::egui::Modifiers;

    fn order() -> Vec<String> {
        ["a", "b", "c", "d"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn keyboard_reveal_reaches_the_last_virtual_row_without_building_the_list() {
        use eframe::egui::{self, RawInput};
        let ctx = egui::Context::default();
        let ids = (0..10000).map(|i| i.to_string()).collect::<Vec<_>>();
        let mut selection = Selection::default();
        selection.sync("9999");
        let mut last = 0;
        for _ in 0..3 {
            let _ = ctx.run_ui(
                RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400., 280.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    ui.spacing_mut().item_spacing.y = 0.;
                    crate::scroll::PersistentVertical::new().show_rows(
                        ui,
                        28.,
                        ids.len(),
                        |ui, rows| {
                            selection.reveal_virtual(ui, &ids, rows.start, 28.);
                            assert!(rows.len() <= 12);
                            last = rows.end;
                            for _ in rows {
                                ui.allocate_space(egui::vec2(100., 28.));
                            }
                        },
                    );
                },
            );
        }
        assert_eq!(last, ids.len());
    }

    #[test]
    fn click_selection_matches_native_toggle_and_range() {
        let ids = order();
        let mut state = Selection::default();
        assert_eq!(state.click(&ids, "a", Modifiers::default()), "a");
        assert_eq!(
            state.click(
                &ids,
                "c",
                Modifiers {
                    shift: true,
                    ..Default::default()
                }
            ),
            "c"
        );
        assert_eq!(
            state.selected.iter().cloned().collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(state.row_selection("a"), RowSelection::Selected);
        assert_eq!(state.row_selection("b"), RowSelection::Selected);
        assert_eq!(state.row_selection("c"), RowSelection::Current);
        assert_eq!(state.row_selection("d"), RowSelection::None);
        assert_eq!(
            state.click(
                &ids,
                "b",
                Modifiers {
                    command: true,
                    ..Default::default()
                }
            ),
            "a"
        );
        assert_eq!(
            state.selected.iter().cloned().collect::<Vec<_>>(),
            ["a", "c"]
        );
        assert_eq!(state.row_selection("a"), RowSelection::Current);
        assert_eq!(state.row_selection("b"), RowSelection::None);
        assert_eq!(state.row_selection("c"), RowSelection::Selected);
    }

    #[test]
    fn table_focus_keeps_a_single_marker_on_the_active_row() {
        use crate::kit;
        use crate::theme::ThemeTokens;
        use eframe::egui;

        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let ids = order();
        let mut state = Selection::default();
        state.sync("a");
        let output = ctx.run_ui(Default::default(), |ui| {
            let focus = ui.make_persistent_id(("table-focus", "models"));
            ui.memory_mut(|mem| mem.request_focus(focus));
            state.keyboard(ui, &ids, "models");
            let (_, response) =
                kit::table_row(ui, kit::TABLE_ROW_HEIGHT, state.row_selection("a"), "A");
            state.row(ui, &response, "a", "models");
            assert!(ui.memory(|mem| mem.has_focus(focus)));
        });
        let primary = ctx.tokens().primary;
        let mut markers = 0;
        for shape in output.shapes {
            if let egui::Shape::Rect(r) = shape.shape {
                assert!(r.stroke.is_empty() || r.stroke.color != primary);
                markers += usize::from(r.fill == primary && r.rect.width() == 3.);
            }
        }
        assert_eq!(markers, 1);
    }

    #[test]
    fn selection_reconcile_drops_missing_rows() {
        let ids = order();
        let mut state = Selection::default();
        state.click(&ids, "c", Modifiers::default());
        state.sync("c");
        state
            .selected
            .retain(|id| ["a", "b"].contains(&id.as_str()));
        assert!(state.selected.is_empty());
    }
}
