use std::collections::BTreeSet;

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Stroke, Vec2};

use super::viewport::ChildViewport;
use super::wizard::{Service, sync_revision};
use super::{Api, Value, json, projection};
use crate::theme::ThemeTokens;

const WINDOW_WIDTH: f32 = 620.;
const INSET: f32 = 16.;
const ROW_HEIGHT: f32 = 28.;
const LIST_TOP: f32 = 134.;
const FOOTER_BUTTON_HEIGHT: f32 = 24.;

#[derive(Clone)]
struct ModelOption {
    id: String,
    label: String,
    rate: Option<f64>,
    context_window: Option<u64>,
    wire: Option<String>,
    capabilities: Value,
}

#[derive(Clone)]
struct StartContext {
    provider_id: String,
    service: Service,
    preferred_key: String,
}

#[derive(Clone)]
struct FetchContext {
    provider_id: String,
    provider_name: String,
    service: Service,
    key_name: String,
    api_key_name: String,
    slot_id: String,
    account_ref: String,
}

struct Chooser {
    context: FetchContext,
    models: Vec<ModelOption>,
    search: String,
    selected: BTreeSet<String>,
    saving: bool,
    status: Option<String>,
    focus_search: bool,
}

#[derive(Default)]
pub(super) struct Catalog {
    pending_start: Option<StartContext>,
    fetch_request: Option<(u64, FetchContext)>,
    ignored_requests: Vec<u64>,
    chooser: Option<Chooser>,
    save_request: Option<u64>,
    last_height: f32,
}

impl Catalog {
    pub(super) fn fetching(&self) -> bool {
        self.pending_start.is_some() || self.fetch_request.is_some()
    }

    pub(super) fn open(&mut self, provider: &str, service: Service, preferred_key: &str) {
        if service == Service::Completed {
            // The wizard already wrote its provider, key, and model picks.
            return;
        }
        if let Some((id, _)) = self.fetch_request.take() {
            self.ignored_requests.push(id);
        }
        self.pending_start = Some(StartContext {
            provider_id: provider.to_owned(),
            service,
            preferred_key: preferred_key.to_owned(),
        });
        self.chooser = None;
        self.last_height = 0.;
    }

    pub(super) fn poll(&mut self, api: &mut Api) {
        for id in self.ignored_requests.drain(..) {
            let _ = api.take(id);
        }
        if let Some(start) = self.pending_start.take()
            && self.fetch_request.is_none()
        {
            self.start_fetch(api, start);
        }
        if let Some((id, context)) = self.fetch_request.take() {
            let Some(result) = api.take(id) else {
                self.fetch_request = Some((id, context));
                return;
            };
            match result {
                Ok(value) => {
                    sync_revision(api, &value);
                    self.receive_models(api, context, &value);
                }
                Err(error) => {
                    let en = api.english();
                    api.error(format!(
                        "{}{}",
                        if en {
                            "Could not fetch models: "
                        } else {
                            "获取模型失败："
                        },
                        error
                    ));
                }
            }
        }
        if let Some(id) = self.save_request
            && let Some(result) = api.take(id)
        {
            self.save_request = None;
            match result {
                Ok(value) => {
                    sync_revision(api, &value);
                    self.chooser = None;
                    api.commit("providers_models", true);
                }
                Err(error) => {
                    if let Some(chooser) = self.chooser.as_mut() {
                        chooser.saving = false;
                        chooser.status = Some(error);
                    }
                }
            }
        }
    }

