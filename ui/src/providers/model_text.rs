use crate::SemiboldText;
use crate::kit;
use crate::settings::native_text_area;
use crate::theme::ThemeTokens;
use eframe::egui::{self, Margin, RichText, Vec2};

use super::routes::model_text_footer;
use super::viewport::ChildViewport;
use super::{Api, Value, json, native_field_label};

#[derive(Clone, Copy)]
pub(super) enum ModelTextKind {
    Description,
    Remark,
}

impl ModelTextKind {
    fn id(self) -> &'static str {
        match self {
            Self::Description => "public-model-description",
            Self::Remark => "upstream-model-remark",
        }
    }
    fn label(self, english: bool) -> &'static str {
        match (self, english) {
            (Self::Description, true) => "Description",
            (Self::Description, false) => "描述",
            (Self::Remark, true) => "Remark",
            (Self::Remark, false) => "备注",
        }
    }
    fn title(self, english: bool) -> &'static str {
        match (self, english) {
            (Self::Description, true) => "Public Model Description",
            (Self::Description, false) => "公开模型描述",
            (Self::Remark, true) => "Upstream Model Remark",
            (Self::Remark, false) => "上游模型备注",
        }
    }
    fn action(self, mut target: Value, value: &str) -> (&'static str, Value) {
        match self {
            Self::Description => (
                "public.model_patch",
                json!({"public_model": target, "changes": {"description": value}}),
            ),
            Self::Remark => {
                target["changes"] = json!({"remark": value});
                ("model.patch", target)
            }
        }
    }
}

#[derive(Default)]
pub(super) struct ModelTextEdit {
    pub(super) value: String,
    pub(super) base: String,
    pub(super) open: bool,
    was_open: bool,
    pending: Option<u64>,
    error: Option<String>,
}

impl ModelTextEdit {
    pub(super) fn reset(&mut self, value: &str) {
        *self = Self {
            value: value.to_owned(),
            base: value.to_owned(),
            ..Default::default()
        };
    }
    pub(super) fn sync(&mut self, value: &str) {
        if !self.open && self.pending.is_none() && self.value == self.base && self.base != value {
            self.reset(value);
        }
    }
    pub(super) fn row(
        &mut self,
        ui: &mut egui::Ui,
        kind: ModelTextKind,
        value: &str,
        label_width: f32,
        english: bool,
        enabled: bool,
    ) {
        let edit = kit::Button::secondary(if english { "Edit" } else { "编辑" })
            .enabled(enabled && self.pending.is_none());
        if model_text_row(ui, kind.label(english), value, label_width, english, edit).clicked() {
            self.reset(value);
            self.open = true;
        }
    }
}

