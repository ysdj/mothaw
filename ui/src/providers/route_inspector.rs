use crate::theme::ThemeTokens;
use eframe::egui::{self, RichText, Vec2};

use super::probe::{self, ProbeKind};
use super::routes::protocol_label;
use super::{
    Api, INSPECTOR_GAP, NATIVE_GRAY_BUTTON_WIDTH, Providers, Value, json, model_rate,
    native_checkbox, native_field_label, native_gray_button, native_help_button, native_input,
    native_picker, projection, rate_text, text,
};
impl Providers {
    pub(super) fn route_inspector(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        providers: &[Value],
        provider: &Value,
        model: &Value,
        english: bool,
        from_routes: bool,
    ) {
        let id = text(&model["id"]);
        let provider_id = text(&provider["id"]);
        let inherited_concurrency =
            api.snapshot["domains"]["providers_models"]["model_concurrency_default"]
                .as_u64()
                .unwrap_or(128);
        self.route_edit
            .sync(provider_id, model, inherited_concurrency);
        let integration = self
            .integration_models
            .as_ref()
            .filter(|_| self.integration_models_provider == provider_id);
        let all_accounts = projection::relay_accounts(&api.snapshot);
        let stations = projection::relay_stations(&api.snapshot, &all_accounts);
        let station_accounts = projection::provider_accounts(provider, &all_accounts, &stations);
        let provided_rows = projection::provided_rows(provider, &station_accounts, english);
        let slots = projection::key_slots(provider);
        let rate = model_rate(model, &slots, &provided_rows, integration);
        let rate_label = rate.map(rate_text);
        let provider_enabled = provider["enabled"] != false;
        let controls_busy = api.busy || api.committing || api.initial_loading();
        let model_mode = text(&model["model_info_extra"]["mode"]);
        let serves_generation = model["serves_images"] == true
            || model["serves_video"] == true
            || matches!(
                model_mode,
                "audio_generation" | "audio_speech" | "audio_transcription"
            );
        let public_name = text(&model["model_name"]);
        let probe_key = probe::route_key(provider_id, id);
        let probe_fingerprint = probe::input_fingerprint(provider, model);
        let probe_view = self
            .probe
            .presentation(&probe_key, &probe_fingerprint, model, english);
        let probe_notes = probe::build_notes(model, providers, english);
        let probe_title = if english { "Probe" } else { "探测" };
        let label_width = 85.;
        let content_width = (ui.available_width() - 8.).max(240.);
        ui.set_width(content_width);
        ui.set_max_width(content_width);
        ui.spacing_mut().item_spacing = Vec2::new(6., 0.);
        let (heading, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.), egui::Sense::hover());
        let mut heading_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(heading)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let provider_name = text(&provider["display_name"]);
        if provider_breadcrumb_link(&mut heading_ui, provider_name, !controls_busy).clicked() {
            self.selected_provider = provider_id.to_owned();
            self.provider_source_model = id.to_owned();
            self.provider_source_routes = from_routes;
            self.selected_model.clear();
            self.selected_models.clear();
            self.selected_public.clear();
            self.open_provider = true;
        }
        heading_ui.label(RichText::new(">").color(heading_ui.tokens().muted_foreground));
        heading_ui.add(
            egui::Label::new(
                RichText::new(if text(&model["upstream_model"]).is_empty() {
                    if english {
                        "Not available"
                    } else {
                        "不可用"
                    }
                } else {
                    text(&model["upstream_model"])
                })
                .color(heading_ui.tokens().muted_foreground),
            )
            .truncate(),
        );
        ui.add_space(6.);
        let (heading_rule, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.), egui::Sense::hover());
        ui.painter().hline(
            heading_rule.x_range(),
            heading_rule.center().y,
            egui::Stroke::new(1_f32, ui.tokens().border),
        );
        ui.add_space(6.);
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 24.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.;
                let mut enabled = model["enabled"] != false;
                let was_enabled = enabled;
                native_checkbox(
                    ui,
                    &mut enabled,
                    if english { "Enabled" } else { "启用" },
                    provider_enabled && !controls_busy,
                );
                if enabled != was_enabled {
                    self.pending.push(api.dispatch(
                        "providers_models",
                        "model.patch",
                        json!({
                            "provider_id":provider_id,
                            "model_id":id,
                            "changes":{"model_enabled":enabled}
                        }),
                    ));
                }
                let can_probe = !controls_busy || probe_view.probing;
                if serves_generation {
                    let response =
                        probe::probe_action_button(ui, probe_title, probe_view.probing, can_probe);
                    let response = if let Some(note) = probe_notes.get(ProbeKind::Reachability) {
                        response.on_hover_text(format!("{probe_title} · {note}"))
                    } else {
                        response
                    };
                    if response.clicked() {
                        self.probe.start(
                            api,
                            provider_id,
                            id,
                            probe_fingerprint.clone(),
                            ProbeKind::Reachability,
                        );
                    }
                } else if let Some(kind) = probe::probe_menu_button(
                    ui,
                    probe_title,
                    probe_view.probing,
                    can_probe,
                    &probe_notes,
                    english,
                ) {
                    self.probe
                        .start(api, provider_id, id, probe_fingerprint.clone(), kind);
                }
                if !probe_view.compact_sentence.is_empty()
                    && probe::probe_finding(ui, &probe_view.compact_sentence, &probe_view.tooltip)
                {
                    self.probe.open_details(probe_view.full.clone());
                }
            },
        );
        if !provider_enabled {
            ui.small(if english {
                "Enable this provider before enabling its routes."
            } else {
                "请先启用所属供应商，再启用线路。"
            });
        }
        ui.add_space(3.);

        ui.horizontal(|ui| {
            native_field_label(
                ui,
                if english {
                    "Public model"
                } else {
                    "公开模型"
                },
                label_width,
                26.,
            );
            let field_width = ui.available_width();
            let response = native_input(
                ui,
                &mut self.route_edit.name,
                field_width,
                Some("route-public-name"),
                true,
            );
            if response.lost_focus()
                && self.route_edit.name.trim() != self.route_edit.name_base
                && !self.route_edit.name.trim().is_empty()
            {
                let name = self.route_edit.name.trim().to_owned();
                self.route_edit.name_base.clone_from(&name);
                self.pending.push(api.dispatch(
                    "providers_models",
                    "model.patch",
                    json!({
                        "provider_id":provider_id,
                        "model_id":id,
                        "changes":{"name":name},
                    }),
                ));
            }
        });
        ui.add_space(4.);

        let stored_mode = match model_mode {
            "chat" | "completion" | "responses" => "chat",
            "embedding" | "embeddings" => "embedding",
            "image_generation" | "image_edit" => "image_generation",
            "video_generation" => "video_generation",
            "audio_generation" | "audio_speech" | "audio_transcription" => "audio_generation",
            _ => "auto",
        };
        let mut selected_mode = stored_mode.to_owned();
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 26.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                native_field_label(
                    ui,
                    if english {
                        "Model type"
                    } else {
                        "模型类型"
                    },
                    label_width,
                    26.,
                );
                let label = |mode: &str| match (mode, english) {
                    ("chat", true) => "Chat",
                    ("chat", false) => "对话",
                    ("image_generation", true) => "Image generation",
                    ("image_generation", false) => "图片生成",
                    ("video_generation", true) => "Video generation",
                    ("video_generation", false) => "视频生成",
                    ("audio_generation", true) => "Audio generation",
                    ("audio_generation", false) => "音频生成",
                    ("embedding", true) => "Embeddings",
                    ("embedding", false) => "向量嵌入",
                    (_, true) => "Automatic",
                    (_, false) => "自动识别",
                };
                ui.add_enabled_ui(!controls_busy, |ui| {
                    super::native_picker(
                        ui,
                        format!("route-model-type:{id}"),
                        label(&selected_mode),
                        ui.available_width(),
                        |ui| {
                            for mode in [
                                "auto",
                                "chat",
                                "image_generation",
                                "video_generation",
                                "audio_generation",
                                "embedding",
                            ] {
                                ui.selectable_value(
                                    &mut selected_mode,
                                    mode.to_owned(),
                                    label(mode),
                                );
                            }
                        },
                    );
                });
            },
        );
        if selected_mode != stored_mode {
            let mode = if selected_mode == "auto" {
                Value::Null
            } else {
                json!(selected_mode)
            };
            self.pending.push(api.dispatch(
                "providers_models",
                "model.patch",
                json!({
                    "provider_id":provider_id,
                    "model_id":id,
                    "changes":{"model_info_extra":{"mode":mode}},
                }),
            ));
        }
        ui.add_space(4.);

        if !public_name.is_empty() && !serves_generation {
            let context_record =
                &api.snapshot["domains"]["providers_models"]["model_contexts"][public_name];
            let fallback_window = context_record["context_window"].as_u64();
            let recommended_window = context_record["recommended_context_window"]
                .as_u64()
                .or(fallback_window);
            let custom_window = providers
                .iter()
                .flat_map(|candidate| candidate["models"].as_array().into_iter().flatten())
                .filter(|candidate| {
                    text(&candidate["model_name"])
                        .trim()
                        .eq_ignore_ascii_case(public_name.trim())
                })
                .filter_map(|candidate| candidate["max_input_tokens"].as_u64())
                .filter(|value| *value > 0)
                .min();
            let declared = custom_window.or(fallback_window);
            let declared_label = match declared {
                Some(0) => if english {
                    "Not available"
                } else {
                    "不可用"
                }
                .to_owned(),
                Some(tokens) => format_grouped(tokens),
                None => if english { "None" } else { "无" }.to_owned(),
            };
            let recommended_label = match recommended_window {
                Some(0) => if english {
                    "Not available"
                } else {
                    "不可用"
                }
                .to_owned(),
                Some(tokens) => format_grouped(tokens),
                None => if english { "None" } else { "无" }.to_owned(),
            };
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 24.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    native_field_label(
                        ui,
                        if english {
                            "Context window"
                        } else {
                            "公开上下文"
                        },
                        label_width,
                        24.,
                    );
                    ui.label(declared_label);
                    ui.add_space(7.);
                    if native_gray_button(ui, if english { "Set" } else { "设置" }, true)
                        .on_hover_text(if english {
                            "Change this model's context in the public model's own settings"
                        } else {
                            "在公开模型设置中修改该模型的上下文"
                        })
                        .clicked()
                    {
                        self.selected_public = public_name.to_owned();
                        self.selected_model.clear();
                        self.selected_models.clear();
                        self.public_return_model = id.to_owned();
                        self.open_routes = true;
                    }
                    native_help_button(
                        ui,
                        &format!(
                            "{}\n{}",
                            if english {
                                format!("Recommended context: {recommended_label}")
                            } else {
                                format!("推荐上下文：{recommended_label}")
                            },
                            if english {
                                "An unset public context publishes the window resolved by this app for the model."
                            } else {
                                "未设置公开上下文时，将使用本应用为该模型解析出的窗口。"
                            }
                        ),
                    );
                },
            );
            ui.add_space(4.);
        }

        if let Some(rate) = &rate_label {
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 27.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    native_field_label(
                        ui,
                        if english { "Model rate" } else { "倍率" },
                        label_width,
                        24.,
                    );
                    ui.label(rate);
                },
            );
            ui.add_space(4.);
        }

        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 24.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                native_field_label(
                    ui,
                    if english { "Provider" } else { "供应商" },
                    label_width,
                    24.,
                );
                let mut destination = provider_id.to_owned();
                native_picker(
                    ui,
                    format!("route-provider:{id}"),
                    text(&provider["display_name"]),
                    ui.available_width(),
                    |ui| {
                        for candidate in providers {
                            ui.selectable_value(
                                &mut destination,
                                text(&candidate["id"]).to_owned(),
                                text(&candidate["display_name"]),
                            );
                        }
                    },
                );
                if destination != provider_id {
                    self.pending.push(api.dispatch(
                        "providers_models",
                        "model.move_provider",
                        json!({
                            "provider_id":provider_id,
                            "model_id":id,
                            "destination_provider_id":destination,
                        }),
                    ));
                }
            },
        );
        ui.add_space(4.);

        let mut choices =
            projection::credential_choices(provider, &provided_rows, &station_accounts, english)
                .into_iter()
                .filter(|choice| !choice.managed)
                .map(|choice| {
                    (
                        choice.id.clone(),
                        choice.label.clone(),
                        choice.slot_id.clone(),
                        choice.name.clone(),
                        choice.station_id.clone(),
                        choice.account_id.clone(),
                        choice.resource_id.clone(),
                    )
                })
                .collect::<Vec<_>>();
        if text(&provider["auth_kind"]) == "openai_login" {
            for account in provider["accounts"].as_array().into_iter().flatten() {
                let reference = text(&account["ref"]).trim();
                if reference.is_empty() {
                    continue;
                }
                let label = {
                    let label = text(&account["label"]).trim();
                    if label.is_empty() { reference } else { label }
                };
                choices.insert(
                    0,
                    (
                        format!("account:{reference}"),
                        label.to_owned(),
                        String::new(),
                        String::new(),
                        String::new(),
                        reference.to_owned(),
                        String::new(),
                    ),
                );
            }
        }
        if !choices.is_empty() {
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 24.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    native_field_label(
                        ui,
                        if english { "Key name" } else { "密钥名" },
                        label_width,
                        24.,
                    );
                    let current = if !text(&model["account_ref"]).is_empty() {
                        format!("account:{}", text(&model["account_ref"]))
                    } else {
                        choices
                            .iter()
                            .find(|choice| {
                                !choice.2.is_empty()
                                    && (choice.2 == text(&model["provider_key_id"])
                                        || choice.3 == text(&model["api_key_name"]))
                            })
                            .map(|choice| choice.0.clone())
                            .unwrap_or_default()
                    };
                    let mut selected = current.clone();
                    native_picker(
                        ui,
                        format!("route-key:{id}"),
                        choices
                            .iter()
                            .find(|choice| choice.0 == current)
                            .map(|choice| choice.1.as_str())
                            .unwrap_or(if english {
                                "Undefined key"
                            } else {
                                "未定义密钥"
                            }),
                        ui.available_width(),
                        |ui| {
                            ui.selectable_value(
                                &mut selected,
                                String::new(),
                                if english {
                                    "Undefined key"
                                } else {
                                    "未定义密钥"
                                },
                            );
                            for choice in &choices {
                                ui.selectable_value(&mut selected, choice.0.clone(), &choice.1);
                            }
                        },
                    );
                    if selected != current
                        && let Some(choice) = choices.iter().find(|choice| choice.0 == selected)
                    {
                        if selected.starts_with("account:") {
                            self.pending.push(api.dispatch(
                                "providers_models",
                                "model.patch",
                                json!({
                                    "provider_id":provider_id,
                                    "model_id":id,
                                    "changes":{
                                        "account_ref":choice.5,
                                        "provider_key_id":"",
                                        "api_key_name":"",
                                    },
                                }),
                            ));
                        } else if selected == "" {
                            self.pending.push(api.dispatch(
                                "providers_models",
                                "model.patch",
                                json!({
                                    "provider_id":provider_id,
                                    "model_id":id,
                                    "changes":{
                                        "account_ref":"",
                                        "provider_key_id":"",
                                        "api_key_name":"",
                                    },
                                }),
                            ));
                        } else if choice.2.is_empty() && selected.starts_with("relay:") {
                            self.pending.push(api.dispatch(
                                "providers_models",
                                "model.select_relay_resource",
                                json!({
                                    "provider_id":provider_id,
                                    "model_id":id,
                                    "station_id":choice.4,
                                    "account_id":choice.5,
                                    "resource_id":choice.6,
                                }),
                            ));
                        } else {
                            self.pending.push(api.dispatch(
                                "providers_models",
                                "model.patch",
                                json!({
                                    "provider_id":provider_id,
                                    "model_id":id,
                                    "changes":{
                                        "account_ref":"",
                                        "provider_key_id":choice.2,
                                        "api_key_name":choice.3,
                                    },
                                }),
                            ));
                        }
                    }
                },
            );
            ui.add_space(3.);
        }

        ui.horizontal(|ui| {
            native_field_label(
                ui,
                if english {
                    "Upstream model"
                } else {
                    "上游模型"
                },
                label_width,
                26.,
            );
            let field_width = ui.available_width();
            let response = native_input(
                ui,
                &mut self.route_edit.upstream,
                field_width,
                Some("route-upstream"),
                true,
            );
            if response.lost_focus()
                && self.route_edit.upstream.trim() != self.route_edit.upstream_base
                && !self.route_edit.upstream.trim().is_empty()
            {
                let upstream = self.route_edit.upstream.trim().to_owned();
                self.route_edit.upstream_base.clone_from(&upstream);
                self.pending.push(api.dispatch(
                    "providers_models",
                    "model.patch",
                    json!({
                        "provider_id":provider_id,
                        "model_id":id,
                        "changes":{"upstream_model":upstream},
                    }),
                ));
            }
        });
        ui.add_space(2.);

        if let Some(tokens) = model["upstream_context_window"].as_u64() {
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 24.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    native_field_label(
                        ui,
                        if english {
                            "Upstream context"
                        } else {
                            "上游上下文"
                        },
                        label_width,
                        24.,
                    );
                    ui.label(format_grouped(tokens));
                },
            );
            ui.add_space(4.);
        }

        let follows_multiplier = model["order_mode"] == "relay_multiplier" && rate.is_some();
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 26.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                native_field_label(ui, if english { "Order" } else { "顺序" }, label_width, 26.);
                let order_text =
                    displayed_order_text(follows_multiplier, rate, &self.route_edit.order);
                let mut display_order = order_text;
                let response = native_input(
                    ui,
                    &mut display_order,
                    64.,
                    Some("route-order"),
                    !follows_multiplier,
                );
                if !follows_multiplier {
                    self.route_edit.order = display_order;
                }
                if response.lost_focus()
                    && !follows_multiplier
                    && self.route_edit.order.trim() != self.route_edit.order_base
                {
                    match self.route_edit.order.trim().parse::<f64>() {
                        Ok(order) if order.is_finite() => {
                            self.route_edit.order_base = self.route_edit.order.trim().to_owned();
                            self.route_edit.error = None;
                            self.pending.push(api.dispatch(
                                "providers_models",
                                "model.patch",
                                json!({
                                    "provider_id":provider_id,
                                    "model_id":id,
                                    "changes":{
                                        "order_mode":"manual",
                                        "manual_order":order,
                                        "order":order,
                                    },
                                }),
                            ));
                        }
                        _ => {
                            self.route_edit.error = Some(
                                if english {
                                    "Order must be a number."
                                } else {
                                    "顺序必须是数字。"
                                }
                                .into(),
                            );
                        }
                    }
                }
                if rate.is_some() {
                    let mut follow = follows_multiplier;
                    let was_follow = follow;
                    native_checkbox(
                        ui,
                        &mut follow,
                        if english {
                            "Follow multiplier"
                        } else {
                            "跟随倍率"
                        },
                        true,
                    );
                    if follow != was_follow {
                        let manual = self.route_edit.order.trim().parse::<f64>().unwrap_or(0.);
                        let changes = if follow {
                            json!({
                                "order_mode":"relay_multiplier",
                                "manual_order":manual,
                            })
                        } else {
                            json!({
                                "order_mode":"manual",
                                "manual_order":manual,
                                "order":manual,
                            })
                        };
                        self.pending.push(api.dispatch(
                            "providers_models",
                            "model.patch",
                            json!({
                                "provider_id":provider_id,
                                "model_id":id,
                                "changes":changes,
                            }),
                        ));
                    }
                }
            },
        );
        ui.add_space(2.);

        let follows_global = model["max_concurrency"].is_null();
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 26.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                native_field_label(
                    ui,
                    if english {
                        "Concurrency"
                    } else {
                        "并发上限"
                    },
                    label_width,
                    26.,
                );
                let mut concurrency = if follows_global {
                    inherited_concurrency.to_string()
                } else {
                    self.route_edit.concurrency.clone()
                };
                let response = native_input(
                    ui,
                    &mut concurrency,
                    64.,
                    Some("route-concurrency"),
                    !follows_global,
                );
                if !follows_global {
                    self.route_edit.concurrency = concurrency;
                }
                if response.lost_focus()
                    && !follows_global
                    && self.route_edit.concurrency.trim() != self.route_edit.concurrency_base
                {
                    let raw = self.route_edit.concurrency.trim();
                    if raw.is_empty() {
                        self.route_edit.concurrency_base.clear();
                        self.pending.push(api.dispatch(
                            "providers_models",
                            "model.patch",
                            json!({
                                "provider_id":provider_id,
                                "model_id":id,
                                "changes":{"max_concurrency":null},
                            }),
                        ));
                    } else {
                        match raw.parse::<u64>() {
                            Ok(value) if value <= 4096 => {
                                self.route_edit
                                    .concurrency_base
                                    .clone_from(&value.to_string());
                                self.pending.push(api.dispatch(
                                    "providers_models",
                                    "model.patch",
                                    json!({
                                        "provider_id":provider_id,
                                        "model_id":id,
                                        "changes":{"max_concurrency":value},
                                    }),
                                ));
                            }
                            _ => {
                                self.route_edit.error = Some(
                                    if english {
                                        "Concurrency must be a whole number from 0 to 4096."
                                    } else {
                                        "并发上限必须是 0 到 4096 的整数。"
                                    }
                                    .into(),
                                );
                            }
                        }
                    }
                }
                let mut follow = follows_global;
                let was_follow = follow;
                native_checkbox(
                    ui,
                    &mut follow,
                    if english {
                        "Follow global"
                    } else {
                        "跟随全局"
                    },
                    true,
                );
                native_help_button(
                    ui,
                    if english {
                        "Inherit the global concurrency limit"
                    } else {
                        "继承全局并发上限"
                    },
                );
                if follow != was_follow {
                    let changes = if follow {
                        json!({"max_concurrency":null})
                    } else {
                        json!({
                            "max_concurrency":model["max_concurrency"]
                                .as_u64()
                                .unwrap_or(inherited_concurrency),
                        })
                    };
                    self.pending.push(api.dispatch(
                        "providers_models",
                        "model.patch",
                        json!({
                            "provider_id":provider_id,
                            "model_id":id,
                            "changes":changes,
                        }),
                    ));
                }
            },
        );
        ui.add_space(3.);

        let surfaces = model["probe_surfaces"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if surfaces.len() == 1 {
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 24.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    native_field_label(
                        ui,
                        if english { "Protocol" } else { "接口协议" },
                        label_width,
                        24.,
                    );
                    ui.label(protocol_label(text(&surfaces[0]), english));
                },
            );
        } else {
            let mode = if text(&model["upstream_protocol_mode"]) == "fixed" {
                "fixed"
            } else {
                "fallback"
            };
            let surface = match text(&model["upstream_url_surface"]) {
                "openai/responses" => "openai/responses",
                "anthropic" => "anthropic",
                _ => "openai/chat",
            };
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 24.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    native_field_label(
                        ui,
                        if english {
                            "Protocol mode"
                        } else {
                            "协议方式"
                        },
                        label_width,
                        24.,
                    );
                    let mut selected = mode;
                    native_picker(
                        ui,
                        format!("route-protocol-mode:{id}"),
                        if selected == "fixed" {
                            if english {
                                "Fixed protocol"
                            } else {
                                "指定协议"
                            }
                        } else if english {
                            "Fallback protocols"
                        } else {
                            "备用协议"
                        },
                        (ui.available_width() - 2.).max(120.),
                        |ui| {
                            ui.selectable_value(
                                &mut selected,
                                "fallback",
                                if english {
                                    "Fallback protocols"
                                } else {
                                    "备用协议"
                                },
                            );
                            ui.selectable_value(
                                &mut selected,
                                "fixed",
                                if english {
                                    "Fixed protocol"
                                } else {
                                    "指定协议"
                                },
                            );
                        },
                    );
                    if selected != mode {
                        self.pending.push(api.dispatch(
                            "providers_models",
                            "model.patch",
                            json!({
                                "provider_id":provider_id,
                                "model_id":id,
                                "changes":{"upstream_protocol_mode":selected},
                            }),
                        ));
                    }
                },
            );
            ui.add_space(4.);
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 24.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    native_field_label(
                        ui,
                        if mode == "fixed" {
                            if english {
                                "Fixed protocol"
                            } else {
                                "指定协议"
                            }
                        } else if english {
                            "Fallback protocol"
                        } else {
                            "备用协议"
                        },
                        label_width,
                        24.,
                    );
                    let mut selected = surface;
                    ui.spacing_mut().item_spacing.x = 1.;
                    native_picker(
                        ui,
                        format!("route-protocol-surface:{id}"),
                        protocol_label(surface, english),
                        (ui.available_width() - 26.).max(120.),
                        |ui| {
                            for option in ["openai/responses", "openai/chat", "anthropic"] {
                                ui.selectable_value(
                                    &mut selected,
                                    option,
                                    protocol_label(option, english),
                                );
                            }
                        },
                    );
                    native_help_button(
                        ui,
                        if english {
                            "Choose the upstream protocol surface"
                        } else {
                            "选择上游接口协议"
                        },
                    );
                    if selected != surface {
                        self.pending.push(api.dispatch(
                            "providers_models",
                            "model.patch",
                            json!({
                                "provider_id":provider_id,
                                "model_id":id,
                                "changes":{"upstream_url_surface":selected},
                            }),
                        ));
                    }
                },
            );
            ui.add_space(5.);
        }

        let note_row_width = content_width + 2.;
        ui.allocate_ui_with_layout(
            Vec2::new(note_row_width, 24.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                native_field_label(ui, if english { "Note" } else { "备注" }, label_width, 24.);
                let note = text(&model["note"]);
                let note_width = (note_row_width
                    - label_width
                    - INSPECTOR_GAP
                    - NATIVE_GRAY_BUTTON_WIDTH
                    - INSPECTOR_GAP)
                    .max(40.);
                if note.trim().is_empty() {
                    ui.add_sized(
                        Vec2::new(note_width, 24.),
                        egui::Label::new(
                            egui::RichText::new(if english { "Not set" } else { "未填写" })
                                .color(ui.tokens().muted_foreground),
                        )
                        .truncate(),
                    );
                } else {
                    ui.add_sized(
                        Vec2::new(note_width, 24.),
                        egui::Label::new(note).truncate(),
                    );
                }
                if native_gray_button(ui, if english { "Edit" } else { "编辑" }, true).clicked() {
                    self.route_edit.note_open = true;
                    self.route_edit.note = note.to_owned();
                    self.route_edit.note_base = note.to_owned();
                    self.route_edit.error = None;
                }
            },
        );
        if let Some(error) = &self.route_edit.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        self.route_edit.show_note(ui.ctx(), api);
    }
}