    fn start_fetch(&mut self, api: &mut Api, start: StartContext) {
        let en = api.english();
        let snapshot = api.snapshot.clone();
        let providers = snapshot["domains"]["providers_models"]["providers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let provider = providers
            .iter()
            .find(|provider| text(&provider["id"]) == start.provider_id)
            .unwrap_or(&Value::Null);
        let provider_name = {
            let display = text(&provider["display_name"]);
            if display.is_empty() {
                start.provider_id.clone()
            } else {
                display.to_owned()
            }
        };

        let mut context = FetchContext {
            provider_id: start.provider_id.clone(),
            provider_name,
            service: start.service,
            key_name: String::new(),
            api_key_name: String::new(),
            slot_id: String::new(),
            account_ref: String::new(),
        };

        let request = if let Some(operation) = start.service.model_operation() {
            let key_name = provider["key_states"]
                .as_array()
                .and_then(|keys| {
                    keys.iter()
                        .find(|key| key["configured"] == true)
                        .or_else(|| keys.first())
                        .map(|key| text(&key["name"]).to_owned())
                })
                .unwrap_or_default();
            context.key_name = key_name;
            api.operation(
                "providers_models",
                operation,
                json!({"provider": start.service.operation().unwrap_or_default()}),
            )
        } else {
            let all_accounts = projection::relay_accounts(&api.snapshot);
            let stations = projection::relay_stations(&api.snapshot, &all_accounts);
            let station_accounts =
                projection::provider_accounts(provider, &all_accounts, &stations);
            let provided_rows = projection::provided_rows(provider, &station_accounts, en);
            let choices =
                projection::credential_choices(provider, &provided_rows, &station_accounts, en);
            let choice = choices
                .iter()
                .find(|choice| {
                    choice.id == start.preferred_key
                        && (choice.configured || choice.kind == "relay")
                })
                .or_else(|| {
                    choices
                        .iter()
                        .find(|choice| choice.configured || choice.kind == "relay")
                });
            let Some(choice) = choice else {
                api.error(if en {
                    "Add or configure a provider key first."
                } else {
                    "请先添加或配置供应商密钥。"
                });
                return;
            };
            context.key_name.clone_from(&choice.label);
            context.api_key_name.clone_from(&choice.name);
            context.account_ref.clone_from(&choice.account_id);
            if choice.kind == "relay"
                && !choice.station_id.is_empty()
                && !choice.account_id.is_empty()
                && !choice.resource_id.is_empty()
            {
                api.operation(
                    "providers_models",
                    "provider.fetch_relay_resource_models",
                    json!({
                        "provider_id": start.provider_id,
                        "station_id": choice.station_id,
                        "account_id": choice.account_id,
                        "resource_id": choice.resource_id,
                    }),
                )
            } else {
                api.operation(
                    "providers_models",
                    "providers.fetch_models",
                    json!({
                        "provider_id": start.provider_id,
                        "api_key_name": choice.name,
                    }),
                )
            }
        };
        self.fetch_request = Some((request, context));
    }

    fn receive_models(&mut self, api: &mut Api, mut context: FetchContext, value: &Value) {
        let en = api.english();
        let summary = operation_summary(value);
        let failed = summary["available"] == false
            || summary["ok"] == false
            || summary["operation"]
                .as_str()
                .is_none_or(|operation| operation.is_empty());
        if failed {
            let detail = text(&summary["detail"]);
            let detail = if detail.is_empty() {
                if en {
                    "the API key could not be resolved"
                } else {
                    "无法解析该 API 密钥"
                }
            } else {
                &detail
            };
            api.error(format!(
                "{}{}",
                if en {
                    "Could not fetch models: "
                } else {
                    "获取模型失败："
                },
                detail
            ));
            return;
        }
        let summary_key = text(&summary["api_key_name"]).to_owned();
        if !summary_key.is_empty() {
            context.api_key_name.clone_from(&summary_key);
            context.key_name = summary_key;
        }
        let slot = text(&summary["slot_id"]).to_owned();
        if !slot.is_empty() {
            context.slot_id = slot;
        }
        let account_ref = text(&summary["account_ref"]).to_owned();
        if !account_ref.is_empty() {
            context.account_ref = account_ref;
        }

        let wires = summary["wires"].as_object().cloned().unwrap_or_default();
        let mut entries: Vec<(
            String,
            String,
            Option<f64>,
            Option<u64>,
            Option<String>,
            Value,
        )> = Vec::new();
        let model_capabilities = summary["model_capabilities"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        for row in summary["models"].as_array().into_iter().flatten() {
            let (id, label) = if let Some(id) = row.as_str() {
                (id.trim().to_owned(), id.trim().to_owned())
            } else {
                let id = text(&row["id"]).trim().to_owned();
                let public = text(&row["publicName"]).to_owned();
                let name = text(&row["name"]).to_owned();
                let label = if !public.is_empty() {
                    public
                } else if !name.is_empty() {
                    name
                } else {
                    id.clone()
                };
                (id, label)
            };
            if id.is_empty() {
                continue;
            }
            if context.service != Service::None && entries.iter().any(|entry| entry.0 == id) {
                continue;
            }
            if context.service == Service::None && entries.iter().any(|entry| entry.0 == id) {
                continue;
            }
            let rate = catalog_rate(row);
            let context_window = row["contextWindow"]
                .as_u64()
                .or_else(|| row["defaultContextWindow"].as_u64())
                .filter(|window| *window > 0);
            let wire = row["wire"].as_str().map(str::to_owned).or_else(|| {
                row["id"]
                    .as_str()
                    .and_then(|id| wires.get(id))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            let capabilities = model_capabilities.get(&id).cloned().unwrap_or(Value::Null);
            entries.push((id, label.clone(), rate, context_window, wire, capabilities));
            if context.service != Service::None {
                // Labels are disambiguated only when two catalog ids share the
                // same human-facing name.
                let duplicates = summary["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|candidate| {
                        if !candidate.is_object() {
                            return false;
                        }
                        let public = text(&candidate["publicName"]);
                        let name = text(&candidate["name"]);
                        let candidate_label = if !public.is_empty() {
                            public
                        } else if !name.is_empty() {
                            name
                        } else {
                            text(&candidate["id"])
                        };
                        candidate_label == label
                    })
                    .count();
                if duplicates > 1
                    && let Some(entry) = entries.last_mut()
                {
                    entry.1 = format!("{} ({})", entry.1, entry.0);
                }
            }
        }
        if entries.is_empty() {
            api.notice(if en {
                "The provider returned no models."
            } else {
                "供应商未返回模型。"
            });
            return;
        }
        let models: Vec<ModelOption> = entries
            .into_iter()
            .map(
                |(id, label, rate, context_window, wire, capabilities)| ModelOption {
                    id,
                    label,
                    rate,
                    context_window,
                    wire,
                    capabilities,
                },
            )
            .collect();
        let height = chooser_height(models.len());
        self.last_height = height;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let viewport_id =
                egui::ViewportId::from_hash_of(("provider-catalog", "provider-catalog"));
            api.context().send_viewport_cmd_to(
                viewport_id,
                egui::ViewportCommand::InnerSize(Vec2::new(WINDOW_WIDTH, height)),
            );
        }
        self.chooser = Some(Chooser {
            context,
            models,
            search: String::new(),
            selected: BTreeSet::new(),
            saving: false,
            status: None,
            focus_search: true,
        });
    }

    fn begin_add(&mut self, api: &mut Api) {
        let Some(chooser) = self.chooser.as_mut() else {
            return;
        };
        if chooser.saving || chooser.selected.is_empty() {
            return;
        }
        let provider_id = chooser.context.provider_id.clone();
        let service = chooser.context.service;
        let mut slot_id = chooser.context.slot_id.clone();
        if slot_id.is_empty() && !chooser.context.api_key_name.is_empty() {
            if let Some(provider) = api.snapshot["domains"]["providers_models"]["providers"]
                .as_array()
                .and_then(|providers| {
                    providers
                        .iter()
                        .find(|provider| provider["id"] == provider_id.as_str())
                })
            {
                slot_id = provider["key_states"]
                    .as_array()
                    .and_then(|keys| {
                        keys.iter()
                            .find(|key| key["name"] == chooser.context.api_key_name.as_str())
                            .map(|key| text(&key["id"]).to_owned())
                    })
                    .unwrap_or_default();
            }
        }
        let operation = if service == Service::None {
            "model.add_many"
        } else {
            "model.import_service_catalog"
        };
        let payload = Self::selected_model_payload(chooser, &slot_id);
        chooser.saving = true;
        chooser.status = Some(if api.english() {
            "Saving…".to_owned()
        } else {
            "正在保存…".to_owned()
        });
        self.save_request = Some(api.operation("providers_models", operation, payload));
    }

    fn selected_model_payload(chooser: &Chooser, slot_id: &str) -> Value {
        let mut rows = Vec::new();
        for model in chooser
            .models
            .iter()
            .filter(|model| chooser.selected.contains(&model.id))
        {
            let mut row = json!({
                "name": model.id,
                "upstream_model": model.id,
                "imported": true,
                "imported_name_case": "original",
                "enabled": true,
                "order": 0,
            });
            if let Some(rate) = model.rate {
                row["credit_multiplier"] = json!(rate);
            }
            if let Some(window) = model.context_window {
                row["max_input_tokens"] = json!(window);
            }
            if let Some(capabilities) = model.capabilities.as_object() {
                let target = row.as_object_mut().unwrap();
                for (key, value) in capabilities {
                    if matches!(
                        key.as_str(),
                        "supports_responses_web_search"
                            | "supports_web_search"
                            | "supports_responses_compaction"
                            | "supports_codex_persistent_mode"
                            | "codex_persistent_turn_budget"
                    ) {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
            match model.wire.as_deref() {
                Some("responses") => {
                    row["upstream_url_surface"] = json!("openai/responses");
                    row["upstream_protocol_mode"] = json!("fixed");
                }
                Some("chat") => {
                    row["upstream_url_surface"] = json!("openai/chat");
                    row["upstream_protocol_mode"] = json!("fixed");
                }
                _ => {}
            }
            if !chooser.context.api_key_name.is_empty() {
                row["api_key_name"] = json!(chooser.context.api_key_name);
            }
            if !slot_id.is_empty() {
                row["provider_key_id"] = json!(slot_id);
            }
            if !chooser.context.account_ref.is_empty() {
                row["account_ref"] = json!(chooser.context.account_ref);
            }
            rows.push(row);
        }
        let mut payload = json!({
            "provider_id": chooser.context.provider_id,
            "models": rows
        });
        if chooser.context.service != Service::None {
            payload["public_name_case"] = json!("original");
        }
        payload
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, api: &mut Api) {
        self.poll(api);
        let Some(chooser) = self.chooser.as_ref() else {
            return;
        };
        let en = api.english();
        let height = self.last_height.max(chooser_height(chooser.models.len()));
        let title = if en {
            "Choose Models to Add"
        } else {
            "选择要添加的模型"
        };
        let mut viewport = ChildViewport::new(
            "provider-catalog",
            "provider-catalog",
            title,
            [WINDOW_WIDTH, height],
            [520., 340.],
            true,
        );
        viewport.margin = [0, 0];

        let mut add_clicked = false;
        let mut cancel_clicked = false;
        let ((), window_closed) = viewport.show(ctx, |ui, native| {
            let chooser = self
                .chooser
                .as_mut()
                .expect("chooser stays open while drawing");
            let saving = chooser.saving;
            if native && saving && ui.ctx().input(|input| input.viewport().close_requested()) {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            if !saving && ui.ctx().input(|input| input.key_pressed(egui::Key::Escape)) {
                cancel_clicked = true;
            }
            if !saving
                && !chooser.selected.is_empty()
                && ui.ctx().input(|input| input.key_pressed(egui::Key::Enter))
            {
                add_clicked = true;
            }

            let full = ui.available_rect_before_wrap();
            let left = full.left() + INSET;
            let width = (full.width() - INSET * 2.).max(100.);
            let top = full.top();

            ui.painter().text(
                Pos2::new(left, top + 14. + 8.),
                Align2::LEFT_CENTER,
                if en {
                    "Choose models to add"
                } else {
                    "选择要添加的模型"
                },
                crate::semibold_font(crate::UI_FONT_SIZE),
                ui.tokens().foreground,
            );
            let subtitle = format!(
                "{}: {}    {}: {}",
                if en { "Provider" } else { "供应商" },
                chooser.context.provider_name,
                if en { "Key" } else { "密钥" },
                chooser.context.key_name
            );
            draw_truncated_text(
                ui,
                Rect::from_min_size(Pos2::new(left, top + 34.), Vec2::new(width, 16.)),
                &subtitle,
                ui.tokens().muted_foreground,
                true,
            );

            let search_rect =
                Rect::from_min_size(Pos2::new(left, top + 62.), Vec2::new(width, 28.));
            let _search_changed = draw_search_field(
                ui,
                search_rect,
                &mut chooser.search,
                !saving,
                chooser.focus_search,
                if en { "Search models" } else { "搜索模型" },
            );
            chooser.focus_search = false;

            let controls_rect =
                Rect::from_min_size(Pos2::new(left, top + 98.), Vec2::new(width, 28.));
            let terms = search_terms(&chooser.search);
            let visible: Vec<usize> = chooser
                .models
                .iter()
                .enumerate()
                .filter(|(_, model)| model_matches(model, &terms))
                .map(|(index, _)| index)
                .collect();
            let all_width = if en { 40. } else { 50. };
            let invert_width = if en { 59. } else { 50. };
            let all_rect = Rect::from_min_size(
                Pos2::new(controls_rect.left(), controls_rect.center().y - 12.),
                Vec2::new(all_width, 24.),
            );
            let invert_rect = Rect::from_min_size(
                Pos2::new(
                    controls_rect.left() + all_width + 8.,
                    controls_rect.center().y - 12.,
                ),
                Vec2::new(invert_width, 24.),
            );
            if chooser_button(
                ui,
                all_rect,
                if en { "All" } else { "全选" },
                "model-chooser-all",
                !saving && !visible.is_empty(),
                false,
            )
            .clicked()
            {
                for index in &visible {
                    chooser.selected.insert(chooser.models[*index].id.clone());
                }
            }
            if chooser_button(
                ui,
                invert_rect,
                if en { "Invert" } else { "反选" },
                "model-chooser-invert",
                !saving && !visible.is_empty(),
                false,
            )
            .clicked()
            {
                for index in &visible {
                    let id = &chooser.models[*index].id;
                    if chooser.selected.contains(id) {
                        chooser.selected.remove(id);
                    } else {
                        chooser.selected.insert(id.clone());
                    }
                }
            }
            let mut count = if terms.is_empty() {
                if en {
                    format!("{} models", chooser.models.len())
                } else {
                    format!("{} 个模型", chooser.models.len())
                }
            } else if en {
                format!("{} of {} models", visible.len(), chooser.models.len())
            } else {
                format!("显示 {} / {} 个模型", visible.len(), chooser.models.len())
            };
            if !chooser.selected.is_empty() {
                count.push_str(&format!(
                    "  |  {}",
                    if en {
                        format!("{} selected", chooser.selected.len())
                    } else {
                        format!("已选 {} 个", chooser.selected.len())
                    }
                ));
            }
            let count_left = controls_rect.left() + all_width + invert_width + 16.;
            draw_truncated_text(
                ui,
                Rect::from_min_size(
                    Pos2::new(count_left, controls_rect.top()),
                    Vec2::new(
                        (controls_rect.right() - count_left).max(0.),
                        controls_rect.height(),
                    ),
                ),
                &count,
                ui.tokens().muted_foreground,
                false,
            );

            let footer_y = full.bottom() - INSET - FOOTER_BUTTON_HEIGHT;
            let list_rect = Rect::from_min_size(
                Pos2::new(left, top + LIST_TOP),
                Vec2::new(width, (footer_y - 16. - (top + LIST_TOP)).max(80.)),
            );
            ui.painter()
                .rect_filled(list_rect, 3., ui.tokens().background);
            ui.painter().rect_stroke(
                list_rect,
                3.,
                Stroke::new(1.0_f32, ui.tokens().input),
                egui::StrokeKind::Inside,
            );
            if visible.is_empty() {
                ui.painter().text(
                    list_rect.center(),
                    Align2::CENTER_CENTER,
                    if terms.is_empty() {
                        if en {
                            "No models available"
                        } else {
                            "没有可用模型"
                        }
                    } else if en {
                        "No matching models"
                    } else {
                        "没有匹配的模型"
                    },
                    FontId::proportional(13.),
                    ui.tokens().muted_foreground,
                );
            } else {
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(list_rect.shrink(2.))
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                crate::scroll::PersistentVertical::new()
                    .id_salt("model-chooser-list")
                    .auto_shrink([false, false])
                    .show_rows(&mut child, ROW_HEIGHT, visible.len(), |ui, rows| {
                        ui.spacing_mut().item_spacing.y = 0.;
                        for position in rows {
                            let model = &chooser.models[visible[position]];
                            let mut checked = chooser.selected.contains(&model.id);
                            let (row_rect, _) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), ROW_HEIGHT),
                                egui::Sense::hover(),
                            );
                            let mut row_ui = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(row_rect)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            row_ui.add_space(8.);
                            let response = super::native_checkbox(
                                &mut row_ui,
                                &mut checked,
                                &model.label,
                                !saving,
                            );
                            response.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::Checkbox,
                                    !saving,
                                    checked,
                                    &model.label,
                                )
                            });
                            if response.clicked() {
                                if checked {
                                    chooser.selected.insert(model.id.clone());
                                } else {
                                    chooser.selected.remove(&model.id);
                                }
                            }
                        }
                    });
            }

            let add_width = 33.;
            let cancel_width = if en { 66. } else { 50. };
            let add_rect = Rect::from_min_size(
                Pos2::new(full.right() - INSET - add_width, footer_y),
                Vec2::new(add_width, FOOTER_BUTTON_HEIGHT),
            );
            let cancel_rect = Rect::from_min_size(
                Pos2::new(add_rect.left() - 8. - cancel_width, footer_y),
                Vec2::new(cancel_width, FOOTER_BUTTON_HEIGHT),
            );
            if chooser_button(
                ui,
                cancel_rect,
                if en { "Cancel" } else { "取消" },
                "model-chooser-cancel",
                !saving,
                false,
            )
            .clicked()
            {
                cancel_clicked = true;
            }
            if chooser_button(
                ui,
                add_rect,
                "+",
                "model-chooser-add",
                !saving && !chooser.selected.is_empty(),
                false,
            )
            .clicked()
            {
                add_clicked = true;
            }
            let progress_rect = Rect::from_center_size(
                Pos2::new(cancel_rect.left() - 10. - 6., cancel_rect.center().y),
                Vec2::splat(12.),
            );
            if saving {
                ui.put(progress_rect, crate::spinner::Spinner(12.));
            }
            if let Some(status) = &chooser.status
                && !status.is_empty()
            {
                let status_right = progress_rect.left() - 8.;
                let status_rect = Rect::from_min_max(
                    Pos2::new(left, cancel_rect.top()),
                    Pos2::new(status_right, cancel_rect.bottom()),
                );
                draw_truncated_text(ui, status_rect, status, ui.tokens().muted_foreground, false);
            }
        });

        if saving_now(&self.chooser) && window_closed {
            // The close was cancelled above while a write owns the chooser.
            return;
        }
        if cancel_clicked || window_closed {
            self.chooser = None;
            self.save_request = None;
            return;
        }
        if add_clicked {
            self.begin_add(api);
        }
    }
}

