use eframe::egui::{
    self, Align2, Color32, FontId, Margin, Pos2, Rect, RichText, Sense, Stroke, Vec2,
};
use serde_json::{Value, json};

use super::native_picker_tall;
use super::projection::{CredentialChoice, RelayAccount};
use crate::SemiboldText;
use crate::theme::ThemeTokens;
const DIALOG_WIDTH: f32 = 640.;

#[derive(Clone, Debug, PartialEq)]
struct GroupOption {
    id: String,
    name: String,
    multiplier: Option<f64>,
}

impl GroupOption {
    fn label(&self, english: bool) -> String {
        if self.name.trim().is_empty() {
            if english { "No group" } else { "未分组" }.to_owned()
        } else {
            self.name.trim().to_owned()
        }
    }

    fn rate(&self) -> String {
        self.multiplier
            .map(|value| format!("×{value}"))
            .unwrap_or_default()
    }
}

pub(super) enum ApiKeyDialogAction {
    None,
    Close,
    Create {
        account_id: String,
        name: String,
        group_id: Option<String>,
        enabled: bool,
    },
}

pub(super) struct ApiKeyCreateDialog {
    account_id: String,
    groups: Vec<GroupOption>,
    name: String,
    group_id: String,
    enabled: bool,
    focus_name: bool,
}

impl ApiKeyCreateDialog {
    pub(super) fn new(account_id: &str, raw_account: Option<&Value>) -> Self {
        let mut groups: Vec<GroupOption> = raw_account
            .and_then(|account| account["groups"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|group| {
                let id = group["id"].as_str().unwrap_or_default().trim().to_owned();
                if id.is_empty() {
                    return None;
                }
                Some(GroupOption {
                    name: group["name"].as_str().unwrap_or_default().trim().to_owned(),
                    multiplier: group["multiplier"]
                        .as_f64()
                        .filter(|value| value.is_finite()),
                    id,
                })
            })
            .collect();
        if groups.is_empty() {
            groups.push(GroupOption {
                id: String::new(),
                name: String::new(),
                multiplier: None,
            });
        }
        let group_id = groups
            .first()
            .map(|group| group.id.clone())
            .unwrap_or_default();
        Self {
            account_id: account_id.to_owned(),
            groups,
            name: String::new(),
            group_id,
            enabled: true,
            focus_name: true,
        }
    }

    fn selected_group(&self) -> &GroupOption {
        self.groups
            .iter()
            .find(|group| group.id == self.group_id)
            .unwrap_or(&self.groups[0])
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        english: bool,
        busy: bool,
    ) -> ApiKeyDialogAction {
        let tokens = ctx.tokens();
        let mut action = ApiKeyDialogAction::None;
        let width = DIALOG_WIDTH.min((ctx.content_rect().width() - 48.).max(360.));
        let frame = egui::Frame::NONE
            .fill(tokens.background)
            .corner_radius(7.)
            .inner_margin(Margin::same(0))
            .shadow(ctx.style().visuals.window_shadow);
        let modal = egui::Modal::new(egui::Id::new("provider-api-key-create-dialog"))
            .backdrop_color(Color32::from_black_alpha(56))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(width);
                let title = if english { "New API key" } else { "新建 API 密钥" };
                let description = if english {
                    "Enter the key details; the key is created on the relay once you confirm."
                } else {
                    "填写密钥信息；确认后会在中转站创建。"
                };
                let close_label = if english { "Close" } else { "关闭" };
                let (header, _) =
                    ui.allocate_exact_size(Vec2::new(width, 54.), Sense::hover());
                let icon = Rect::from_center_size(
                    Pos2::new(header.left() + 14. + 14., header.center().y),
                    Vec2::splat(28.),
                );
                ui.painter().rect_filled(icon, 7., tokens.menu_active());
                ui.painter().text(
                    icon.center(),
                    Align2::CENTER_CENTER,
                    "+",
                    crate::semibold_font(15.),
                    tokens.menu_ink(true),
                );
                let close_rect = Rect::from_center_size(
                    Pos2::new(header.right() - 14. - 11., header.center().y),
                    Vec2::splat(22.),
                );
                let mut close_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(close_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                let close_response =
                    super::native_icon_button_sized(&mut close_ui, "×", !busy, 22.);
                close_response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, !busy, close_label)
                });
                if close_response.clicked() && !busy {
                    action = ApiKeyDialogAction::Close;
                }
                let title_x = icon.right() + 9.;
                let title_galley = ui.painter().layout_no_wrap(
                    title.to_owned(),
                    crate::semibold_font(crate::UI_FONT_SIZE),
                    tokens.foreground,
                );
                let desc_width = (close_rect.left() - 8. - title_x).max(40.);
                let mut job = egui::text::LayoutJob::simple_singleline(
                    description.to_owned(),
                    FontId::proportional(12.),
                    tokens.muted_foreground,
                );
                job.wrap = egui::text::TextWrapping {
                    max_width: desc_width,
                    max_rows: 2,
                    break_anywhere: true,
                    overflow_character: Some('…'),
                };
                let desc_galley = ui.painter().layout_job(job);
                let title_height = title_galley.size().y;
                let block_height = title_height + 1. + desc_galley.size().y;
                let block_top = header.center().y - block_height * 0.5;
                ui.painter()
                    .galley(Pos2::new(title_x, block_top), title_galley, tokens.foreground);
                ui.painter().galley(
                    Pos2::new(title_x, block_top + title_height + 1.),
                    desc_galley,
                    tokens.muted_foreground,
                );
                ui.painter().hline(
                    header.x_range(),
                    header.bottom(),
                    Stroke::new(1_f32, tokens.border),
                );