pub(super) fn model_text_row(
    ui: &mut egui::Ui,
    label: &str,
    value: &str,
    label_width: f32,
    english: bool,
    action: kit::Button<'_>,
) -> egui::Response {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, 26.),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 0.;
            native_field_label(ui, label, label_width, 26.);
            ui.add_space(6.);
            let value_width = (width - label_width - super::INSPECTOR_ACTION_WIDTH - 12.).max(1.);
            let label = if value.trim().is_empty() {
                RichText::new(if english { "Not set" } else { "未填写" })
                    .color(ui.tokens().muted_foreground)
            } else {
                RichText::new(value)
            };
            let response = kit::value_label(ui, label, value_width, 26.);
            if value.contains('\n') || response.rect.width() >= value_width - 1. {
                kit::tooltip(ui, &response, value);
            }
            ui.add_space(6.);
            action.width(super::INSPECTOR_ACTION_WIDTH).show(ui)
        },
    )
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(width: f32, events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(width, 600.),
            )),
            events,
            ..Default::default()
        }
    }

    #[test]
    fn model_text_rows_share_edit_button_geometry_and_never_render_inline_inputs() {
        for width in [260., 320., 500.] {
            for english in [false, true] {
                for value in ["", "Existing content", "First line\nSecond line"] {
                    let mut expected = None;
                    for kind in [ModelTextKind::Description, ModelTextKind::Remark] {
                        let ctx = egui::Context::default();
                        crate::install_style(&ctx);
                        ctx.enable_accesskit();
                        let mut state = ModelTextEdit::default();
                        let output = ctx.run_ui(input(width, vec![]), |ui| {
                            state.row(ui, kind, value, 89., english, true);
                            assert!(ui.min_rect().right() <= width + 1.);
                        });
                        let tree = output.platform_output.accesskit_update.unwrap();
                        let (_, edit) = tree
                            .nodes
                            .iter()
                            .find(|(_, node)| {
                                node.role() == egui::accesskit::Role::Button
                                    && node.label() == Some(if english { "Edit" } else { "编辑" })
                            })
                            .expect("edit button");
                        let bounds = edit.bounds().unwrap();
                        assert_eq!(*expected.get_or_insert(bounds), bounds);
                        assert!(!tree.nodes.iter().any(|(_, node)| matches!(
                            node.role(),
                            egui::accesskit::Role::TextInput
                                | egui::accesskit::Role::MultilineTextInput
                        )));
                        let point = egui::pos2(
                            ((bounds.x0 + bounds.x1) / 2.) as f32,
                            ((bounds.y0 + bounds.y1) / 2.) as f32,
                        );
                        let events = vec![
                            egui::Event::PointerMoved(point),
                            egui::Event::PointerButton {
                                pos: point,
                                button: egui::PointerButton::Primary,
                                pressed: true,
                                modifiers: Default::default(),
                            },
                            egui::Event::PointerButton {
                                pos: point,
                                button: egui::PointerButton::Primary,
                                pressed: false,
                                modifiers: Default::default(),
                            },
                        ];
                        let _ = ctx.run_ui(input(width, events), |ui| {
                            state.row(ui, kind, value, 89., english, true);
                        });
                        assert!(state.open);
                        assert_eq!(state.value, value);
                        assert_eq!(state.base, value);
                    }
                }
            }
        }
    }

    #[test]
    fn model_text_payloads_keep_public_descriptions_and_route_remarks_separate() {
        assert_eq!(
            ModelTextKind::Description.action(json!("Alpha"), "public"),
            (
                "public.model_patch",
                json!({"public_model":"Alpha","changes":{"description":"public"}})
            )
        );
        assert_eq!(
            ModelTextKind::Remark.action(
                json!({"provider_id":"demo","model_id":"route-1"}),
                "private"
            ),
            (
                "model.patch",
                json!({"provider_id":"demo","model_id":"route-1","changes":{"remark":"private"}})
            )
        );
    }

    #[test]
    fn model_text_sync_preserves_open_drafts_and_reset_clears_target_state() {
        let mut state = ModelTextEdit::default();
        state.reset("Original");
        state.open = true;
        state.value = "Draft".into();
        state.sync("External update");
        assert_eq!(state.base, "Original");
        assert_eq!(state.value, "Draft");
        state.pending = Some(7);
        state.error = Some("Save failed".into());
        state.reset("Other route");
        assert_eq!(state.value, "Other route");
        assert!(!state.open);
        assert!(state.pending.is_none());
        assert!(state.error.is_none());
        state.sync("Refreshed");
        assert_eq!(state.value, "Refreshed");
    }

    #[test]
    fn model_text_save_result_closes_on_success_and_retains_draft_on_failure() {
        for success in [false, true] {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
            let mut state = ModelTextEdit::default();
            state.reset("Original");
            state.open = true;
            state.value = "Draft".into();
            state.pending = Some(57);
            api.insert_test_reply(
                57,
                if success {
                    Ok(json!({}))
                } else {
                    Err("Save failed".into())
                },
            );
            let _ = ctx.run_ui(input(800., vec![]), |ui| {
                state.show(
                    ui.ctx(),
                    &mut api,
                    ModelTextKind::Remark,
                    json!({"provider_id":"demo","model_id":"route-1"}),
                );
            });
            assert_eq!(state.open, !success);
            assert_eq!(state.value, "Draft");
            assert_eq!(state.base, if success { "Draft" } else { "Original" });
            assert_eq!(
                state.error.as_deref(),
                if success { None } else { Some("Save failed") }
            );
            assert!(state.pending.is_none());
        }
    }

    #[test]
    fn model_text_escape_discards_unsaved_edits() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        let mut state = ModelTextEdit::default();
        state.reset("Original");
        state.open = true;
        state.value = "Draft".into();
        let _ = ctx.run_ui(
            input(
                800.,
                vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                }],
            ),
            |ui| {
                state.show(
                    ui.ctx(),
                    &mut api,
                    ModelTextKind::Remark,
                    json!({"provider_id":"demo","model_id":"route-1"}),
                );
            },
        );
        assert!(!state.open);
        assert_eq!(state.value, "Original");
        assert!(state.pending.is_none());
    }

    #[test]
    fn model_text_escape_keeps_the_draft_while_a_save_is_pending() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        let mut state = ModelTextEdit::default();
        state.reset("Original");
        state.open = true;
        state.value = "Pending draft".into();
        state.pending = Some(91);
        let _ = ctx.run_ui(
            input(
                800.,
                vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                }],
            ),
            |ui| {
                state.show(
                    ui.ctx(),
                    &mut api,
                    ModelTextKind::Remark,
                    json!({"provider_id":"demo","model_id":"route-1"}),
                );
            },
        );
        assert!(state.open);
        assert_eq!(state.value, "Pending draft");
        assert_eq!(state.base, "Original");
        assert_eq!(state.pending, Some(91));
    }
}

