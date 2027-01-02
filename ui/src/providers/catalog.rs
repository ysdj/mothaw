use std::collections::BTreeSet;

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Stroke, Vec2};

use super::viewport::ChildViewport;
use super::wizard::{Service, sync_revision};
use super::{Api, Value, json, projection};
use crate::api::SERVICE_CONNECTION_ERROR_PREFIX;
use crate::kit;
use crate::theme::ThemeTokens;

const WINDOW_WIDTH: f32 = 620.;
const INSET: f32 = 16.;
const ROW_HEIGHT: f32 = 28.;
const LIST_TOP: f32 = 134.;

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
    relay_source: Option<Value>,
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
    import_request: Option<u64>,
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
                Err(error) if error.starts_with(SERVICE_CONNECTION_ERROR_PREFIX) => {}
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
        if let Some(id) = self.import_request
            && let Some(result) = api.take(id)
        {
            self.import_request = None;
            match result {
                Ok(value) => {
                    sync_revision(api, &value);
                    let summary = operation_summary(&value);
                    if let Some(chooser) = self.chooser.as_mut() {
                        chooser.context.slot_id = text(&summary["slot_id"]).to_owned();
                        chooser.context.api_key_name = text(&summary["api_key_name"]).to_owned();
                        chooser.context.relay_source = None;
                        chooser.saving = false;
                    }
                    self.begin_add(api);
                }
                Err(error) => {
                    if let Some(chooser) = self.chooser.as_mut() {
                        chooser.saving = false;
                        chooser.status = Some(error);
                    }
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
            relay_source: None,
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
            context.slot_id.clone_from(&choice.slot_id);
            if choice.kind == "relay"
                && !choice.station_id.is_empty()
                && !choice.account_id.is_empty()
                && !choice.resource_id.is_empty()
            {
                if choice.slot_id.is_empty() {
                    context.api_key_name.clear();
                    context.relay_source = Some(json!({
                        "kind": "relay",
                        "station_id": choice.station_id,
                        "account_id": choice.account_id,
                        "resource_id": choice.resource_id,
                    }));
                    api.operation(
                        "relay_accounts",
                        "resource.catalog",
                        json!({"target": format!("{}:{}", choice.account_id, choice.resource_id)}),
                    )
                } else {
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
                }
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
        let mut summary = operation_summary(value);
        if context.relay_source.is_some() {
            summary["operation"] = json!("fetch_models");
            summary["available"] = json!(summary["models"].is_array());
        }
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
            api.attention(if en {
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
        if let Some(source) = &chooser.context.relay_source {
            chooser.saving = true;
            self.import_request = Some(api.dispatch_live(
                "provider.import_relay_key",
                json!({"provider_id": chooser.context.provider_id, "source": source}),
            ));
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
        self.save_request = Some(api.dispatch_live(operation, payload));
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
            let popup_open = egui::Popup::is_any_open(ui.ctx());
            let default_enter = kit::default_enter(ui);
            let mut full = ui.available_rect_before_wrap();
            if !native {
                full.set_height(height);
                ui.allocate_rect(full, egui::Sense::hover());
            }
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

            let search_rect = Rect::from_min_size(
                Pos2::new(left, top + 62.),
                Vec2::new(width, kit::BUTTON_HEIGHT),
            );
            draw_search_field(
                ui,
                search_rect,
                &mut chooser.search,
                !saving,
                chooser.focus_search,
                en,
            );
            chooser.focus_search = false;
            if !saving && !popup_open && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                cancel_clicked = true;
            }
            if !saving && !chooser.selected.is_empty() && default_enter {
                add_clicked = true;
            }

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
            let all = kit::Button::secondary(if en { "All" } else { "全选" });
            let invert = kit::Button::secondary(if en { "Invert" } else { "反选" });
            let all_width = all.measured_width(ui);
            let invert_width = invert.measured_width(ui);
            let all_rect = Rect::from_min_size(
                controls_rect.min,
                Vec2::new(all_width, controls_rect.height()),
            );
            let invert_rect = Rect::from_min_size(
                all_rect.right_top() + Vec2::new(8., 0.),
                Vec2::new(invert_width, controls_rect.height()),
            );
            let can_select = !saving && !visible.is_empty();
            if all
                .enabled(can_select)
                .at(ui, all_rect, "model-chooser-all")
                .clicked()
            {
                for index in &visible {
                    chooser.selected.insert(chooser.models[*index].id.clone());
                }
            }
            if invert
                .enabled(can_select)
                .at(ui, invert_rect, "model-chooser-invert")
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
            let count_left = invert_rect.right() + 8.;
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

            let stacked_status =
                width < 300. && chooser.status.as_ref().is_some_and(|s| !s.is_empty());
            let footer_y =
                full.bottom() - INSET - kit::ANSWER_HEIGHT - if stacked_status { 22. } else { 0. };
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
                child.spacing_mut().item_spacing.y = 0.;
                crate::scroll::PersistentVertical::new()
                    .id_salt("model-chooser-list")
                    .auto_shrink([false, false])
                    .show_rows(&mut child, ROW_HEIGHT, visible.len(), |ui, rows| {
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

            let add = kit::Button::primary(if en { "Add selected" } else { "添加所选" })
                .icon(&shadcn_egui::icons::lucide::PLUS)
                .busy(saving)
                .enabled(!saving && !chooser.selected.is_empty());
            let cancel =
                kit::Button::secondary(if en { "Cancel" } else { "取消" }).enabled(!saving);
            let cancel_width = cancel.measured_width(ui).max(66.).min((width - 8.) / 2.);
            let add_width = add.measured_width(ui).min(width - 8. - cancel_width);
            let add_rect = Rect::from_min_size(
                Pos2::new(full.right() - INSET - add_width, footer_y),
                Vec2::new(add_width, kit::ANSWER_HEIGHT),
            );
            let cancel_rect = Rect::from_min_size(
                Pos2::new(add_rect.left() - 8. - cancel_width, footer_y),
                Vec2::new(cancel_width, kit::ANSWER_HEIGHT),
            );
            if cancel
                .answer_at(ui, cancel_rect, "model-chooser-cancel")
                .clicked()
            {
                cancel_clicked = true;
            }
            if add.answer_at(ui, add_rect, "model-chooser-add").clicked() {
                add_clicked = true;
            }
            if let Some(status) = &chooser.status
                && !status.is_empty()
            {
                let status_right = cancel_rect.left() - 8.;
                let status_rect = if !stacked_status {
                    Rect::from_min_max(
                        Pos2::new(left, cancel_rect.top()),
                        Pos2::new(status_right, cancel_rect.bottom()),
                    )
                } else {
                    Rect::from_min_size(
                        Pos2::new(left, cancel_rect.bottom() + 4.),
                        Vec2::new(width, 18.),
                    )
                };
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
    LIST_TOP + list_height + 16. + kit::ANSWER_HEIGHT + INSET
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
    en: bool,
) -> egui::Response {
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("model-chooser-search")
            .max_rect(rect),
    );
    if !enabled {
        child.disable();
    }
    let hint = if en { "Search models" } else { "搜索模型" };
    let response = kit::search_field(
        &mut child,
        "provider-model-chooser-search",
        query,
        rect.width(),
        hint,
        en,
    );
    if focus && enabled {
        response.request_focus();
    }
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

    fn relay_catalog_fixture(bound: bool) -> (Api, Catalog) {
        let mut api = Api::new(
            egui::Context::default(),
            "http://ui-fixture.invalid".into(),
            None,
            None,
        );
        let keys = if bound {
            json!([{"id":"slot","name":"Selected","configured":true,
                "source":{"kind":"relay","station_id":"site","account_id":"account","resource_id":"resource"}}])
        } else {
            json!([])
        };
        api.snapshot = json!({
            "language":"en","revision":1,"core_instance_id":"catalog-test",
            "domains":{
                "providers_models":{"providers":[{
                    "id":"demo","api_base":"https://relay.example/v1","relay_station_id":"site","key_states":keys
                }]},
                "relay_accounts":{
                    "stations":[{"id":"site","origin":"https://relay.example","type":"sub2api"}],
                    "accounts":[{"id":"account","station_id":"site","type":"sub2api",
                        "resources":[{"id":"resource","name":"Selected","enabled":true}]}]
                }
            }
        }).into();
        let mut catalog = Catalog::default();
        catalog.open(
            "demo",
            Service::None,
            if bound {
                "custom:slot"
            } else {
                "relay:account\x1fresource"
            },
        );
        catalog.poll(&mut api);
        (api, catalog)
    }

    #[test]
    fn model_fetch_keeps_provider_errors_visible_without_a_connection_banner() {
        let (mut api, mut catalog) = relay_catalog_fixture(true);
        let (id, _) = catalog.fetch_request.as_ref().unwrap();
        api.insert_test_reply(
            *id,
            Err(format!(
                "{SERVICE_CONNECTION_ERROR_PREFIX}connection refused"
            )),
        );
        catalog.poll(&mut api);
        assert!(!catalog.fetching());
        assert!(api.message.is_none());

        catalog.open("demo", Service::None, "custom:slot");
        catalog.poll(&mut api);
        let (id, _) = catalog.fetch_request.as_ref().unwrap();
        api.insert_test_reply(*id, Err("Invalid provider key".to_owned()));
        catalog.poll(&mut api);
        assert_eq!(
            api.message,
            Some((
                true,
                "Could not fetch models: Invalid provider key".to_owned()
            ))
        );
    }

    #[test]
    fn unbound_relay_catalog_imports_only_after_model_confirmation() {
        let (mut api, mut catalog) = relay_catalog_fixture(false);
        let (fetch_id, context) = catalog.fetch_request.as_ref().unwrap();
        assert_eq!(
            context.relay_source.as_ref().unwrap()["resource_id"],
            "resource"
        );
        assert!(context.account_ref.is_empty());
        assert!(catalog.import_request.is_none());
        api.insert_test_reply(
            *fetch_id,
            Ok(json!({"revision":2,"action_summary":{"models":["Model-A"]}})),
        );
        catalog.poll(&mut api);
        let chooser = catalog
            .chooser
            .as_mut()
            .expect("unbound resource opens the model chooser");
        assert_eq!(chooser.models[0].id, "Model-A");
        assert!(catalog.import_request.is_none());
        catalog.begin_add(&mut api);
        assert!(
            catalog.import_request.is_none(),
            "empty selection does not import a key"
        );
        catalog
            .chooser
            .as_mut()
            .unwrap()
            .selected
            .insert("Model-A".into());
        catalog.begin_add(&mut api);
        let import_id = catalog
            .import_request
            .expect("confirmation imports the binding");
        assert!(catalog.save_request.is_none());
        api.insert_test_reply(import_id, Ok(json!({"revision":3,"action_summary":{
            "operation":"provider_relay_key_import","slot_id":"new-slot","api_key_name":"Selected"
        }})));
        catalog.poll(&mut api);
        assert!(catalog.import_request.is_none());
        assert!(catalog.save_request.is_some());
        let chooser = catalog.chooser.as_ref().unwrap();
        let payload = Catalog::selected_model_payload(chooser, &chooser.context.slot_id);
        assert_eq!(payload["models"][0]["provider_key_id"], "new-slot");
        assert_eq!(payload["models"][0]["api_key_name"], "Selected");
        assert!(payload["models"][0].get("account_ref").is_none());
    }

    #[test]
    fn bound_relay_catalog_reuses_the_slot_without_a_login_account_reference() {
        let (mut api, mut catalog) = relay_catalog_fixture(true);
        let (id, context) = catalog.fetch_request.as_ref().unwrap();
        assert!(context.relay_source.is_none());
        assert_eq!(context.slot_id, "slot");
        assert!(context.account_ref.is_empty());
        api.insert_test_reply(*id, Ok(json!({"revision":2,"action_summary":{
            "operation":"fetch_models","available":true,"models":["Model-A"],"slot_id":"slot","api_key_name":"Selected"
        }})));
        catalog.poll(&mut api);
        catalog
            .chooser
            .as_mut()
            .unwrap()
            .selected
            .insert("Model-A".into());
        catalog.begin_add(&mut api);
        assert!(catalog.import_request.is_none());
        assert!(catalog.save_request.is_some());
    }

    #[test]
    fn chooser_fills_the_viewport_and_scrolls_to_the_last_model() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let models: Vec<_> = (1..=25).map(|i| format!("Model-{i:02}")).collect();
        let render = |events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(500., 550.))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(Rect::from_min_size(Pos2::ZERO, Vec2::new(480., 484.)))
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    child.spacing_mut().item_spacing.y = 0.;
                    crate::scroll::PersistentVertical::new()
                        .id_salt("chooser-viewport-regression")
                        .auto_shrink([false, false])
                        .show_rows(&mut child, ROW_HEIGHT, models.len(), |ui, rows| {
                            for position in rows {
                                ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), ROW_HEIGHT),
                                    egui::Sense::hover(),
                                );
                                ui.painter().text(
                                    Pos2::new(8., ui.min_rect().bottom() - ROW_HEIGHT / 2.),
                                    egui::Align2::LEFT_CENTER,
                                    &models[position],
                                    FontId::proportional(14.),
                                    Color32::BLACK,
                                );
                            }
                        });
                },
            )
            .shapes
            .into_iter()
            .filter_map(|shape| match shape.shape {
                egui::Shape::Text(text)
                    if text.galley.text().starts_with("Model-")
                        && shape.clip_rect.contains_rect(text.visual_bounding_rect()) =>
                {
                    Some((text.galley.text().to_owned(), text.visual_bounding_rect()))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
        };

        render(vec![]);
        let first = render(vec![]);
        assert_eq!(first.len(), 17);
        assert_eq!(first.first().unwrap().0, "Model-01");
        assert_eq!(first.last().unwrap().0, "Model-17");

        render(vec![egui::Event::PointerMoved(first[8].1.center())]);
        render(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0., -1000.),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        }]);
        let last = render(vec![]);
        assert_eq!(last.len(), 17);
        assert_eq!(last.first().unwrap().0, "Model-09");
        assert_eq!(last.last().unwrap().0, "Model-25");
    }

    #[test]
    fn chooser_filter_preserves_geometry_and_owns_escape() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let field = Rect::from_min_size(Pos2::new(24., 24.), Vec2::new(252., kit::BUTTON_HEIGHT));
        for en in [false, true] {
            let mut query = String::from("model");
            for frame in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320., 100.))),
                    events: if frame == 1 {
                        vec![egui::Event::Key {
                            key: egui::Key::Escape,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: egui::Modifiers::NONE,
                        }]
                    } else {
                        vec![]
                    },
                    ..Default::default()
                };
                let _ = ctx.run_ui(input, |ui| {
                    let response = draw_search_field(ui, field, &mut query, true, frame == 0, en);
                    assert_eq!(response.rect, field);
                    if frame == 1 {
                        assert!(query.is_empty());
                        assert!(!ui.input(|input| input.key_pressed(egui::Key::Escape)));
                        assert!(response.has_focus());
                    }
                });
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
                relay_source: None,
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