                let stage_label = if english {
                    "Pending creation"
                } else {
                    "待创建"
                };
                let stage_hint = if english {
                    "Confirming saves the change and creates the key on the relay."
                } else {
                    "确认后会自动保存，并在远端创建此密钥。"
                };
                let details_label = if english {
                    "Key settings"
                } else {
                    "密钥设置"
                };
                let name_label = if english {
                    "API key name"
                } else {
                    "API 密钥名称"
                };
                let name_hint = if english {
                    "Name this API key"
                } else {
                    "为此 API 密钥命名"
                };
                let group_label = if english { "Group" } else { "分组" };
                let enabled_label = if english {
                    "Enabled after creation"
                } else {
                    "创建后启用"
                };
                let preview_title = if english {
                    "Created on save"
                } else {
                    "保存后创建"
                };
                let preview_hint = if english {
                    "The relay generates the real key when the change is saved; it is not stored or shown here in advance."
                } else {
                    "真实密钥由中转站在保存时生成，不会提前写入本地或显示在此处。"
                };
                let rate_label = if english { "Rate" } else { "倍率" };
                let none_label = if english { "None" } else { "无" };

                egui::Frame::NONE
                    .inner_margin(Margin::symmetric(14, 14))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 10.;
                        egui::Frame::NONE
                            .fill(tokens.muted)
                            .stroke(Stroke::new(1_f32, tokens.primary))
                            .corner_radius(7.)
                            .inner_margin(Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.;
                                    let (dot_area, _) = ui.allocate_exact_size(
                                        Vec2::new(8., 18.),
                                        Sense::hover(),
                                    );
                                    ui.painter().circle_filled(
                                        Pos2::new(dot_area.left() + 4., dot_area.top() + 7.),
                                        4.,
                                        tokens.primary,
                                    );
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 1.;
                                        ui.add(egui::Label::new(
                                            RichText::new(stage_label)
                                                .size(crate::UI_FONT_SIZE)
                                                .semibold(),
                                        ));
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(stage_hint).size(12.).color(tokens.muted_foreground),
                                            )
                                            .wrap(),
                                        );
                                    });
                                });
                            });
                        let available = ui.available_width();
                        let gap = 8.;
                        let extra = (available - gap - 280. - 250.).max(0.);
                        let form_outer = (280. + extra / 2.).min((available - gap - 160.).max(160.));
                        let preview_outer = (available - gap - form_outer).max(0.);
                        ui.spacing_mut().item_spacing.x = gap;
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            egui::Frame::NONE
                                .stroke(Stroke::new(1_f32, tokens.border))
                                .corner_radius(7.)
                                .inner_margin(Margin::same(10))
                                .show(ui, |ui| {
                                    ui.set_width((form_outer - 22.).max(0.));
                                    ui.spacing_mut().item_spacing.y = 9.;
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 9.;
                                        ui.add(egui::Label::new(
                                            RichText::new(details_label)
                                                .size(crate::UI_FONT_SIZE)
                                                .semibold(),
                                        ));
                                        let control_width = ui.available_width();
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 3.;
                                            ui.add(egui::Label::new(
                                                RichText::new(name_label)
                                                    .size(crate::UI_FONT_SIZE)
                                                    .color(tokens.muted_foreground),
                                            ));
                                            let response = dialog_input(
                                                ui,
                                                &mut self.name,
                                                control_width,
                                                "provider-api-key-create-name",
                                                !busy,
                                                name_hint,
                                            );
                                            if self.focus_name {
                                                response.request_focus();
                                                self.focus_name = false;
                                            }
                                        });
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 3.;
                                            ui.add(egui::Label::new(
                                                RichText::new(group_label)
                                                    .size(crate::UI_FONT_SIZE)
                                                    .color(tokens.muted_foreground),
                                            ));
                                            let options: Vec<(String, String)> = self
                                                .groups
                                                .iter()
                                                .map(|group| {
                                                    (group.id.clone(), group.label(english))
                                                })
                                                .collect();
                                            let selected_label = self
                                                .selected_group()
                                                .label(english);
                                            let current = self.group_id.clone();
                                            let mut chosen = None;
                                            ui.add_enabled_ui(!busy, |ui| {
                                                native_picker_tall(
                                                    ui,
                                                    "provider-api-key-create-group".to_owned(),
                                                    selected_label,
                                                    control_width,
                                                    |ui| {
                                                        for (index, (id, label)) in
                                                            options.iter().enumerate()
                                                        {
                                                            if ui
                                                                .selectable_label(
                                                                    id == &current,
                                                                    label,
                                                                )
                                                                .clicked()
                                                            {
                                                                chosen = Some(index);
                                                                ui.close();
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                            if let Some(index) = chosen
                                                && let Some((id, _)) = options.get(index)
                                            {
                                                self.group_id.clone_from(id);
                                            }
                                        });
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(control_width, 24.),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                super::native_checkbox(
                                                    ui,
                                                    &mut self.enabled,
                                                    enabled_label,
                                                    !busy,
                                                );
                                            },
                                        );
                                    });
                                });
                            egui::Frame::NONE
                                .fill(tokens.muted)
                                .stroke(Stroke::new(1_f32, tokens.border))
                                .corner_radius(7.)
                                .inner_margin(Margin::same(10))
                                .show(ui, |ui| {
                                    ui.set_width((preview_outer - 22.).max(0.));
                                    ui.spacing_mut().item_spacing.y = 9.;
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 9.;
                                        ui.add(egui::Label::new(
                                            RichText::new(preview_title)
                                                .size(crate::UI_FONT_SIZE)
                                                .semibold(),
                                        ));
                                        let preview_width = ui.available_width();
                                        egui::Frame::NONE
                                            .fill(tokens.background)
                                            .corner_radius(6.)
                                            .inner_margin(Margin::symmetric(9, 6))
                                            .show(ui, |ui| {
                                                ui.set_width((preview_width - 18.).max(0.));
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(ui.available_width(), 22.),
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        egui::Frame::NONE
                                                            .fill(tokens.muted)
                                                            .corner_radius(4.)
                                                            .inner_margin(Margin::symmetric(5, 2))
                                                            .show(ui, |ui| {
                                                                ui.label(
                                                                    RichText::new(stage_label)
                                                                        .size(crate::UI_FONT_SIZE)
                                                                        .semibold()
                                                                        .color(tokens.primary),
                                                                );
                                                            });
                                                        ui.with_layout(
                                                            egui::Layout::left_to_right(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                let name = if self.name.trim().is_empty() {
                                                                    name_hint
                                                                } else {
                                                                    self.name.trim()
                                                                };
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(name)
                                                                            .size(
                                                                                crate::UI_FONT_SIZE,
                                                                            )
                                                                            .semibold(),
                                                                    )
                                                                    .truncate(),
                                                                );
                                                            },
                                                        );
                                                    },
                                                );
                                            });
                                        let selected_group = self.selected_group();
                                        let group_value = selected_group.label(english);
                                        let rate_value = {
                                            let rate = selected_group.rate();
                                            if rate.is_empty() {
                                                none_label.to_owned()
                                            } else {
                                                rate
                                            }
                                        };
                                        let enabled_value = if self.enabled {
                                            if english { "Enable" } else { "启用" }
                                        } else if english {
                                            "Disable"
                                        } else {
                                            "停用"
                                        };
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 5.;
                                            preview_row(ui, group_label, &group_value);
                                            preview_row(ui, rate_label, &rate_value);
                                            preview_row(ui, enabled_label, enabled_value);
                                        });
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(preview_hint)
                                                    .size(12.)
                                                    .color(tokens.muted_foreground),
                                            )
                                            .wrap(),
                                        );
                                    });
                                });
                        });
                    });

                let footer_y = ui.cursor().top();
                ui.painter().hline(
                    ui.max_rect().x_range(),
                    footer_y,
                    Stroke::new(1_f32, tokens.border),
                );
                egui::Frame::NONE
                    .inner_margin(Margin::symmetric(12, 7))
                    .show(ui, |ui| {
                        ui.set_width((width - 24.).max(0.));
                        ui.allocate_ui_with_layout(
                            Vec2::new((width - 24.).max(0.), 30.),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.;
                                let create_label = if english {
                                    "Create Key"
                                } else {
                                    "创建 API 密钥"
                                };
                                let create_enabled =
                                    !busy && !self.name.trim().is_empty();
                                if dialog_button(ui, create_label, true, create_enabled)
                                    .clicked()
                                    && create_enabled
                                {
                                    action = ApiKeyDialogAction::Create {
                                        account_id: self.account_id.clone(),
                                        name: self.name.trim().to_owned(),
                                        group_id: (!self.group_id.is_empty())
                                            .then(|| self.group_id.clone()),
                                        enabled: self.enabled,
                                    };
                                }
                                if dialog_button(ui, close_label, false, !busy).clicked()
                                    && !busy
                                {
                                    action = ApiKeyDialogAction::Close;
                                }
                            },
                        );
                    });
            });
        if matches!(action, ApiKeyDialogAction::None) && modal.should_close() {
            action = ApiKeyDialogAction::Close;
        }
        action
    }
}