impl ModelTextEdit {
    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        api: &mut Api,
        kind: ModelTextKind,
        target: Value,
    ) {
        if !self.open {
            self.was_open = false;
            return;
        }
        let opening = !self.was_open;
        self.was_open = true;
        if let Some(id) = self.pending
            && let Some(result) = api.take(id)
        {
            self.pending = None;
            match result {
                Ok(_) => {
                    self.base.clone_from(&self.value);
                    self.open = false;
                    self.was_open = false;
                    return;
                }
                Err(error) => self.error = Some(error),
            }
        }
        let english = api.english();
        let mut viewport = ChildViewport::new(
            kind.id(),
            kind.id(),
            kind.title(english),
            [520., 320.],
            [420., 260.],
            true,
        );
        viewport.margin = [0, 0];
        let mut close_clicked = false;
        let ((), window_closed) = viewport.show(ctx, |ui, _native| {
            if self.pending.is_none()
                && ui.ctx().input(|input| input.key_pressed(egui::Key::Escape))
            {
                close_clicked = true;
            }
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let footer_height = 46.0;
            let body_height = (ui.available_height() - footer_height).max(0.0);
            let full_width = ui.available_width();
            let saving = self.pending.is_some();
            let label = kind.label(english);
            let placeholder = label;
            ui.allocate_ui_with_layout(
                Vec2::new(full_width, body_height),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    crate::scroll::PersistentVertical::new()
                        .id_salt((kind.id(), "body", target.to_string()))
                        .max_height(body_height)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Frame::NONE
                                .fill(ui.tokens().background)
                                .inner_margin(Margin::same(24))
                                .show(ui, |ui| {
                                    let content_width = ui.available_width().max(80.0);
                                    let label_galley = ui.painter().layout(
                                        label.to_owned(),
                                        egui::FontId::proportional(13.0),
                                        ui.tokens().foreground,
                                        content_width,
                                    );
                                    let error_height = self.error.as_deref().map_or(0.0, |error| {
                                        14.0 + ui
                                            .painter()
                                            .layout(
                                                error.to_owned(),
                                                egui::FontId::proportional(12.0),
                                                ui.tokens().destructive,
                                                content_width,
                                            )
                                            .size()
                                            .y
                                    });
                                    let inner_height = (body_height - 48.0).max(0.0);
                                    let field_height =
                                        (inner_height - error_height - label_galley.size().y - 5.0)
                                            .clamp(108.0, 320.0);
                                    ui.set_min_width(content_width);
                                    ui.add(
                                        egui::Label::new(RichText::new(label).semibold())
                                            .truncate()
                                            .halign(egui::Align::Min),
                                    );
                                    ui.add_space(5.0);
                                    let response = native_text_area(
                                        ui,
                                        (kind.id(), "input", target.to_string()),
                                        &mut self.value,
                                        content_width,
                                        field_height,
                                        !saving,
                                        self.error.is_some(),
                                        false,
                                        placeholder,
                                    );
                                    if opening {
                                        response.request_focus();
                                    }
                                    if let Some(error) = &self.error {
                                        ui.add_space(14.0);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(error)
                                                    .size(12.0)
                                                    .color(ui.tokens().destructive),
                                            )
                                            .wrap(),
                                        );
                                    }
                                });
                        });
                },
            );
            let (close, save) = model_text_footer(ui, english, saving, self.value != self.base);
            close_clicked |= close;
            if save {
                self.error = None;
                let (action, payload) = kind.action(target.clone(), &self.value);
                self.pending = Some(api.dispatch_live(action, payload));
            }
        });
        if self.pending.is_none() && (close_clicked || window_closed) {
            self.value.clone_from(&self.base);
            self.error = None;
            self.open = false;
            self.was_open = false;
        }
    }
}