fn displayed_order_text(follows_multiplier: bool, rate: Option<f64>, manual: &str) -> String {
    if follows_multiplier {
        rate.map(|rate| rate.to_string()).unwrap_or_default()
    } else {
        manual.to_owned()
    }
}

fn provider_breadcrumb_link(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let width = super::native_navigation_link_width(ui, label);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width.max(1.), 24.), egui::Sense::hover());
    super::native_navigation_link(
        ui,
        rect,
        ("provider-breadcrumb", label),
        label,
        label,
        enabled,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Order, RawInput, pos2};

    #[test]
    fn order_following_multiplier_uses_the_bare_numeric_value() {
        assert_eq!(displayed_order_text(true, Some(0.8), "9"), "0.8");
        assert_eq!(displayed_order_text(true, Some(1.0), "9"), "1");
        assert_eq!(displayed_order_text(false, Some(0.8), "9"), "9");
    }

    #[test]
    fn provider_breadcrumb_has_no_repeated_hover_tip() {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        let fallback = fonts
            .families
            .get(&egui::FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        fonts
            .families
            .insert(egui::FontFamily::Name("semibold".into()), fallback);
        ctx.set_fonts(fonts);
        let mut hovered = false;
        let mut link_rect = egui::Rect::NOTHING;
        let frame = |ctx: &egui::Context,
                     time: f64,
                     pointer: egui::Pos2,
                     hovered: &mut bool,
                     link_rect: &mut egui::Rect| {
            let _ = ctx.run(
                RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        pos2(0., 0.),
                        egui::vec2(160., 80.),
                    )),
                    time: Some(time),
                    events: vec![Event::PointerMoved(pointer)],
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let response = provider_breadcrumb_link(ui, "Provider", true);
                        *hovered = response.hovered();
                        *link_rect = response.rect;
                    });
                },
            );
        };
        frame(&ctx, 0., pos2(150., 70.), &mut hovered, &mut link_rect);
        let pointer = link_rect.center();
        frame(&ctx, 1., pointer, &mut hovered, &mut link_rect);
        assert!(hovered);
        assert!(
            ctx.layer_id_at(pointer)
                .is_none_or(|layer| layer.order != Order::Tooltip),
            "a hovered breadcrumb must not show a tooltip repeating its action"
        );
    }
}

fn format_grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}