/// The account a new station key is created through.
///
/// The original keys panel offers the action only while a station-provided row
/// (including an orphaned station slot) is selected and automatic grouping has
/// not taken over any account of the station. It prefers the selected row's own
/// account and falls back to the station's first account, just as the dialog's
/// fallback source does.
pub(super) fn create_account<'a>(
    selected: Option<&CredentialChoice>,
    accounts: &'a [RelayAccount],
) -> Option<&'a RelayAccount> {
    if !selected.is_some_and(|choice| choice.kind == "relay")
        || accounts.iter().any(|account| account.auto_grouping)
    {
        return None;
    }
    let selected_id = selected.map(|choice| choice.account_id.as_str());
    selected_id
        .and_then(|id| accounts.iter().find(|account| account.id == id))
        .or_else(|| accounts.first())
}

pub(super) fn api_key_create_payload(
    account_id: &str,
    name: &str,
    group_id: Option<&str>,
    enabled: bool,
) -> Value {
    let mut payload = json!({
        "account_id": account_id,
        "name": name.trim(),
        "enabled": enabled,
    });
    if let Some(group_id) = group_id.map(str::trim).filter(|id| !id.is_empty()) {
        payload["group_id"] = json!(group_id);
    }
    payload
}

fn dialog_button(ui: &mut egui::Ui, label: &str, primary: bool, enabled: bool) -> egui::Response {
    let width = crate::providers::native_tight_button_width(ui, label).max(56.);
    crate::providers::native_action_button(
        ui,
        label,
        Vec2::new(width, 26.),
        enabled,
        false,
        if primary {
            crate::providers::NativeButtonKind::Primary
        } else {
            crate::providers::NativeButtonKind::Secondary
        },
    )
}