fn saving_now(chooser: &Option<Chooser>) -> bool {
    chooser.as_ref().is_some_and(|chooser| chooser.saving)
}

fn chooser_height(model_count: usize) -> f32 {
    let list_height = ((model_count as f32) * ROW_HEIGHT + 2.).clamp(220., 480.);
    LIST_TOP + list_height + 16. + FOOTER_BUTTON_HEIGHT + INSET
}

fn search_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|term| term.to_lowercase())
        .collect()
}

fn model_matches(model: &ModelOption, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let folded = model.label.to_lowercase();
    terms.iter().all(|term| folded.contains(term))
}

fn draw_truncated_text(
    ui: &mut egui::Ui,
    rect: Rect,
    text: &str,
    color: Color32,
    left_aligned: bool,
) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), FontId::proportional(13.), color);
    let size = galley.size();
    let pos = if left_aligned {
        Pos2::new(rect.left(), rect.center().y - size.y / 2.)
    } else {
        Pos2::new(
            (rect.right() - size.x).max(rect.left()),
            rect.center().y - size.y / 2.,
        )
    };
    ui.painter().with_clip_rect(rect).galley(pos, galley, color);
}

fn draw_search_field(
    ui: &mut egui::Ui,
    rect: Rect,
    query: &mut String,
    enabled: bool,
    focus: bool,
    hint: &str,
) -> bool {
    let id = egui::Id::new("provider-model-chooser-search");
    let focused = ui.memory(|memory| memory.has_focus(id));
    let fill = if enabled {
        ui.tokens().background
    } else {
        ui.tokens().muted
    };
    let hovered = enabled && ui.rect_contains_pointer(rect);
    ui.painter().rect_filled(rect, 6., fill);
    ui.painter().rect_stroke(
        rect,
        6.,
        Stroke::new(
            1.0_f32,
            if focused && enabled {
                ui.tokens().ring
            } else if hovered {
                ui.tokens().ring
            } else {
                ui.tokens().input
            },
        ),
        egui::StrokeKind::Inside,
    );
    let icon = Pos2::new(rect.left() + 15., rect.center().y - 1.);
    ui.painter().circle_stroke(
        icon,
        3.8,
        Stroke::new(
            1.2_f32,
            if enabled {
                ui.tokens().muted_foreground
            } else {
                ui.tokens().muted_foreground
            },
        ),
    );
    ui.painter().line_segment(
        [
            Pos2::new(icon.x + 2.8, icon.y + 2.8),
            Pos2::new(icon.x + 5.4, icon.y + 5.4),
        ],
        Stroke::new(
            1.2_f32,
            if enabled {
                ui.tokens().muted_foreground
            } else {
                ui.tokens().muted_foreground
            },
        ),
    );
    let edit_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 27., rect.top() + 3.),
        Vec2::new((rect.width() - 38.).max(10.), rect.height() - 6.),
    );
    let mut changed = false;
    let mut response = ui
        .scope_builder(
            egui::UiBuilder::new()
                .max_rect(edit_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.add_enabled(
                    enabled,
                    egui::TextEdit::singleline(query)
                        .id(id)
                        .frame(egui::Frame::NONE)
                        .margin(egui::Margin::same(0))
                        .desired_width(edit_rect.width())
                        .vertical_align(egui::Align::Center)
                        .hint_text(hint),
                )
            },
        )
        .inner;
    crate::form::edit_menu(ui, &mut response, query, false, false);
    if response.changed() {
        changed = true;
    }
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::text_edit(enabled, query.as_str(), query.as_str(), hint);
        info.label = Some(hint.to_owned());
        info
    });
    if focus && enabled {
        response.request_focus();
    }
    changed
}

