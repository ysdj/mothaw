use super::{Value, table_selected_ink, text};
use crate::theme::ThemeTokens;
use eframe::egui::{self, Color32, Key, Modifiers, Rect, Response, Ui};
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct Selection {
    pub selected: BTreeSet<String>,
    active: String,
    anchor: String,
    reveal: bool,
}

impl Selection {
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
                let all =
                    *key == Key::A && (modifiers.command || modifiers.ctrl) && !modifiers.shift;
                if modifiers.alt
                    || !(all || matches!(key, Key::ArrowUp | Key::ArrowDown | Key::Home | Key::End))
                {
                    return true;
                }
                self.key(order, *key, *modifiers);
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
            ui.memory_mut(|mem| mem.request_focus(ui.make_persistent_id(("table-focus", salt))));
            true
        } else {
            false
        }
    }
}

pub(super) fn cell(ui: &Ui, row: &Response, x: f32, end: f32, value: &str, ink: Color32) {
    if !ui.is_rect_visible(row.rect) || value.is_empty() || end <= x + 8. {
        return;
    }
    let rect = Rect::from_x_y_ranges(x..=end - 8., row.rect.y_range());
    let mut job = egui::text::LayoutJob::simple(
        value.to_owned(),
        egui::FontId::proportional(13.),
        ink,
        rect.width(),
    );
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    if galley.elided && row.hover_pos().is_some_and(|pos| rect.contains(pos)) {
        row.clone().on_hover_text_at_pointer(value);
    }
    ui.painter().with_clip_rect(rect).galley(
        egui::pos2(x, rect.center().y - galley.size().y * 0.5),
        galley,
        ink,
    );
}

/// The modifiers that were held for the primary-button click this frame.
///
/// `InputState::modifiers` is the current keyboard state and can already have
/// dropped Shift by the frame a quick press-click-release lands in. The pointer
/// event itself carries the modifiers at the moment of the click.
pub(super) fn click_modifiers(ui: &Ui) -> Modifiers {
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
    use eframe::egui::Modifiers;

    fn order() -> Vec<String> {
        ["a", "b", "c", "d"]
            .into_iter()
            .map(str::to_owned)
            .collect()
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