fn dialog_input(
    ui: &mut egui::Ui,
    value: &mut String,
    width: f32,
    id_salt: &str,
    enabled: bool,
    hint: &str,
) -> egui::Response {
    let tokens = ui.tokens();
    let inner_width = (width - 18.).max(20.);
    let result = egui::Frame::NONE
        .fill(tokens.background)
        .stroke(Stroke::new(1_f32, tokens.input))
        .corner_radius(5.)
        .inner_margin(Margin::symmetric(8, 0))
        .show(ui, |ui| {
            ui.set_min_width(inner_width);
            ui.set_max_width(inner_width);
            let edit = egui::TextEdit::singleline(value)
                .frame(egui::Frame::NONE)
                .margin(Margin::same(0))
                .text_color(tokens.foreground)
                .font(egui::TextStyle::Body)
                .vertical_align(egui::Align::Center)
                .hint_text(RichText::new(hint).color(tokens.muted_foreground))
                .id_salt(id_salt);
            ui.add_enabled_ui(enabled, |ui| {
                ui.add_sized(Vec2::new(inner_width, 26.), edit)
            })
            .inner
        });
    let border = if result.inner.has_focus() {
        tokens.ring
    } else if result.inner.hovered() {
        tokens.ring
    } else {
        tokens.input
    };
    ui.painter().rect_stroke(
        result.response.rect,
        5.,
        Stroke::new(
            if result.inner.has_focus() {
                2_f32
            } else {
                1_f32
            },
            border,
        ),
        egui::StrokeKind::Inside,
    );
    result.inner
}