fn chooser_button(
    ui: &mut egui::Ui,
    rect: Rect,
    label: &str,
    id: &'static str,
    enabled: bool,
    primary: bool,
) -> egui::Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let response = ui.interact(rect, egui::Id::new(id), sense);
    let focused = super::window_focused(ui);
    let fill = if !enabled {
        ui.tokens().muted
    } else if primary {
        if !focused {
            ui.tokens().selected_unfocused()
        } else if response.is_pointer_button_down_on() {
            ui.tokens().primary_pressed()
        } else if response.hovered() {
            ui.tokens().primary_hover()
        } else {
            ui.tokens().primary
        }
    } else if response.is_pointer_button_down_on() {
        ui.tokens().control_pressed()
    } else if response.hovered() {
        ui.tokens().control_hover()
    } else {
        ui.tokens().control()
    };
    ui.painter().rect_filled(rect, 5.5, fill);
    if !primary {
        ui.painter().rect_stroke(
            rect.shrink(0.5),
            5.5,
            Stroke::new(
                1.0_f32,
                if enabled {
                    ui.tokens().input
                } else {
                    ui.tokens().border
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(13.),
        if primary {
            if !enabled {
                ui.tokens().muted_foreground
            } else if !focused {
                ui.tokens().foreground
            } else {
                ui.tokens().primary_foreground
            }
        } else if enabled {
            ui.tokens().foreground
        } else {
            ui.tokens().muted_foreground
        },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    response
}

fn operation_summary(value: &Value) -> Value {
    value
        .get("action_summary")
        .filter(|summary| summary.is_object())
        .cloned()
        .unwrap_or_else(|| value.clone())
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn catalog_rate(row: &Value) -> Option<f64> {
    for key in [
        "creditMultiplier",
        "credit_multiplier",
        "rate",
        "multiplier",
    ] {
        if let Some(rate) = row[key]
            .as_f64()
            .filter(|rate| rate.is_finite() && *rate >= 0.)
        {
            return Some(rate);
        }
    }
    let billing = &row["billing"];
    if let Some(raw) = billing["credits"].as_str() {
        let raw = raw
            .trim()
            .trim_start_matches(['x', 'X', '×'])
            .trim()
            .trim_end_matches("credits")
            .trim();
        if let Ok(rate) = raw.parse::<f64>()
            && rate.is_finite()
            && rate >= 0.
        {
            return Some(rate);
        }
    }
    (billing["free"] == true).then_some(0.)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_search_field_shapes() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let field = Rect::from_min_size(Pos2::new(24., 24.), Vec2::new(280., 28.));
        let mut query = String::new();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(360., 100.))),
                events: vec![egui::Event::PointerMoved(field.center())],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    draw_search_field(ui, field, &mut query, true, false, "Search models");
                });
            },
        );
        for clipped in &output.shapes {
            match &clipped.shape {
                egui::Shape::Rect(rect) => println!(
                    "rect={:?} fill={:?} stroke={:?}",
                    rect.rect, rect.fill, rect.stroke
                ),
                egui::Shape::Text(text) => println!(
                    "text={:?} pos={:?} size={:?}",
                    text.galley.text(),
                    text.pos,
                    text.galley.size()
                ),
                _ => {}
            }
        }
    }

    #[test]
    fn model_chooser_carries_only_the_declared_fetched_capabilities() {
        let chooser = Chooser {
            context: FetchContext {
                provider_id: "demo".into(),
                provider_name: "Demo".into(),
                service: Service::None,
                key_name: String::new(),
                api_key_name: String::new(),
                slot_id: String::new(),
                account_ref: String::new(),
            },
            models: vec![ModelOption {
                id: "gpt-persistent".into(),
                label: "gpt-persistent".into(),
                rate: Some(0.5),
                context_window: Some(200_000),
                wire: Some("responses".into()),
                capabilities: json!({
                    "supports_codex_persistent_mode": true,
                    "codex_persistent_turn_budget": {"budget_seconds": 900},
                    "supports_responses_compaction": false,
                    "not_a_route_field": "ignored"
                }),
            }],
            search: String::new(),
            selected: ["gpt-persistent".to_owned()].into_iter().collect(),
            saving: false,
            status: None,
            focus_search: false,
        };
        let payload = Catalog::selected_model_payload(&chooser, "slot-1");
        let row = &payload["models"][0];
        assert_eq!(row["provider_key_id"], "slot-1");
        assert_eq!(row["upstream_url_surface"], "openai/responses");
        assert_eq!(row["supports_codex_persistent_mode"], true);
        assert_eq!(row["codex_persistent_turn_budget"]["budget_seconds"], 900);
        assert_eq!(row["supports_responses_compaction"], false);
        assert!(row.get("not_a_route_field").is_none());
    }
}