fn preview_row(ui: &mut egui::Ui, label: &str, value: &str) {
    let tokens = ui.tokens();
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 16.),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.add(egui::Label::new(
                RichText::new(label)
                    .size(12.)
                    .color(tokens.muted_foreground),
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(
                    egui::Label::new(RichText::new(value).size(12.).color(tokens.foreground))
                        .truncate(),
                );
            });
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{CentralPanel, Pos2, RawInput, Rect, vec2};

    fn account(id: &str, auto_grouping: bool) -> RelayAccount {
        RelayAccount {
            id: id.to_owned(),
            auto_grouping,
            ..RelayAccount::default()
        }
    }

    fn relay_choice(account_id: &str) -> CredentialChoice {
        CredentialChoice {
            kind: "relay".into(),
            account_id: account_id.into(),
            ..CredentialChoice::default()
        }
    }

    #[test]
    fn create_target_requires_a_station_selection_and_no_auto_grouping() {
        let accounts = vec![account("one", false), account("two", false)];
        let custom = CredentialChoice {
            kind: "independent".into(),
            account_id: "one".into(),
            ..CredentialChoice::default()
        };
        assert!(create_account(None, &accounts).is_none());
        assert!(create_account(Some(&custom), &accounts).is_none());
        assert!(create_account(Some(&relay_choice("one")), &[]).is_none());

        let auto = vec![account("one", false), account("two", true)];
        assert!(create_account(Some(&relay_choice("one")), &auto).is_none());
    }

    #[test]
    fn create_target_uses_the_selected_account_then_the_station_fallback() {
        let accounts = vec![account("one", false), account("two", false)];
        let selected = relay_choice("two");
        assert_eq!(
            create_account(Some(&selected), &accounts).map(|account| account.id.as_str()),
            Some("two")
        );
        let orphan = relay_choice("removed-account");
        assert_eq!(
            create_account(Some(&orphan), &accounts).map(|account| account.id.as_str()),
            Some("one")
        );
    }

    #[test]
    fn dialog_defaults_to_first_group_and_ungrouped_fallback() {
        let account = json!({"groups":[
            {"id":"","name":"ignored","multiplier":1},
            {"id":"g1","name":"default","multiplier":1.5},
            {"id":"g2","name":"","multiplier":null}
        ]});
        let dialog = ApiKeyCreateDialog::new("account-a", Some(&account));
        assert_eq!(dialog.group_id, "g1");
        assert_eq!(dialog.groups.len(), 2);
        assert_eq!(dialog.groups[0].label(false), "default");
        assert_eq!(dialog.groups[0].rate(), "×1.5");
        assert_eq!(dialog.groups[1].label(false), "未分组");
        assert_eq!(dialog.groups[1].label(true), "No group");
        assert_eq!(dialog.groups[1].rate(), "");
        let fallback = ApiKeyCreateDialog::new("account-a", None);
        assert_eq!(fallback.groups.len(), 1);
        assert_eq!(fallback.group_id, "");
        assert_eq!(fallback.selected_group().label(true), "No group");
    }

    #[test]
    fn create_dialog_starts_empty_enabled_and_focused() {
        let dialog = ApiKeyCreateDialog::new("account-a", None);
        assert!(dialog.name.is_empty());
        assert!(dialog.enabled);
        assert!(dialog.focus_name);
    }

    #[test]
    fn create_payload_trims_name_and_omits_empty_group() {
        assert_eq!(
            api_key_create_payload("account-a", "  Primary  ", None, true),
            json!({"account_id":"account-a","name":"Primary","enabled":true})
        );
        assert_eq!(
            api_key_create_payload("account-a", "Primary", Some("g1"), false),
            json!({
                "account_id":"account-a",
                "name":"Primary",
                "enabled":false,
                "group_id":"g1"
            })
        );
        let ungrouped = api_key_create_payload("account-a", "X", Some(""), true);
        assert!(ungrouped.get("group_id").is_none());
    }

    #[test]
    fn create_dialog_renders_the_original_fields_preview_and_actions() {
        for (english, expected) in [
            (
                true,
                &[
                    "New API key",
                    "Close",
                    "Pending creation",
                    "Key settings",
                    "API key name",
                    "Name this API key",
                    "Group",
                    "default",
                    "Enabled after creation",
                    "Created on save",
                    "×1.5",
                    "Enable",
                    "Create Key",
                ][..],
            ),
            (
                false,
                &[
                    "新建 API 密钥",
                    "关闭",
                    "待创建",
                    "密钥设置",
                    "API 密钥名称",
                    "为此 API 密钥命名",
                    "分组",
                    "default",
                    "创建后启用",
                    "保存后创建",
                    "×1.5",
                    "启用",
                    "创建 API 密钥",
                ][..],
            ),
        ] {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            let account = json!({"groups":[{"id":"g1","name":"default","multiplier":1.5}]});
            let mut dialog = ApiKeyCreateDialog::new("account-a", Some(&account));
            let mut texts = Vec::new();
            for _ in 0..2 {
                let output = ctx.run(
                    RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900., 700.))),
                        ..Default::default()
                    },
                    |ctx| {
                        CentralPanel::default().show(ctx, |ui| {
                            ui.label("host");
                        });
                        assert!(matches!(
                            dialog.show(ctx, english, false),
                            ApiKeyDialogAction::None
                        ));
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
            for expected in expected {
                assert!(
                    texts.iter().any(|text| text == expected),
                    "missing {expected:?} in {texts:#?}"
                );
            }
        }
    }
}
